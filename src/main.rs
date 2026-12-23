mod credentials;
mod models;
mod quota;
mod quota_command;
mod scan;
mod selftest;
mod skill;
mod snapshot;
mod storage;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use snapshot::{AgentUsage, ModelCatalog, Quota, Snapshot, Timestamp, USAGE_SCHEMA};
use storage::{Paths, read_json, write_json};

const HELP: &str = "\
usage: agent-usage [refresh [--scan] | --selftest]
       agent-usage quota <claude|codex> [watch <5-hour %|-> <weekly %|->]
       agent-usage skill [install <claude|codex|opencode>]";

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [] => refresh(false),
        [command] if command == "refresh" => refresh(false),
        [command, flag] if command == "refresh" && flag == "--scan" => refresh(true),
        [command, rest @ ..] if command == "quota" => {
            return quota_command::run(rest);
        }
        [command] if command == "skill" => skill::print(),
        [command, action, provider] if command == "skill" && action == "install" => {
            match provider.to_str() {
                Some(agent @ ("claude" | "codex" | "opencode")) => skill::install(agent),
                _ => return bad_arguments(),
            }
        }
        [flag] if flag == "--selftest" => selftest::run(),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        _ => return bad_arguments(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agent-usage: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn bad_arguments() -> ExitCode {
    eprintln!("{HELP}");
    ExitCode::from(2)
}

fn refresh(force: bool) -> Result<()> {
    let paths = Paths::discover()?;
    refresh_at(&paths, force).with_context(|| format!("refresh in {}", paths.output.display()))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshState {
    claude_home: PathBuf,
    claude_override: Option<String>,
    codex_home: PathBuf,
    claude_quota: Option<Quota>,
    codex_quota: Option<Quota>,
    renewal: quota::ClaudeState,
}

impl RefreshState {
    fn for_profiles(paths: &Paths, previous: Option<Self>) -> Self {
        let mut current = Self {
            claude_home: paths.claude.clone(),
            claude_override: paths.claude_override.clone(),
            codex_home: paths.codex.clone(),
            claude_quota: None,
            codex_quota: None,
            renewal: quota::ClaudeState::default(),
        };
        let Some(previous) = previous else {
            return current;
        };
        // Each profile has its own state file. This guards against a file
        // copied or left behind by another profile.
        if previous.claude_home == current.claude_home
            && previous.claude_override == current.claude_override
        {
            current.claude_quota = previous.claude_quota;
            current.renewal = previous.renewal;
        }
        if previous.codex_home == current.codex_home {
            current.codex_quota = previous.codex_quota;
        }
        current
    }

    /// The Swift collector kept only renewal flags in `state.json` and the last
    /// good quotas in `usage.json`. It read `~/.claude`, and `CODEX_HOME` when
    /// set, so a Swift run with `CODEX_HOME` can still seed one stale Codex
    /// quota here until the next fetch.
    fn from_swift(paths: &Paths, state: &Path, usage: &Path) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SwiftState {
            #[allow(dead_code)]
            renew_before_use: bool,
        }
        if !paths.is_default() {
            return None;
        }
        read_json::<SwiftState>(state)?;
        // Swift wrote `usage.json` before `state.json`. A newer `usage.json`
        // came from a Rust run for another profile.
        let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        if modified(usage)? > modified(state)? {
            return None;
        }
        let snapshot: Snapshot = read_json(usage)?;
        let quota = |name: &str| {
            snapshot
                .agents
                .iter()
                .find(|agent| agent.agent == name)
                .and_then(|agent| agent.quota.clone())
        };
        Some(Self {
            claude_home: paths.claude.clone(),
            claude_override: None,
            codex_home: paths.codex.clone(),
            claude_quota: quota("claude"),
            codex_quota: quota("codex"),
            // Not carried over: a pending renewal costs one extra 401, but a
            // carried rejection count could sign the user out on that 401.
            renewal: quota::ClaudeState::default(),
        })
    }
}

fn refresh_at(paths: &Paths, force: bool) -> Result<()> {
    let output = &paths.output;
    fs::create_dir_all(output)?;
    let Some(_lock) =
        storage::try_lock(&output.join("refresh.lock")).context("can't acquire refresh lock")?
    else {
        eprintln!("agent-usage: another refresh is running");
        return Ok(());
    };

    let usage_file = output.join("usage.json");
    let models_file = output.join("models.json");
    let state_file = paths.private("state");
    let claude_scan_file = paths.private("claude-scan");
    let codex_scan_file = paths.private("codex-scan");
    let previous = read_json(&state_file)
        .or_else(|| RefreshState::from_swift(paths, &state_file, &usage_file));
    let mut state = RefreshState::for_profiles(paths, previous);
    let now = Utc::now();
    let claude_due = force || quota::is_due(state.claude_quota.as_ref(), now);
    let codex_due = force || quota::is_due(state.codex_quota.as_ref(), now);
    if claude_due || codex_due {
        let client = quota::client().context("can't initialize HTTP client")?;
        if claude_due {
            state.claude_quota = Some(quota::claude::refresh(
                &client,
                paths,
                state.claude_quota.as_ref(),
                &mut state.renewal,
                now,
            ));
        }
        if codex_due {
            state.codex_quota = Some(quota::codex::refresh(
                &client,
                &paths.codex,
                state.codex_quota.as_ref(),
                now,
            ));
        }
    }
    let (claude_tokens, claude_scan) = scan::claude(
        if force {
            None
        } else {
            read_json(&claude_scan_file)
        },
        &paths.claude,
        now,
    );
    let (codex_tokens, codex_scan) = scan::codex(
        if force {
            None
        } else {
            read_json(&codex_scan_file)
        },
        &paths.codex,
        now,
    );

    write_json(
        &usage_file,
        &Snapshot {
            schema: USAGE_SCHEMA,
            generated_at: Timestamp(Utc::now()),
            agents: vec![
                AgentUsage {
                    agent: "claude".into(),
                    quota: state.claude_quota.clone(),
                    tokens: Some(claude_tokens),
                },
                AgentUsage {
                    agent: "codex".into(),
                    quota: state.codex_quota.clone(),
                    tokens: Some(codex_tokens),
                },
            ],
        },
    )?;
    // The catalog is two small cache files. Rebuild it every run so a run
    // for another profile, or a new model, shows up at once.
    let catalog = models::catalog(&paths.claude, &paths.codex, now);
    let published: Option<ModelCatalog> = read_json(&models_file);
    if models::is_due(published.as_ref(), now)
        || published.is_some_and(|published| published.agents != catalog.agents)
    {
        write_json(&models_file, &catalog)?;
    }
    write_json(&state_file, &state)?;
    // Publish before saving progress. A crash between writes replays the same
    // appends from the older state and replaces the snapshot with the result.
    storage::write_scan_state(&claude_scan_file, &claude_scan)?;
    storage::write_scan_state(&codex_scan_file, &codex_scan)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::ffi::OsStr;

    fn paths(output: &Path, claude: Option<&str>) -> Paths {
        Paths::new(
            output.to_owned(),
            Path::new("/home/user"),
            claude.map(OsStr::new),
            None,
        )
        .unwrap()
    }

    #[test]
    fn changed_profiles_do_not_inherit_quota_or_renewal_state() {
        let paths = paths(Path::new("/output"), Some("/claude"));
        let cached = |claude, explicit: Option<&str>, codex| {
            serde_json::from_value(json!({
                "claudeHome": claude, "claudeOverride": explicit, "codexHome": codex,
                "claudeQuota": {"status": "failed", "windows": []},
                "codexQuota": {"status": "ok", "windows": []},
                "renewal": {"rejectedExpiry": 1000, "consecutiveRejections": 1}
            }))
            .unwrap()
        };
        let codex = "/home/user/.codex";
        let same =
            RefreshState::for_profiles(&paths, Some(cached("/claude", Some("/claude"), codex)));
        assert!(same.claude_quota.is_some() && same.codex_quota.is_some());
        assert_eq!(
            serde_json::to_value(&same.renewal).unwrap()["consecutiveRejections"],
            1
        );

        for previous in [
            cached("/claude-other", Some("/claude-other"), codex),
            cached("/claude", Some("/claude/"), codex),
            cached("/claude", None, codex),
        ] {
            let switched = RefreshState::for_profiles(&paths, Some(previous));
            assert!(switched.claude_quota.is_none());
            assert!(switched.codex_quota.is_some());
            let renewal = serde_json::to_value(&switched.renewal).unwrap();
            assert!(renewal["rejectedExpiry"].is_null());
            assert_eq!(renewal["consecutiveRejections"], 0);
        }

        let switched = RefreshState::for_profiles(
            &paths,
            Some(cached("/claude", Some("/claude"), "/codex-other")),
        );
        assert!(switched.claude_quota.is_some());
        assert!(switched.codex_quota.is_none());
    }

    #[test]
    fn upgrade_keeps_the_swift_collectors_last_quota() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state.json");
        let usage = root.path().join("usage.json");
        fs::write(
            &usage,
            json!({"schema": 3, "generatedAt": "2026-09-30T17:05:00Z", "agents": [
                {"agent": "claude", "quota": {"status": "ok", "updatedAt": "2026-09-30T17:05:00Z",
                    "windows": [{"kind": "session", "percentUsed": 30}]}},
                {"agent": "codex", "quota": {"status": "failed", "windows": []}}
            ]})
            .to_string(),
        )
        .unwrap();
        let swift = r#"{"renewBeforeUse":true,"consecutiveRejections":1}"#;
        fs::write(&state, swift).unwrap();
        let touch = |path: &Path, seconds| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        touch(&usage, 1_000);
        touch(&state, 1_001);

        let default = paths(root.path(), None);
        let migrated = RefreshState::from_swift(&default, &state, &usage).unwrap();
        assert_eq!(migrated.claude_quota.unwrap().windows[0].percent_used, 30);
        assert!(migrated.codex_quota.is_some());
        let renewal = serde_json::to_value(&migrated.renewal).unwrap();
        assert_eq!(renewal["consecutiveRejections"], 0);

        // Another profile's Rust run published after Swift last ran.
        touch(&usage, 1_002);
        assert!(RefreshState::from_swift(&default, &state, &usage).is_none());
        touch(&usage, 1_000);

        // Swift never wrote another profile's numbers.
        assert!(
            RefreshState::from_swift(&paths(root.path(), Some("/w")), &state, &usage).is_none()
        );
        // A Rust state file is not a Swift one.
        fs::write(
            &state,
            r#"{"claudeHome":"/c","codexHome":"/x","renewal":{"consecutiveRejections":0}}"#,
        )
        .unwrap();
        assert!(RefreshState::from_swift(&default, &state, &usage).is_none());
    }
}
