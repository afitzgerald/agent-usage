use std::fs::File;
use std::io::{BufReader, ErrorKind};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;

use crate::snapshot::{Grant, LimitResets, Quota, QuotaWindow, Status, Timestamp, parse_reset};

use super::{FetchError, send};

const BASE_URL: &str = "https://chatgpt.com/backend-api/wham";

pub fn refresh(
    client: &Client,
    home: &Path,
    previous: Option<&Quota>,
    now: DateTime<Utc>,
) -> Quota {
    let failed = |what: &str| {
        eprintln!("agent-usage: Codex {what}");
        Quota::failed(previous)
    };
    let file = match File::open(home.join("auth.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Quota::empty(Status::Idle),
        Err(error) => return failed(&format!("couldn't open auth.json: {error}")),
    };
    // The decode error can quote token text, so leave it out of the log.
    let Ok(auth) = serde_json::from_reader::<_, Auth>(BufReader::new(file)) else {
        return failed("auth.json didn't decode");
    };
    let Some(tokens) = auth.tokens else {
        // API key authentication does not report subscription quota.
        return Quota::failed(previous);
    };
    if tokens.access_token.is_empty() {
        return Quota::failed(previous);
    }

    let request = |endpoint| {
        let mut request = client
            .get(format!("{BASE_URL}/{endpoint}"))
            .bearer_auth(&tokens.access_token);
        if let Some(account) = tokens
            .account_id
            .as_deref()
            .filter(|account| !account.is_empty())
        {
            request = request.header("ChatGPT-Account-Id", account);
        }
        request
    };
    let usage: Value = match send(request("usage"), false) {
        Ok(response) => match response.json() {
            Ok(usage) => usage,
            Err(error) => return failed(&format!("usage response didn't decode: {error}")),
        },
        Err(FetchError::Unauthorized) => return Quota::empty(Status::SignedOut),
        Err(FetchError::Failed(error)) => return failed(&format!("usage fetch failed: {error}")),
    };
    let Some(windows) = windows(&usage) else {
        return failed("usage response has no rate_limit");
    };
    let summary = Summary::deserialize(&usage["rate_limit_reset_credits"]).ok();
    let details = if summary
        .as_ref()
        .is_some_and(|counts| counts.available_count == 0)
    {
        None
    } else {
        send(
            request("rate-limit-reset-credits").timeout(Duration::from_secs(5)),
            false,
        )
        .ok()
        .and_then(|response| response.json::<Inventory>().ok())
    };
    let limit_resets = match details {
        Some(inventory) => Some(inventory.limit_resets(summary)),
        None => summary.map(Summary::limit_resets),
    };
    Quota {
        status: Status::Ok,
        updated_at: Some(Timestamp(now)),
        windows,
        spend: None,
        limit_resets,
    }
}

#[derive(Deserialize)]
struct Auth {
    tokens: Option<AuthTokens>,
}

#[derive(Deserialize)]
struct AuthTokens {
    access_token: String,
    account_id: Option<String>,
}

fn windows(usage: &Value) -> Option<Vec<QuotaWindow>> {
    let limits = usage
        .get("rate_limit")
        .filter(|limits| limits.is_object())?;
    let mut windows = Vec::new();
    let mut append = |source: &Value, key, default_kind, model: Option<String>| {
        let window = &source[key];
        let Some(percent) = window["used_percent"].as_f64() else {
            return;
        };
        let kind = match (model.is_none(), window["limit_window_seconds"].as_f64()) {
            (true, Some(seconds)) if seconds >= 6.0 * 86_400.0 => "weekly_all",
            (true, Some(_)) => "session",
            _ => default_kind,
        };
        let resets_at = window["reset_at"]
            .as_f64()
            .and_then(|seconds| DateTime::from_timestamp(seconds.floor() as i64, 0))
            .map(Timestamp);
        windows.push(QuotaWindow {
            kind: kind.to_owned(),
            model,
            percent_used: percent.round() as i64,
            resets_at,
        });
    };
    append(limits, "primary_window", "session", None);
    append(limits, "secondary_window", "weekly_all", None);
    if let Some(extras) = usage["additional_rate_limits"].as_array() {
        for extra in extras {
            let name = extra["limit_name"]
                .as_str()
                .or_else(|| extra["metered_feature"].as_str());
            if let Some(name) = name {
                let limit = &extra["rate_limit"];
                append(
                    limit,
                    "primary_window",
                    "codex_scoped",
                    Some(format!("{name} 5h")),
                );
                append(
                    limit,
                    "secondary_window",
                    "codex_scoped",
                    Some(format!("{name} weekly")),
                );
            }
        }
    }
    (!windows.is_empty()).then_some(windows)
}

#[derive(Deserialize)]
struct Summary {
    available_count: u32,
    applicable_available_count: Option<u32>,
}

impl Summary {
    fn limit_resets(self) -> LimitResets {
        LimitResets {
            available_count: u64::from(self.available_count),
            redeemable_count: self.applicable_available_count.map(u64::from),
            grants: (self.available_count == 0).then(Vec::new),
            cooldown_until: None,
        }
    }
}

#[derive(Deserialize)]
struct Inventory {
    available_count: u32,
    credits: Vec<Credit>,
}

#[derive(Deserialize)]
struct Credit {
    reset_type: String,
    status: String,
    expires_at: Option<String>,
    title: Option<String>,
}

impl Inventory {
    fn limit_resets(self, summary: Option<Summary>) -> LimitResets {
        let grants = self
            .credits
            .into_iter()
            .filter(|credit| credit.status == "available")
            .map(|credit| Grant {
                name: credit.title.unwrap_or(credit.reset_type),
                count: 1,
                expires_at: credit.expires_at.as_deref().and_then(parse_reset),
                windows: None,
                is_redeemable: None,
            })
            .collect();
        LimitResets {
            available_count: u64::from(self.available_count),
            redeemable_count: summary
                .filter(|summary| summary.available_count == self.available_count)
                .and_then(|summary| summary.applicable_available_count.map(u64::from)),
            grants: Some(grants),
            cooldown_until: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shapes_weekly_only_and_scoped_windows() {
        let usage = json!({
            "rate_limit": {"primary_window": {
                "used_percent": 23.6, "reset_at": 1_788_500_000, "limit_window_seconds": 604800
            }},
            "additional_rate_limits": [{"limit_name": "Fast", "rate_limit": {
                "primary_window": {"used_percent": 0}, "secondary_window": {"used_percent": 40}
            }}]
        });
        let windows = windows(&usage).unwrap();
        assert_eq!(windows[0].kind, "weekly_all");
        assert_eq!(windows[0].percent_used, 24);
        assert_eq!(windows[0].resets_at.unwrap().0.timestamp(), 1_788_500_000);
        assert_eq!(windows[1].kind, "codex_scoped");
        assert_eq!(windows[1].model.as_deref(), Some("Fast 5h"));
        assert_eq!(windows[2].model.as_deref(), Some("Fast weekly"));

        // A float length still names the window, as NSNumber did in Swift.
        let float = json!({"rate_limit": {"primary_window": {
            "used_percent": 1, "limit_window_seconds": 604800.0
        }}});
        assert_eq!(super::windows(&float).unwrap()[0].kind, "weekly_all");
    }

    #[test]
    fn keeps_counts_without_details_and_filters_unavailable_credits() {
        let summary = || Summary {
            available_count: 2,
            applicable_available_count: Some(0),
        };
        let bare = summary().limit_resets();
        assert_eq!(bare.available_count, 2);
        assert_eq!(bare.redeemable_count, Some(0));
        assert!(bare.grants.is_none());

        let details: Inventory = serde_json::from_value(json!({
            "available_count": 2, "credits": [
                {"reset_type": "full", "status": "available", "title": "Full reset"},
                {"reset_type": "weekly", "status": "used"}
            ]
        }))
        .unwrap();
        let full = details.limit_resets(Some(summary()));
        assert_eq!(full.available_count, 2);
        assert_eq!(full.redeemable_count, Some(0));
        let grants = full.grants.unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].name, "Full reset");
    }
}
