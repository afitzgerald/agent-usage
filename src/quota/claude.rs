use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;

use crate::credentials::{OAuth, Store};
use crate::snapshot::{
    Grant, LimitResets, Quota, QuotaWindow, Spend, Status, Timestamp, parse_reset,
};
use crate::storage::Paths;

use super::{ClaudeState, FetchError, send};

pub fn refresh(
    client: &Client,
    paths: &Paths,
    previous: Option<&Quota>,
    state: &mut ClaudeState,
    now: DateTime<Utc>,
) -> Quota {
    let failed = |what: &str, error: &dyn std::fmt::Display| {
        eprintln!("agent-usage: Claude {what}: {error:#}");
        Quota::failed(previous)
    };
    let (store, mut oauth) = match Store::find(paths) {
        Ok(Some(credential)) => credential,
        Ok(None) => return Quota::empty(Status::Idle),
        Err(error) => return failed("credential lookup failed", &error),
    };
    if needs_renewal(&oauth, state, now) {
        let _lock = match store.try_lock() {
            Ok(Some(lock)) => lock,
            // Another collector is renewing. Its result is read next run.
            Ok(None) => return Quota::failed(previous),
            Err(error) => return failed("couldn't lock the credential store for renewal", &error),
        };
        // Another collector could have renewed the credential between the
        // first read and acquiring our lock.
        oauth = match store.oauth() {
            Ok(Some(oauth)) => oauth,
            Ok(None) => return Quota::empty(Status::Idle),
            Err(error) => return failed("credential re-read failed", &error),
        };
        if needs_renewal(&oauth, state, Utc::now()) {
            let Some(refresh) = oauth.refresh_token.as_deref() else {
                return Quota::empty(Status::SignedOut);
            };
            match renew(client, refresh) {
                Ok(renewed) => {
                    // The server has already spent the old refresh token, so
                    // use the new access token even if saving it fails.
                    if let Err(error) = store.replace(&oauth, &renewed) {
                        eprintln!(
                            "agent-usage: Claude: couldn't write the renewed credential back: {error:#}"
                        );
                    }
                    oauth = renewed;
                }
                Err(FetchError::Unauthorized) => return reject(previous, state),
                Err(FetchError::Failed(error)) => return failed("token renewal failed", &error),
            }
        }
        state.rejected_expiry = None;
    }

    let request = client
        .get("https://api.anthropic.com/api/oauth/usage?cedar_ember=1")
        .bearer_auth(oauth.access_token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "claude-cli/2.1.326 (external, cli)")
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json");
    match send(request, false) {
        Ok(response) => match response.json::<Usage>() {
            Ok(usage) => {
                state.consecutive_rejections = 0;
                state.rejected_expiry = None;
                usage.quota(now)
            }
            Err(error) => failed("usage response didn't decode", &error),
        },
        Err(FetchError::Unauthorized) => {
            state.rejected_expiry = Some(oauth.expires_at);
            reject(previous, state)
        }
        Err(FetchError::Failed(error)) => failed("usage fetch failed", &error),
    }
}

fn needs_renewal(oauth: &OAuth, state: &ClaudeState, now: DateTime<Utc>) -> bool {
    oauth.expires_at <= now.timestamp_millis() as f64
        || state.rejected_expiry == Some(oauth.expires_at)
}

fn reject(previous: Option<&Quota>, state: &mut ClaudeState) -> Quota {
    state.consecutive_rejections = state.consecutive_rejections.saturating_add(1);
    eprintln!(
        "agent-usage: Claude rejected the credential ({} in a row)",
        state.consecutive_rejections
    );
    if state.consecutive_rejections >= 2 {
        Quota::empty(Status::SignedOut)
    } else {
        Quota::failed(previous)
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    // Optional so an odd response can't drop a refresh token the server has
    // already rotated. Without it, assume an hour; a 401 renews early.
    #[serde(default, deserialize_with = "lenient_seconds")]
    expires_in: Option<f64>,
}

fn lenient_seconds<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<f64>, D::Error> {
    Ok(match Value::deserialize(input)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    })
}

fn renew(client: &Client, token: &str) -> Result<OAuth, FetchError> {
    let request = client
        .post("https://platform.claude.com/v1/oauth/token")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", "9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
        ]);
    let renewed: TokenResponse = send(request, true)?
        .json()
        .map_err(|error| FetchError::Failed(format!("response didn't decode: {error}")))?;
    Ok(OAuth {
        access_token: renewed.access_token,
        refresh_token: Some(renewed.refresh_token.unwrap_or_else(|| token.to_owned())),
        expires_at: (Utc::now().timestamp_millis() as f64
            + renewed.expires_in.unwrap_or(3_600.0) * 1000.0)
            .trunc(),
    })
}

#[derive(Deserialize)]
struct Usage {
    limits: Vec<Limit>,
    spend: Option<Spend>,
    cedar_ember: Option<Value>,
}

#[derive(Deserialize)]
struct Limit {
    kind: String,
    percent: f64,
    resets_at: Option<String>,
    scope: Option<Scope>,
}

#[derive(Deserialize)]
struct Scope {
    model: Option<Model>,
}

#[derive(Deserialize)]
struct Model {
    display_name: Option<String>,
}

impl Usage {
    fn quota(self, now: DateTime<Utc>) -> Quota {
        let windows = self
            .limits
            .into_iter()
            .map(|limit| QuotaWindow {
                kind: limit.kind,
                model: limit
                    .scope
                    .and_then(|scope| scope.model)
                    .and_then(|model| model.display_name),
                percent_used: limit.percent.round() as i64,
                resets_at: limit.resets_at.as_deref().and_then(parse_reset),
            })
            .collect();
        let limit_resets = self
            .cedar_ember
            .and_then(|inventory| serde_json::from_value::<Inventory>(inventory).ok())
            .and_then(Inventory::limit_resets);
        Quota {
            status: Status::Ok,
            updated_at: Some(Timestamp(now)),
            windows,
            spend: self.spend,
            limit_resets,
        }
    }
}

#[derive(Deserialize)]
struct Inventory {
    grants: Vec<Credit>,
    ineligible_reason: Option<String>,
    cooldown_until: Option<String>,
}

#[derive(Deserialize)]
struct Credit {
    label: Option<String>,
    resets_left: u32,
    ends_at: Option<String>,
    clears: Option<Vec<String>>,
    usable_now: Option<bool>,
}

impl Inventory {
    fn limit_resets(self) -> Option<LimitResets> {
        if self.ineligible_reason.as_deref() == Some("surface") {
            return None;
        }
        let grants: Vec<_> = self
            .grants
            .into_iter()
            .filter(|credit| credit.resets_left > 0)
            .map(|credit| Grant {
                name: credit.label.unwrap_or_else(|| "Limit reset".into()),
                count: u64::from(credit.resets_left),
                expires_at: credit.ends_at.as_deref().and_then(parse_reset),
                windows: credit.clears,
                is_redeemable: credit.usable_now,
            })
            .collect();
        Some(LimitResets {
            available_count: grants.iter().map(|grant| grant.count).sum(),
            redeemable_count: grants
                .iter()
                .map(|grant| {
                    grant
                        .is_redeemable
                        .map(|usable| if usable { grant.count } else { 0 })
                })
                .sum(),
            grants: Some(grants),
            cooldown_until: self.cooldown_until.as_deref().and_then(parse_reset),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shapes_spend_windows_and_available_grants() {
        let usage: Usage = serde_json::from_value(json!({
            "limits": [
                {"kind": "session", "percent": 29.5, "resets_at": "2026-09-04T05:59:59.795218+00:00"},
                {"kind": "future_window", "percent": 0, "scope": {"model": {"display_name": "Fable"}}}
            ],
            "spend": {"used": {"amount_minor": 4265, "currency": "USD", "exponent": 2}, "enabled": true},
            "cedar_ember": {"grants": [
                {"label": "Full reset", "resets_left": 2, "clears": ["five_hour"], "usable_now": true},
                {"resets_left": 1, "usable_now": false},
                {"resets_left": 0}
            ]}
        })).unwrap();
        let output = serde_json::to_value(usage.quota(Utc::now())).unwrap();
        assert_eq!(
            output["windows"],
            json!([
                {"kind": "session", "percentUsed": 30, "resetsAt": "2026-09-04T05:59:59Z"},
                {"kind": "future_window", "percentUsed": 0, "model": "Fable"}
            ])
        );
        assert_eq!(output["spend"]["used"]["amountMinor"], 4265);
        assert_eq!(output["limitResets"]["availableCount"], 3);
        assert_eq!(output["limitResets"]["redeemableCount"], 2);
        assert_eq!(output["limitResets"]["grants"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn ignores_missing_or_unusable_inventory() {
        for inventory in [
            json!(null),
            json!({"grants": 42}),
            json!({"grants": [], "ineligible_reason": "surface"}),
        ] {
            let usage: Usage =
                serde_json::from_value(json!({"limits": [], "cedar_ember": inventory})).unwrap();
            assert!(usage.quota(Utc::now()).limit_resets.is_none());
        }
    }

    #[test]
    fn keeps_a_rotated_token_when_expiry_is_odd() {
        for body in [
            json!({"access_token": "a", "refresh_token": "r", "expires_in": 28800}),
            json!({"access_token": "a", "refresh_token": "r", "expires_in": "28800"}),
            json!({"access_token": "a", "refresh_token": "r"}),
            json!({"access_token": "a", "refresh_token": "r", "expires_in": null}),
        ] {
            let renewed: TokenResponse = serde_json::from_value(body).unwrap();
            assert_eq!(renewed.refresh_token.as_deref(), Some("r"));
        }
    }

    #[test]
    fn signs_out_only_after_second_rejection() {
        let mut state = ClaudeState::default();
        let mut prior = Quota::empty(Status::Ok);
        prior.updated_at = Some(Timestamp(Utc::now()));
        let first = reject(Some(&prior), &mut state);
        assert_eq!(first.status, Status::Failed);
        assert_eq!(first.updated_at, prior.updated_at);
        let second = reject(Some(&first), &mut state);
        assert_eq!(second.status, Status::SignedOut);
        assert_eq!(second.updated_at, None);
    }

    #[test]
    fn another_collectors_new_token_does_not_inherit_a_rejection() {
        let now = Utc::now();
        let mut oauth = OAuth {
            access_token: "fixture".into(),
            refresh_token: Some("refresh-fixture".into()),
            expires_at: (now.timestamp_millis() + 60_000) as f64,
        };
        let state = ClaudeState {
            rejected_expiry: Some(oauth.expires_at),
            consecutive_rejections: 1,
        };
        assert!(needs_renewal(&oauth, &state, now));
        oauth.expires_at += 60_000.0;
        assert!(!needs_renewal(&oauth, &state, now));
    }
}
