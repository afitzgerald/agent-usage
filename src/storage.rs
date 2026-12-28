use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

pub struct Paths {
    /// Shared by every profile: published files and locks.
    pub output: PathBuf,
    pub claude: PathBuf,
    /// `CLAUDE_CONFIG_DIR` exactly as set. Claude Code names its Keychain
    /// item after this raw value, not the resolved path.
    pub claude_override: Option<String>,
    pub codex: PathBuf,
    pub antigravity: PathBuf,
    /// Path to the `agy` CLI binary, when installed.
    pub agy: Option<PathBuf>,
    /// Empty for the default agent homes, otherwise a short hash that keeps
    /// each profile's private state apart in the shared output folder.
    profile: String,
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let home = dirs::home_dir().context("can't locate the current user's home directory")?;
        let output = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/AgentUsage")
        } else {
            let data_home = env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| home.join(".local/share"));
            data_home.join("agent-usage")
        };
        let mut paths = Self::new(
            output,
            &home,
            env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
            env::var_os("CODEX_HOME").as_deref(),
            env::var_os("ANTIGRAVITY_HOME").as_deref(),
        )?;
        paths.agy = discover_agy(&home);
        Ok(paths)
    }

    pub fn new(
        output: PathBuf,
        home: &Path,
        claude_override: Option<&OsStr>,
        codex_override: Option<&OsStr>,
        antigravity_override: Option<&OsStr>,
    ) -> Result<Self> {
        let claude_override = claude_override
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string_lossy().into_owned());
        let claude = agent_home(claude_override.as_deref().map(OsStr::new), home, ".claude")?;
        let codex = agent_home(codex_override, home, ".codex")?;
        let antigravity = agent_home(antigravity_override, home, ".gemini")?;
        let default_antigravity = antigravity == home.join(".gemini");
        let profile =
            if claude_override.is_none() && codex == home.join(".codex") && default_antigravity {
                String::new()
            } else {
                let mut key = format!(
                    "{claude_override:?}\0{}\0{}",
                    claude.display(),
                    codex.display()
                );
                if !default_antigravity {
                    key.push('\0');
                    key.push_str(&antigravity.display().to_string());
                }
                format!(
                    "-{}",
                    Sha256::digest(key.as_bytes())[..4]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                )
            };
        Ok(Self {
            output,
            claude,
            claude_override,
            codex,
            antigravity,
            agy: None,
            profile,
        })
    }

    pub fn with_agy(mut self, agy: Option<PathBuf>) -> Self {
        self.agy = agy;
        self
    }

    pub fn is_default(&self) -> bool {
        self.profile.is_empty()
    }

    /// A file only this profile reads back, such as quota or scan state.
    pub fn private(&self, name: &str) -> PathBuf {
        self.output.join(format!("{name}{}.json", self.profile))
    }
}

fn discover_agy(home: &Path) -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("AGY_BIN").filter(|value| !value.is_empty()) {
        let raw = PathBuf::from(explicit);
        let path = match raw.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => raw,
        };
        if is_executable(&path) {
            return Some(path);
        }
        eprintln!(
            "agent-usage: AGY_BIN is not an executable file: {}",
            path.display()
        );
        return None;
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("agy");
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    // launchd and systemd user services run with a minimal PATH, so check
    // common Homebrew and user install locations too.
    let fallbacks = [
        PathBuf::from("/opt/homebrew/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"),
        home.join(".local/bin/agy"),
        home.join(".gemini/antigravity-cli/bin/agy"),
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin/agy"),
    ];
    fallbacks.into_iter().find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

pub fn agent_home(value: Option<&OsStr>, home: &Path, default: &str) -> io::Result<PathBuf> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(home.join(default));
    };
    let path = PathBuf::from(value);
    if let Ok(rest) = path.strip_prefix("~") {
        Ok(home.join(rest))
    } else {
        std::path::absolute(path)
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Publishes a file other apps read, so it is world-readable like the
/// Swift collector's output.
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, 0o644, |file| {
        let mut writer = io::BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()
    })
}

pub fn write_scan_state(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, 0o600, |file| {
        let mut writer = io::BufWriter::new(file);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()
    })
}

pub fn write_atomic(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut file = NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    write(file.as_file_mut())?;
    // Flush before the rename, or a crash can leave an empty file in place
    // of the credential.
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn profiles_keep_private_state_apart() {
        let home = Path::new("/home/user");
        let default = Paths::new("/out".into(), home, None, None, None).unwrap();
        assert_eq!(default.private("state"), Path::new("/out/state.json"));
        let explicit_default = Paths::new(
            "/out".into(),
            home,
            None,
            Some(OsStr::new("~/.codex")),
            Some(OsStr::new("~/.gemini")),
        )
        .unwrap();
        assert_eq!(explicit_default.private("state"), default.private("state"));

        let work = Paths::new("/out".into(), home, Some(OsStr::new("~/work")), None, None).unwrap();
        assert_eq!(work.claude, Path::new("/home/user/work"));
        assert_eq!(work.claude_override.as_deref(), Some("~/work"));
        let state = work.private("state");
        assert_ne!(state, default.private("state"));
        assert_eq!(state.parent(), Some(Path::new("/out")));
        let codex = Paths::new("/out".into(), home, None, Some(OsStr::new("/c")), None).unwrap();
        assert_ne!(codex.private("state"), default.private("state"));
        assert_ne!(codex.private("state"), state);
        let antigravity =
            Paths::new("/out".into(), home, None, None, Some(OsStr::new("/g"))).unwrap();
        assert_ne!(antigravity.private("state"), default.private("state"));
        assert_ne!(antigravity.private("state"), state);
        assert_ne!(antigravity.private("state"), codex.private("state"));
    }

    #[test]
    fn published_files_are_world_readable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("usage.json");
        write_json(&path, &1).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }
}
