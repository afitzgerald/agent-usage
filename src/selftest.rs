use std::fs::{self, OpenOptions};
use std::io::Write;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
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
    let paths = Paths::new(
        root.path().join("output"),
        root.path(),
        Some(root.path().join("claude").as_os_str()),
        Some(root.path().join("codex").as_os_str()),
    )?;
    fs::create_dir_all(&paths.output)?;
    fs::create_dir_all(paths.claude.join("projects"))?;
    fs::create_dir_all(paths.claude.join("cache/model-catalog"))?;
    fs::create_dir_all(paths.codex.join("sessions"))?;
    fs::create_dir_all(paths.codex.join("archived_sessions"))?;
    let now = Timestamp(Utc::now());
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
    Ok(())
}

#[cfg(test)]
#[test]
fn refresh_and_incremental_scans() {
    check_refresh().unwrap();
}
