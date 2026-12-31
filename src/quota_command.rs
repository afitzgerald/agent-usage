use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::snapshot::{QuotaWindow, Snapshot, Status, USAGE_SCHEMA};
use crate::storage::{Paths, read_json};

const WINDOWS: [(&str, &str); 2] = [("session", "5-hour"), ("weekly_all", "weekly")];

pub fn run(args: &[OsString]) -> ExitCode {
    let (provider, limits) = match args {
        [provider] => (provider, [None, None]),
        [provider, watch, five_hour, weekly] if watch == "watch" => {
            match (parse_limit(five_hour), parse_limit(weekly)) {
                (Some(a), Some(b)) if a.is_some() || b.is_some() => (provider, [a, b]),
                _ => return crate::bad_arguments(),
            }
        }
        _ => return crate::bad_arguments(),
    };
    let Some(provider) = provider.to_str().and_then(normalize_provider) else {
        return crate::bad_arguments();
    };
    let paths = match Paths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("agent-usage: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let usage = paths.output.join("usage.json");
    let watching = limits.iter().any(Option::is_some);
    let mut last = String::new();
    let mut failures = 0;
    loop {
        match read_usage(&usage, provider, limits, Utc::now()) {
            Ok(reading) if !watching => {
                println!("{}, updated {} min ago", reading.description, reading.age);
                return ExitCode::SUCCESS;
            }
            Ok(reading) => {
                failures = 0;
                if reading.description != last {
                    println!(
                        "{} {}",
                        Utc::now().format("%Y-%m-%d %H:%M UTC"),
                        reading.description
                    );
                    last = reading.description;
                }
                if reading.reached {
                    println!("THRESHOLD: {last}");
                    return ExitCode::SUCCESS;
                }
            }
            Err(ReadError::Stale(reason)) => {
                println!("STALE: {provider}: {reason}");
                return ExitCode::from(3);
            }
            Err(ReadError::Unavailable(reason)) => {
                failures += 1;
                if !watching || failures == 5 {
                    println!("UNREADABLE: {provider}: {reason}");
                    return ExitCode::from(4);
                }
            }
        }
        thread::sleep(Duration::from_secs(60));
    }
}

fn normalize_provider(raw: &str) -> Option<&'static str> {
    match raw {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "antigravity" | "agy" => Some("antigravity"),
        _ => None,
    }
}

fn parse_limit(value: &OsStr) -> Option<Option<i64>> {
    if value == "-" {
        return Some(None);
    }
    let percent = value.to_str()?.parse().ok()?;
    (0..=100).contains(&percent).then_some(Some(percent))
}

#[derive(Debug)]
enum ReadError {
    Stale(&'static str),
    Unavailable(&'static str),
}

#[derive(Debug)]
struct Reading {
    description: String,
    age: i64,
    reached: bool,
}

fn read_usage(
    path: &Path,
    provider: &str,
    limits: [Option<i64>; 2],
    now: DateTime<Utc>,
) -> Result<Reading, ReadError> {
    use ReadError::{Stale, Unavailable};

    let snapshot: Snapshot = read_json(path).ok_or(Unavailable("can't read usage.json"))?;
    if snapshot.schema != USAGE_SCHEMA {
        return Err(Unavailable("unsupported usage.json schema"));
    }
    if now - snapshot.generated_at.0 > chrono::Duration::minutes(15) {
        return Err(Stale("usage snapshot is more than 15 minutes old"));
    }
    let quota = snapshot
        .agents
        .iter()
        .find(|agent| agent.agent == provider)
        .and_then(|agent| agent.quota.as_ref())
        .ok_or(Unavailable("quota is missing"))?;
    match quota.status {
        Status::Ok => {}
        Status::Failed => return Err(Unavailable("last quota fetch failed")),
        Status::SignedOut => return Err(Unavailable("provider is signed out")),
        Status::Idle => return Err(Unavailable("no subscription quota is being collected")),
    }
    let updated_at = quota
        .updated_at
        .ok_or(Unavailable("quota has no update time"))?;
    let age = now - updated_at.0;
    if age > chrono::Duration::minutes(30) {
        return Err(Stale("quota is more than 30 minutes old"));
    }

    let mut descriptions = Vec::new();
    let mut available = false;
    let mut reached = false;
    for ((kind, label), limit) in WINDOWS.into_iter().zip(limits) {
        let window = quota.windows.iter().find(|window| {
            window.kind == kind
                && window.percent_used >= 0
                && window.resets_at.is_none_or(|reset| reset.0 > now)
        });
        match (window, limit) {
            (None, Some(_)) => {
                return Err(Unavailable(match kind {
                    "session" => "requested 5-hour window is unavailable",
                    _ => "requested weekly window is unavailable",
                }));
            }
            (None, None) => descriptions.push(format!("{label} unavailable")),
            (Some(window), _) => {
                available = true;
                reached |= limit.is_some_and(|max| window.percent_used >= max);
                descriptions.push(describe(label, window, limit));
            }
        }
    }
    if !available {
        return Err(Unavailable("5-hour and weekly windows are unavailable"));
    }
    Ok(Reading {
        description: descriptions.join("; "),
        age: age.num_minutes().max(0),
        reached,
    })
}

fn describe(label: &str, window: &QuotaWindow, limit: Option<i64>) -> String {
    let mut text = format!("{label} {}% used", window.percent_used);
    if let Some(max) = limit {
        text.push_str(&format!(" (threshold {max}%)"));
    }
    if let Some(reset) = window.resets_at {
        text.push_str(&format!(
            ", resets {}",
            reset.0.format("%Y-%m-%d %H:%M UTC")
        ));
    } else {
        text.push_str(", reset unknown");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn fixture(status: &str) -> serde_json::Value {
        json!({
            "schema": USAGE_SCHEMA,
            "generatedAt": "2026-12-10T12:00:00Z",
            "agents": [
                {"agent": "claude", "quota": {"status": "idle", "windows": []}},
                {"agent": "codex", "quota": {
                    "status": status,
                    "updatedAt": "2026-12-10T11:58:00Z",
                    "windows": [
                        {"kind": "weekly_scoped", "model": "example", "percentUsed": 100},
                        {"kind": "weekly_all", "percentUsed": 65, "resetsAt": "2026-12-14T12:00:00Z"}
                    ]
                }},
                {"agent": "antigravity", "quota": {
                    "status": status,
                    "updatedAt": "2026-12-10T11:58:00Z",
                    "windows": [
                        {"kind": "session", "percentUsed": 12, "resetsAt": "2026-12-10T16:58:00Z"},
                        {"kind": "weekly_all", "percentUsed": 34, "resetsAt": "2026-12-17T11:58:00Z"}
                    ]
                }}
            ]
        })
    }

    #[test]
    fn watches_available_windows_by_kind() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("usage.json");
        fs::write(&path, fixture("ok").to_string()).unwrap();
        let now = "2026-12-10T12:00:00Z".parse().unwrap();

        let reading = read_usage(&path, "codex", [None, Some(65)], now).unwrap();
        assert!(reading.reached);
        assert_eq!(reading.age, 2);
        assert!(reading.description.contains("5-hour unavailable"));
        assert!(reading.description.contains("weekly 65% used"));
        assert!(
            !read_usage(&path, "codex", [None, Some(66)], now)
                .unwrap()
                .reached
        );
        assert!(matches!(
            read_usage(&path, "codex", [Some(80), Some(65)], now),
            Err(ReadError::Unavailable(
                "requested 5-hour window is unavailable"
            ))
        ));

        let agy = read_usage(&path, "antigravity", [Some(12), Some(80)], now).unwrap();
        assert!(agy.reached);
        assert!(agy.description.contains("5-hour 12% used"));
        assert!(agy.description.contains("weekly 34% used"));
    }

    #[test]
    fn cached_quota_cannot_trigger_a_threshold() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("usage.json");
        let now = "2026-12-10T12:00:00Z".parse().unwrap();
        fs::write(&path, fixture("failed").to_string()).unwrap();
        assert!(matches!(
            read_usage(&path, "codex", [None, Some(65)], now),
            Err(ReadError::Unavailable("last quota fetch failed"))
        ));

        let mut snapshot = fixture("ok");
        snapshot["agents"][1]["quota"]["updatedAt"] = json!("2026-12-10T11:29:59Z");
        fs::write(&path, snapshot.to_string()).unwrap();
        assert!(matches!(
            read_usage(&path, "codex", [None, Some(65)], now),
            Err(ReadError::Stale("quota is more than 30 minutes old"))
        ));
    }

    #[test]
    fn normalizes_provider_aliases() {
        assert_eq!(normalize_provider("claude"), Some("claude"));
        assert_eq!(normalize_provider("codex"), Some("codex"));
        assert_eq!(normalize_provider("antigravity"), Some("antigravity"));
        assert_eq!(normalize_provider("agy"), Some("antigravity"));
        assert_eq!(normalize_provider("opencode"), None);
    }
}
