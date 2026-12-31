use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::storage::agent_home;

const SKILL: &str = include_str!("../skills/usage-limits/SKILL.md");

/// SHA-256 digests of earlier bundled revisions of `usage-limits/SKILL.md`.
/// Unmodified copies from those releases are upgraded in place by `skill install`;
/// custom edits are preserved unless `--force` is passed.
const PREVIOUS_BUNDLED_SHA256: &[&str] = &[
    // v0.1.14 / v0.1.15 (Claude Code and Codex)
    "9fd7348f9e4e501ab715f936edb2d03831d94727827ce0a8b08698cf251c3a99",
    // v0.1.16 (added Antigravity)
    "fd574522212ded49a2d047db605dac07f7d2f1d9abbbc128b315cc6510d5c784",
];

#[derive(Debug, PartialEq, Eq)]
enum InstallOutcome {
    Installed,
    Updated,
    UpToDate,
    KeptExisting,
}

pub fn print() -> Result<()> {
    io::stdout().write_all(SKILL.as_bytes())?;
    Ok(())
}

pub fn install(agent: &str, force: bool) -> Result<()> {
    let home = dirs::home_dir().context("can't locate the current user's home directory")?;
    let skills = if agent == "claude" {
        agent_home(
            env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
            &home,
            ".claude",
        )?
        .join("skills")
    } else {
        home.join(".agents/skills")
    };
    let folder = skills.join("usage-limits");
    let destination = folder.join("SKILL.md");
    let outcome = install_at(&folder, force)
        .with_context(|| format!("can't install skill in {}", folder.display()))?;
    match outcome {
        InstallOutcome::Installed => println!("Installed {}", destination.display()),
        InstallOutcome::Updated => println!("Updated {}", destination.display()),
        InstallOutcome::UpToDate => println!("Up to date {}", destination.display()),
        InstallOutcome::KeptExisting => {
            println!(
                "Kept existing {} (pass --force to overwrite)",
                destination.display()
            )
        }
    }
    Ok(())
}

fn install_at(folder: &Path, force: bool) -> Result<InstallOutcome> {
    let destination = folder.join("SKILL.md");
    match fs::symlink_metadata(&destination) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                if !force {
                    return Ok(InstallOutcome::KeptExisting);
                }
                write_skill(folder, &destination, true)?;
                return Ok(InstallOutcome::Updated);
            }
            let existing = fs::read(&destination)?;
            if existing == SKILL.as_bytes() {
                return Ok(InstallOutcome::UpToDate);
            }
            if force || is_previous_bundled(&existing) {
                write_skill(folder, &destination, true)?;
                return Ok(InstallOutcome::Updated);
            }
            return Ok(InstallOutcome::KeptExisting);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir_all(folder)?;
    if write_skill(folder, &destination, false)? {
        Ok(InstallOutcome::Installed)
    } else {
        Ok(InstallOutcome::KeptExisting)
    }
}

fn write_skill(folder: &Path, destination: &Path, overwrite: bool) -> Result<bool> {
    let mut file = NamedTempFile::new_in(folder)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.write_all(SKILL.as_bytes())?;
    file.as_file().sync_all()?;
    if overwrite {
        file.persist(destination)?;
        Ok(true)
    } else {
        match file.persist_noclobber(destination) {
            Ok(_) => Ok(true),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

fn is_previous_bundled(content: &[u8]) -> bool {
    let digest = sha256_hex(content);
    PREVIOUS_BUNDLED_SHA256.contains(&digest.as_str())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const V0_1_14_SKILL: &str = "\
---
name: usage-limits
description: Check Claude Code or Codex quota, remaining usage and reset times, or watch the five-hour and weekly limits to pause work at a threshold. Use when the user asks about quota, how much usage is left, when it resets, or whether a long run should stop near a rate limit.
---

# Usage limits

Use the provider doing the work, or the one the user names. Run `agent-usage quota claude` or `agent-usage quota codex`. In an OpenCode session, ask which of those quotas the user means if it isn't clear; AgentUsage does not track an OpenCode quota. These commands read the collector's published snapshot. They do not refresh it or start a model turn. If you're using a nondefault agent profile, confirm the collector is tracking that profile: the published snapshot is shared and the last collector run wins.

Report the percentage used, or subtract it from 100 for percentage remaining (use 0% remaining if usage exceeds 100%). Include the reset times in the user's preferred time zone if known; the command prints UTC. An unavailable window or unknown reset time stays unknown. If the command reports `STALE` or `UNREADABLE`, tell the user the reason instead of presenting cached numbers as current.

## Watch a long run

1. Read quota before starting a long run or starting a watcher. Agree on which thresholds to enforce, as **percent used**. If a requested window isn't available, tell the user and agree on what can be enforced. If a reading already meets the threshold, don't start the work.
2. Start one background watcher per run, for example `agent-usage quota claude watch 80 65` or `agent-usage quota codex watch - 65`. The numbers are the five-hour and all-model weekly limits, in that order. `-` skips that limit.
3. Monitor its output using the session's background task controls. It checks once a minute and prints changes. The watcher only reports quota; the session must act on its output. Stop the watcher when the work finishes.

| Final line | Exit | Action |
| --- | --- | --- |
| `THRESHOLD: …` | 0 | Stop the work using the session's task controls. If work is actively editing and the provider limit isn't hard yet, stop at a safe checkpoint if one is immediately available. Preserve partial edits and the run's journal. |
| `STALE: …` | 3 | Tell the user the limit can no longer be enforced. Check the collector and verify fresh readings before restarting the watcher. |
| `UNREADABLE: …` | 4 | Tell the user the limit can no longer be enforced. The snapshot or a requested window was unavailable for five consecutive checks. |

When pausing, report which threshold was reached, what finished, what was interrupted, and when the available windows reset. Use the run's own resume controls and wait for the user to resume unless they requested automatic resumption.
";

    #[test]
    fn installation_keeps_custom_skill_and_upgrades_bundled() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("skills/usage-limits");
        let destination = folder.join("SKILL.md");

        assert_eq!(
            install_at(&folder, false).unwrap(),
            InstallOutcome::Installed
        );
        assert_eq!(fs::read_to_string(&destination).unwrap(), SKILL);
        assert_eq!(
            install_at(&folder, false).unwrap(),
            InstallOutcome::UpToDate
        );

        // Unmodified earlier bundled revision upgrades automatically.
        fs::write(&destination, V0_1_14_SKILL).unwrap();
        assert_eq!(install_at(&folder, false).unwrap(), InstallOutcome::Updated);
        assert_eq!(fs::read_to_string(&destination).unwrap(), SKILL);

        // Custom edits are kept unless --force is passed.
        fs::write(&destination, "custom skill").unwrap();
        assert_eq!(
            install_at(&folder, false).unwrap(),
            InstallOutcome::KeptExisting
        );
        assert_eq!(fs::read_to_string(&destination).unwrap(), "custom skill");

        assert_eq!(install_at(&folder, true).unwrap(), InstallOutcome::Updated);
        assert_eq!(fs::read_to_string(&destination).unwrap(), SKILL);
    }
}
