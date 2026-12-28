use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};

use crate::snapshot::Quota;

pub mod antigravity;
pub mod claude;
pub mod codex;

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeState {
    rejected_expiry: Option<f64>,
    consecutive_rejections: u32,
}

pub fn is_due(previous: Option<&Quota>, now: DateTime<Utc>) -> bool {
    let Some(quota) = previous else { return true };
    let Some(updated) = quota.updated_at else {
        return true;
    };
    now - updated.0 >= TimeDelta::seconds(290)
        || quota
            .windows
            .iter()
            .filter_map(|window| window.resets_at)
            .any(|reset| {
                // Check at rollover, then check again a minute after it if
                // the first response still reported the expired window.
                let retry = reset.0 + TimeDelta::seconds(60);
                (updated.0 < reset.0 && reset.0 <= now) || (updated.0 < retry && retry <= now)
            })
}

pub fn client() -> reqwest::Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

enum FetchError {
    Unauthorized,
    /// Why, for the log. Never includes request headers or bodies.
    Failed(String),
}

fn send(request: RequestBuilder, renewing: bool) -> Result<Response, FetchError> {
    let response = request
        .send()
        // `without_url` keeps query strings out of the log.
        .map_err(|error| FetchError::Failed(error.without_url().to_string()))?;
    match response.status().as_u16() {
        200 => Ok(response),
        401 | 403 => Err(FetchError::Unauthorized),
        400 if renewing => Err(FetchError::Unauthorized),
        status => Err(FetchError::Failed(format!("HTTP {status}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{QuotaWindow, Status, Timestamp};

    #[test]
    fn fetches_after_reset_or_max_age() {
        let reset = DateTime::from_timestamp(1_788_500_000, 0).unwrap();
        let mut quota = Quota::empty(Status::Ok);
        assert!(is_due(None, reset));
        quota.updated_at = Some(Timestamp(reset - TimeDelta::seconds(120)));
        quota.windows.push(QuotaWindow {
            kind: "session".into(),
            model: None,
            percent_used: 10,
            resets_at: Some(Timestamp(reset)),
        });
        assert!(!is_due(Some(&quota), reset - TimeDelta::seconds(1)));
        assert!(is_due(Some(&quota), reset));
        assert!(is_due(Some(&quota), reset + TimeDelta::seconds(47)));

        // The first post-reset fetch may still return the expired window.
        quota.updated_at = Some(Timestamp(reset + TimeDelta::seconds(47)));
        assert!(!is_due(Some(&quota), reset + TimeDelta::seconds(59)));
        assert!(is_due(Some(&quota), reset + TimeDelta::seconds(60)));
        let retry = reset + TimeDelta::seconds(107);
        assert!(is_due(Some(&quota), retry));

        // A fresh window cancels the retry. A still-expired response after
        // the retry returns to the normal refresh interval.
        quota.windows[0].resets_at = Some(Timestamp(reset + TimeDelta::hours(5)));
        assert!(!is_due(Some(&quota), retry));
        quota.windows[0].resets_at = Some(Timestamp(reset));
        quota.updated_at = Some(Timestamp(retry));
        assert!(!is_due(Some(&quota), retry + TimeDelta::seconds(60)));
        assert!(is_due(Some(&quota), retry + TimeDelta::seconds(290)));
    }
}
