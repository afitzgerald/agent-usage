use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::snapshot::{Quota, QuotaWindow, Status, Timestamp, parse_reset};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) enum RunError {
    NotFound,
    TimedOut,
    Spawn(String),
}

pub(crate) fn run_agy(bin: &Path, args: &[&str], timeout: Duration) -> Result<Output, RunError> {
    // Redirect stdout/stderr to unlinked temp files rather than pipes so a
    // grandchild daemon inheriting these FDs (e.g. the shared Antigravity
    // language server) cannot keep EOF open and block collection forever.
    let mut stdout_file =
        tempfile::tempfile().map_err(|error| RunError::Spawn(error.to_string()))?;
    let mut stderr_file =
        tempfile::tempfile().map_err(|error| RunError::Spawn(error.to_string()))?;
    let stdout_child = stdout_file
        .try_clone()
        .map_err(|error| RunError::Spawn(error.to_string()))?;
    let stderr_child = stderr_file
        .try_clone()
        .map_err(|error| RunError::Spawn(error.to_string()))?;

    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_child))
        .stderr(Stdio::from(stderr_child))
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                RunError::NotFound
            } else {
                RunError::Spawn(error.to_string())
            }
        })?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Spawn(error.to_string()));
            }
        }
    };
    let Some(status) = status else {
        return Err(RunError::TimedOut);
    };
    let mut stdout = Vec::new();
    let _ = stdout_file.seek(SeekFrom::Start(0));
    let _ = stdout_file.read_to_end(&mut stdout);
    let mut stderr = Vec::new();
    let _ = stderr_file.seek(SeekFrom::Start(0));
    let _ = stderr_file.read_to_end(&mut stderr);
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

pub fn refresh(bin: Option<&Path>, previous: Option<&Quota>, now: DateTime<Utc>) -> Quota {
    let Some(bin) = bin else {
        return Quota::empty(Status::Idle);
    };
    let failed = |what: &str| {
        eprintln!("agent-usage: Antigravity {what}");
        Quota::failed(previous)
    };
    let output = match run_agy(bin, &["usage", "--json"], COMMAND_TIMEOUT) {
        Ok(output) => output,
        Err(RunError::NotFound) => return Quota::empty(Status::Idle),
        Err(RunError::TimedOut) => return failed("usage command timed out"),
        Err(RunError::Spawn(error)) => return failed(&format!("couldn't run agy usage: {error}")),
    };
    parse_output(&output.stdout, &output.stderr, output.status, previous, now)
}

fn parse_output(
    stdout: &[u8],
    stderr: &[u8],
    status: ExitStatus,
    previous: Option<&Quota>,
    now: DateTime<Utc>,
) -> Quota {
    let failed = |what: &str| {
        eprintln!("agent-usage: Antigravity {what}");
        Quota::failed(previous)
    };
    let stderr_text = String::from_utf8_lossy(stderr);
    let stdout_text = String::from_utf8_lossy(stdout);
    if !status.success() {
        if is_signed_out(&stderr_text) || is_signed_out(&stdout_text) {
            return Quota::empty(Status::SignedOut);
        }
        return failed(&format!("usage command failed (exit {:?})", status.code()));
    }
    let Ok(payload) = serde_json::from_slice::<UsageOutput>(stdout) else {
        if is_signed_out(&stdout_text) || is_signed_out(&stderr_text) {
            return Quota::empty(Status::SignedOut);
        }
        return failed("usage response didn't decode");
    };
    if !payload.status.eq_ignore_ascii_case("SUCCESS") {
        let message = payload
            .error
            .as_deref()
            .or(payload.response.as_deref())
            .unwrap_or("");
        if is_signed_out(message) || is_signed_out(&stderr_text) {
            return Quota::empty(Status::SignedOut);
        }
        return failed(&format!("usage status was {}", payload.status));
    }
    let Some(groups) = payload
        .command
        .and_then(|command| command.data)
        .and_then(|data| data.groups)
    else {
        return failed("usage response has no quota groups");
    };
    Quota {
        status: Status::Ok,
        updated_at: Some(Timestamp(now)),
        windows: build_windows(groups),
        spend: None,
        limit_resets: None,
    }
}

fn is_signed_out(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not logged in",
        "not signed in",
        "please log in",
        "please sign in",
        "agy login",
        "unauthenticated",
        "unauthorized",
        "authentication required",
        "sign in to",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[derive(Deserialize)]
struct UsageOutput {
    status: String,
    response: Option<String>,
    error: Option<String>,
    command: Option<CommandPayload>,
}

#[derive(Deserialize)]
struct CommandPayload {
    data: Option<UsageData>,
}

#[derive(Deserialize)]
struct UsageData {
    groups: Option<Vec<QuotaGroup>>,
}

#[derive(Deserialize)]
struct QuotaGroup {
    name: String,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
struct QuotaBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    window: String,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

fn build_windows(groups: Vec<QuotaGroup>) -> Vec<QuotaWindow> {
    let primary_index = groups
        .iter()
        .position(is_primary_group)
        .or_else(|| groups.iter().position(|group| !group.buckets.is_empty()));

    let mut session = Vec::new();
    let mut weekly = Vec::new();
    let mut scoped = Vec::new();

    for (index, group) in groups.into_iter().enumerate() {
        let is_primary = primary_index == Some(index);
        for bucket in group.buckets {
            let Some(remaining) = bucket.remaining_fraction.filter(|value| value.is_finite())
            else {
                continue;
            };
            let percent_used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0).round() as i64;
            let resets_at = bucket.reset_time.as_deref().and_then(parse_reset);
            let kind = classify_window(&bucket);
            if is_primary {
                match kind {
                    Some("session") => session.push(QuotaWindow {
                        kind: "session".into(),
                        model: None,
                        percent_used,
                        resets_at,
                    }),
                    Some("weekly_all") => weekly.push(QuotaWindow {
                        kind: "weekly_all".into(),
                        model: None,
                        percent_used,
                        resets_at,
                    }),
                    _ => scoped.push(QuotaWindow {
                        kind: "antigravity_scoped".into(),
                        model: Some(bucket_label(&group.name, &bucket)),
                        percent_used,
                        resets_at,
                    }),
                }
            } else {
                let suffix = match kind {
                    Some("session") => "5h",
                    Some("weekly_all") => "weekly",
                    _ if !bucket.window.is_empty() => bucket.window.as_str(),
                    _ => bucket.name.as_str(),
                };
                let label = if suffix.is_empty() {
                    group.name.clone()
                } else {
                    format!("{} {suffix}", group.name)
                };
                scoped.push(QuotaWindow {
                    kind: "antigravity_scoped".into(),
                    model: Some(label),
                    percent_used,
                    resets_at,
                });
            }
        }
    }

    session.extend(weekly);
    session.extend(scoped);
    session
}

fn is_primary_group(group: &QuotaGroup) -> bool {
    group.name.to_ascii_lowercase().contains("gemini")
        || group
            .buckets
            .iter()
            .any(|bucket| bucket.id.to_ascii_lowercase().starts_with("gemini-"))
}

fn classify_window(bucket: &QuotaBucket) -> Option<&'static str> {
    let window = bucket.window.to_ascii_lowercase();
    let id = bucket.id.to_ascii_lowercase();
    let name = bucket.name.to_ascii_lowercase();
    if window == "5h"
        || id.ends_with("-5h")
        || name.contains("five hour")
        || name.contains("5-hour")
        || name.contains("5h")
    {
        Some("session")
    } else if window == "weekly" || id.ends_with("-weekly") || name.contains("weekly") {
        Some("weekly_all")
    } else {
        None
    }
}

fn bucket_label(group: &str, bucket: &QuotaBucket) -> String {
    if !bucket.name.is_empty() {
        bucket.name.clone()
    } else if !bucket.window.is_empty() {
        format!("{group} {}", bucket.window)
    } else {
        group.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;
    use serde_json::json;

    fn exit(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn shapes_headline_and_scoped_windows_with_session_first() {
        let now = Utc::now();
        let body = json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.9987439513206482,
                                    "reset_time": "2027-01-04T03:18:01Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.744,
                                    "reset_time": "2026-12-28T08:18:01Z"
                                }
                            ]
                        },
                        {
                            "name": "Third-Party Models",
                            "buckets": [
                                {
                                    "id": "third-party-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.4,
                                    "reset_time": "2027-01-04T03:18:01Z"
                                },
                                {
                                    "id": "third-party-burst",
                                    "name": "Burst",
                                    "window": "",
                                    "remaining_fraction": 0.5
                                }
                            ]
                        }
                    ]
                }
            }
        });
        let quota = parse_output(body.to_string().as_bytes(), b"", exit(0), None, now);
        assert_eq!(quota.status, Status::Ok);
        assert_eq!(quota.windows.len(), 4);
        assert_eq!(quota.windows[0].kind, "session");
        assert_eq!(quota.windows[0].model, None);
        assert_eq!(quota.windows[0].percent_used, 26);
        assert_eq!(
            quota.windows[0].resets_at.unwrap().0.to_rfc3339(),
            "2026-12-28T08:18:01+00:00"
        );
        assert_eq!(quota.windows[1].kind, "weekly_all");
        assert_eq!(quota.windows[1].percent_used, 0);
        assert_eq!(quota.windows[2].kind, "antigravity_scoped");
        assert_eq!(
            quota.windows[2].model.as_deref(),
            Some("Third-Party Models weekly")
        );
        assert_eq!(quota.windows[2].percent_used, 60);
        assert_eq!(quota.windows[3].kind, "antigravity_scoped");
        assert_eq!(
            quota.windows[3].model.as_deref(),
            Some("Third-Party Models Burst")
        );
        assert_eq!(quota.windows[3].percent_used, 50);
    }

    #[test]
    fn skips_non_finite_remaining_fractions() {
        let windows = build_windows(vec![QuotaGroup {
            name: "Gemini Models".into(),
            buckets: vec![
                QuotaBucket {
                    id: "gemini-5h".into(),
                    name: "5h".into(),
                    window: "5h".into(),
                    remaining_fraction: Some(f64::NAN),
                    reset_time: None,
                },
                QuotaBucket {
                    id: "gemini-weekly".into(),
                    name: "Weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: Some(f64::INFINITY),
                    reset_time: None,
                },
            ],
        }]);
        assert!(windows.is_empty());
    }

    #[test]
    fn handles_empty_payg_buckets_and_errors() {
        let now = Utc::now();
        let payg = json!({
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini Models", "buckets": []}
            ]}}
        });
        let quota = parse_output(payg.to_string().as_bytes(), b"", exit(0), None, now);
        assert_eq!(quota.status, Status::Ok);
        assert!(quota.windows.is_empty());

        let signed_out = parse_output(
            b"",
            b"Error: Not logged in. Run `agy login`.",
            exit(1),
            None,
            now,
        );
        assert_eq!(signed_out.status, Status::SignedOut);

        let mut prior = Quota::empty(Status::Ok);
        prior.updated_at = Some(Timestamp(now));
        let transient = parse_output(b"not json", b"network error", exit(1), Some(&prior), now);
        assert_eq!(transient.status, Status::Failed);
        assert_eq!(transient.updated_at, prior.updated_at);
    }

    #[test]
    fn run_agy_does_not_hang_on_grandchild_inheriting_fds_or_timeout() {
        let output = run_agy(
            Path::new("/bin/sh"),
            &["-c", "(sleep 1) & printf ok"],
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ok");

        let timed_out = run_agy(
            Path::new("/bin/sh"),
            &["-c", "sleep 1"],
            Duration::from_millis(100),
        );
        assert!(matches!(timed_out, Err(RunError::TimedOut)));
    }

    #[test]
    fn missing_binary_is_idle() {
        let quota = refresh(None, None, Utc::now());
        assert_eq!(quota.status, Status::Idle);
    }
}
