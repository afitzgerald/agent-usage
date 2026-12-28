use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use anyhow::{Context, Result, ensure};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};

use crate::refresh_at;
use crate::snapshot::{Counts, MODELS_SCHEMA, Snapshot, Status, Timestamp, USAGE_SCHEMA};
use crate::storage::{Paths, read_json, write_json};

pub fn run() -> Result<()> {
    check_refresh()?;
    println!("selftest: ok");
    Ok(())
}

fn check_refresh() -> Result<()> {
    let root = tempfile::tempdir()?;
    let now = Timestamp(Utc::now());
    let reset_5h = Timestamp(now.0 + TimeDelta::hours(5));
    let reset_weekly = Timestamp(now.0 + TimeDelta::days(7));
    let agy_usage = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [{
                    "name": "Gemini Models",
                    "buckets": [
                        {
                            "id": "gemini-weekly",
                            "name": "Weekly Limit Remaining",
                            "window": "weekly",
                            "remaining_fraction": 0.9,
                            "reset_time": reset_weekly
                        },
                        {
                            "id": "gemini-5h",
                            "name": "Five Hour Limit Remaining",
                            "window": "5h",
                            "remaining_fraction": 0.75,
                            "reset_time": reset_5h
                        }
                    ]
                }]
            }
        }
    });
    let agy_stub = root.path().join("agy");
    fs::write(
        &agy_stub,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then\n  printf '%s\\n' '{agy_usage}'\nelif [ \"$1\" = \"models\" ]; then\n  printf 'gemini-4-neon-high\\tGemini Neon (High)\\ngemini-4-neon-low\\tGemini Neon (Low)\\ngemini-pro-orchestrator-neon\\tOrchestrator (Neon)\\n'\nelse\n  exit 1\nfi\n"
        ),
    )?;
    fs::set_permissions(&agy_stub, fs::Permissions::from_mode(0o755))?;
    let paths = Paths::new(
        root.path().join("output"),
        root.path(),
        Some(root.path().join("claude").as_os_str()),
        Some(root.path().join("codex").as_os_str()),
        Some(root.path().join("antigravity").as_os_str()),
    )?
    .with_agy(Some(agy_stub));
    fs::create_dir_all(&paths.output)?;
    fs::create_dir_all(paths.claude.join("projects"))?;
    fs::create_dir_all(paths.claude.join("cache/model-catalog"))?;
    fs::create_dir_all(paths.codex.join("sessions"))?;
    fs::create_dir_all(paths.codex.join("archived_sessions"))?;
    let agy_logs = paths
        .antigravity
        .join("antigravity-cli/brain/conv-a/.system_generated/logs");
    fs::create_dir_all(&agy_logs)?;
    let usage = paths.output.join("usage.json");
    // Fresh, profile-bound quotas keep the check offline, including on Macs
    // with live credentials in the Keychain.
    write_json(
        &paths.private("state"),
        &json!({
            "claudeHome": paths.claude, "claudeOverride": paths.claude_override,
            "codexHome": paths.codex,
            "renewal": {"consecutiveRejections": 0},
            "claudeQuota": {"status": "ok", "updatedAt": now, "windows": [
                {"kind": "weekly_scoped", "model": "Opus", "percentUsed": 62}
            ], "limitResets": {"availableCount": 0, "redeemableCount": 0, "grants": []}},
            "codexQuota": {"status": "failed", "updatedAt": now, "windows": []}
        }),
    )?;

    let claude_record = json!({
        "timestamp": now, "requestId": "request-a",
        "message": {"model": "claude-example", "usage": {
            "input_tokens": 100, "output_tokens": 50, "cache_read_input_tokens": 300,
            "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 20}
        }}
    });
    let late_record = json!({
        "timestamp": now, "requestId": "request-b",
        "message": {"model": "claude-example", "usage": {"output_tokens": 7}}
    })
    .to_string();
    let (first_half, second_half) = late_record.split_at(40);
    let claude_log = paths.claude.join("projects/a.jsonl");
    fs::write(&claude_log, format!("{claude_record}\n{first_half}"))?;
    fs::write(
        paths.claude.join("projects/b.jsonl"),
        claude_record.to_string(),
    )?;
    let codex_event = |input, cached, output| {
        json!({
            "timestamp": now, "payload": {"type": "token_count", "info": {
                "total_token_usage": {"input_tokens": input, "cached_input_tokens": cached, "output_tokens": output}
            }}
        })
    };
    let codex_log = paths.codex.join("sessions/rollout.jsonl");
    fs::write(
        &codex_log,
        format!(
            "{}\n{}\n{}\n",
            json!({"type": "session_meta", "payload": {"forked_from_id": "parent"}}),
            json!({"type": "turn_context", "payload": {"model": "codex-example"}}),
            codex_event(1000, 800, 50),
        ),
    )?;
    write_json(
        &paths.claude.join("cache/model-catalog/a-cc.json"),
        &json!({"fetchedAt": 1, "catalog": {"config": {"models": [{"id": "older"}]}}}),
    )?;
    write_json(
        &paths.claude.join("cache/model-catalog/b-cc.json"),
        &json!({"fetchedAt": 2, "catalog": {"config": {"models": [
            {"id": "newer", "thinking": {"effort_options": [{"id": "low"}, {"id": "max"}]}},
            {"id": "internal", "hidden": true}
        ]}}}),
    )?;
    let agy_first = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "created_at": now,
        "model": "gemini-4-neon-high",
        "input_tokens": 400,
        "cache_read_tokens": 1200,
        "output_tokens": 80
    });
    let agy_late = json!({
        "step_index": 3,
        "type": "PLANNER_RESPONSE",
        "created_at": now,
        "model": "gemini-4-neon-high",
        "input_tokens": 50,
        "cache_read_tokens": 1600,
        "output_tokens": 20
    })
    .to_string();
    let (agy_first_half, agy_second_half) = agy_late.split_at(40);
    let agy_log = agy_logs.join("transcript.jsonl");
    fs::write(&agy_log, format!("{agy_first}\n{agy_first_half}"))?;
    fs::write(
        agy_logs.join("transcript_full.jsonl"),
        format!("{agy_first}\n"),
    )?;
    write_json(
        &paths.codex.join("models_cache.json"),
        &json!({"models": [
            {"slug": "codex-example", "display_name": "Codex Example"},
            {"slug": "internal", "visibility": "hide"}
        ]}),
    )?;

    refresh_at(&paths, false)?;
    let first: Snapshot = read_json(&usage).context("missing first snapshot")?;
    ensure!(first.schema == USAGE_SCHEMA, "usage schema changed");
    let claude = first.agents[0]
        .tokens
        .as_ref()
        .context("missing Claude tokens")?;
    let codex = first.agents[1]
        .tokens
        .as_ref()
        .context("missing Codex tokens")?;
    let agy = first.agents[2]
        .tokens
        .as_ref()
        .context("missing Antigravity tokens")?;
    let agy_quota = first.agents[2]
        .quota
        .as_ref()
        .context("missing Antigravity quota")?;
    ensure!(
        agy_quota.status == Status::Ok
            && agy_quota.windows.len() == 2
            && agy_quota.windows[0].kind == "session"
            && agy_quota.windows[0].percent_used == 25
            && agy_quota.windows[1].kind == "weekly_all"
            && agy_quota.windows[1].percent_used == 10,
        "wrong Antigravity quota"
    );
    ensure!(
        agy.models.len() == 1
            && agy.models[0].usage
                == Counts {
                    input: 400,
                    output: 80,
                    cache_write: 0,
                    cache_read: 1200,
                    requests: 1,
                },
        "wrong Antigravity totals"
    );
    ensure!(
        claude.days.len() == 30 && claude.models.len() == 1,
        "wrong Claude history"
    );
    ensure!(
        claude.models[0].usage
            == Counts {
                input: 100,
                output: 50,
                cache_write: 30,
                cache_read: 300,
                requests: 1,
            },
        "wrong Claude totals"
    );
    ensure!(codex.models.is_empty(), "counted Codex's inherited tokens");

    OpenOptions::new()
        .append(true)
        .open(&claude_log)?
        .write_all(second_half.as_bytes())?;
    OpenOptions::new()
        .append(true)
        .open(&agy_log)?
        .write_all(agy_second_half.as_bytes())?;
    let archive = paths.codex.join("archived_sessions/rollout.jsonl");
    fs::rename(codex_log, &archive)?;
    let delta = codex_event(1100, 880, 60);
    writeln!(
        OpenOptions::new().append(true).open(&archive)?,
        "{delta}\n{delta}"
    )?;
    refresh_at(&paths, false)?;

    let second: Snapshot = read_json(&usage).context("missing second snapshot")?;
    let claude = second.agents[0]
        .tokens
        .as_ref()
        .context("missing Claude tokens")?;
    let codex = second.agents[1]
        .tokens
        .as_ref()
        .context("missing Codex tokens")?;
    let agy = second.agents[2]
        .tokens
        .as_ref()
        .context("missing Antigravity tokens")?;
    let quota = second.agents[0]
        .quota
        .as_ref()
        .context("missing Claude quota")?;
    ensure!(
        quota.status == Status::Ok && quota.windows[0].percent_used == 62,
        "lost prior quota"
    );
    ensure!(
        claude.models[0].usage.output == 57 && claude.models[0].usage.requests == 2,
        "lost a Claude append"
    );
    ensure!(
        agy.models[0].usage
            == Counts {
                input: 450,
                output: 100,
                cache_write: 0,
                cache_read: 2800,
                requests: 2,
            },
        "lost an Antigravity append"
    );
    ensure!(
        codex.models.len() == 1 && codex.models[0].model == "codex-example",
        "lost Codex model"
    );
    ensure!(
        codex.models[0].usage
            == Counts {
                input: 20,
                output: 10,
                cache_read: 80,
                requests: 1,
                ..Counts::default()
            },
        "wrong Codex delta"
    );
    let models: Value =
        read_json(&paths.output.join("models.json")).context("missing model catalog")?;
    ensure!(models["schema"] == MODELS_SCHEMA, "models schema changed");
    ensure!(
        models["agents"][0]["models"]
            == json!([
                {"id": "newer", "name": "newer", "thinkingLevels": ["low", "max"]}
            ]),
        "wrong Claude catalog"
    );
    ensure!(
        models["agents"][1]["models"]
            == json!([
                {"id": "codex-example", "name": "Codex Example"}
            ]),
        "wrong Codex catalog"
    );
    ensure!(
        models["agents"][2]["models"]
            == json!([
                {"id": "gemini-4-neon", "name": "Gemini Neon", "thinkingLevels": ["low", "high"]},
                {"id": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)"}
            ]),
        "wrong Antigravity catalog"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn refresh_and_incremental_scans() {
    check_refresh().unwrap();
}
