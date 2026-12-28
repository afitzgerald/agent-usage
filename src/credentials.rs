use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::{Paths, try_lock, write_atomic};

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuth {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: f64,
}

pub enum Store {
    File(PathBuf),
    #[cfg(target_os = "macos")]
    Keychain(keychain::Item),
}

impl Store {
    pub fn find(paths: &Paths) -> Result<Option<(Self, OAuth)>> {
        #[cfg(target_os = "macos")]
        {
            // The file can be a stale mirror when the Keychain item exists.
            let store = Self::Keychain(keychain::Item::for_profile(paths)?);
            if let Some(data) = store.read()? {
                return Ok(decode(&data)?.map(|oauth| (store, oauth)));
            }
        }
        let Some(store) = Self::file(&paths.claude.join(".credentials.json"))? else {
            return Ok(None);
        };
        Ok(store.oauth()?.map(|oauth| (store, oauth)))
    }

    fn file(path: &Path) -> io::Result<Option<Self>> {
        match fs::canonicalize(path) {
            Ok(file) => Ok(Some(Self::File(file))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn oauth(&self) -> Result<Option<OAuth>> {
        self.read()?
            .as_deref()
            .map(decode)
            .transpose()
            .map(Option::flatten)
    }

    pub fn try_lock(&self) -> Result<Option<File>> {
        match self {
            Self::File(path) => Ok(try_lock(&path.with_extension("json.agent-usage.lock"))?),
            #[cfg(target_os = "macos")]
            Self::Keychain(item) => item.try_lock(),
        }
    }

    fn read(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::File(path) => match fs::read(path) {
                Ok(data) => Ok(Some(data)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            },
            #[cfg(target_os = "macos")]
            Self::Keychain(item) => item.read(),
        }
    }

    pub fn replace(&self, previous: &OAuth, renewed: &OAuth) -> Result<()> {
        // Re-read this exact store to preserve other fields Claude Code may
        // have written and avoid overwriting a credential it has since rotated.
        let data = self.read()?.context("Claude credential disappeared")?;
        let patched = patch(&data, previous, renewed)?;
        match self {
            Self::File(path) => write_atomic(path, 0o600, |file| file.write_all(&patched)),
            #[cfg(target_os = "macos")]
            Self::Keychain(item) => item.write(&patched),
        }
    }
}

fn decode(data: &[u8]) -> Result<Option<OAuth>> {
    #[derive(Deserialize)]
    struct Credential {
        #[serde(rename = "claudeAiOauth")]
        oauth: Option<OAuth>,
    }
    // Do not include credential contents in errors.
    let parsed: Credential = serde_json::from_slice(data)
        .ok()
        .context("invalid Claude credential")?;
    Ok(parsed.oauth)
}

fn patch(data: &[u8], previous: &OAuth, renewed: &OAuth) -> Result<Vec<u8>> {
    ensure!(
        decode(data)?.as_ref() == Some(previous),
        "Claude credential changed during renewal"
    );
    let mut root: Value = serde_json::from_slice(data)?;
    let oauth = root["claudeAiOauth"]
        .as_object_mut()
        .context("missing Claude OAuth entry")?;
    oauth.insert("accessToken".into(), renewed.access_token.clone().into());
    if let Some(token) = &renewed.refresh_token {
        oauth.insert("refreshToken".into(), token.clone().into());
    }
    oauth.insert("expiresAt".into(), (renewed.expires_at as i64).into());
    Ok(serde_json::to_vec(&root)?)
}

#[cfg(target_os = "macos")]
mod keychain {
    use std::fmt::Write;
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result, bail, ensure};
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;

    use crate::storage::{Paths, try_lock};

    const BASE_SERVICE: &str = "Claude Code-credentials";

    pub struct Item {
        service: String,
        account: String,
        locks: PathBuf,
    }

    /// Claude Code hashes `CLAUDE_CONFIG_DIR` as written, before expanding
    /// `~` or resolving it. Any explicit value uses a separate slot, even one
    /// that names the default directory.
    fn service(config_dir: Option<&str>) -> String {
        let Some(config_dir) = config_dir else {
            return BASE_SERVICE.to_owned();
        };
        let normalized: String = config_dir.nfc().collect();
        let digest = Sha256::digest(normalized.as_bytes());
        format!(
            "{BASE_SERVICE}-{}",
            digest[..4]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    }

    impl Item {
        pub fn for_profile(paths: &Paths) -> Result<Self> {
            let user = Command::new("/usr/bin/id").arg("-un").output()?;
            ensure!(
                user.status.success(),
                "couldn't determine the Keychain account"
            );
            Ok(Self {
                service: service(paths.claude_override.as_deref()),
                account: String::from_utf8(user.stdout)?.trim_end().to_owned(),
                // Shared by every profile's output, so all collectors on this
                // account see the same lock.
                locks: paths.output.clone(),
            })
        }

        pub fn read(&self) -> Result<Option<Vec<u8>>> {
            let result = Command::new("/usr/bin/security")
                .args([
                    "find-generic-password",
                    "-s",
                    &self.service,
                    "-a",
                    &self.account,
                    "-w",
                ])
                .stderr(Stdio::null())
                .output()?;
            match result.status.code() {
                // errSecItemNotFound (-25300) modulo the process exit-status range.
                Some(44) => Ok(None),
                Some(0) => password(&result.stdout).map(Some),
                code => {
                    bail!("couldn't read Claude's Keychain credential (security exit {code:?})")
                }
            }
        }

        pub fn try_lock(&self) -> Result<Option<File>> {
            fs::create_dir_all(&self.locks)?;
            Ok(try_lock(
                &self
                    .locks
                    .join(format!("{}-{}.lock", self.service, self.account)),
            )?)
        }

        pub fn write(&self, data: &[u8]) -> Result<()> {
            // `security -i` truncates long lines. This preserves Claude Code's
            // Keychain ACL even when the entry includes large MCP credentials.
            let mut hex = String::with_capacity(data.len() * 2);
            for byte in data {
                write!(hex, "{byte:02x}")?;
            }
            let status = Command::new("/usr/bin/security")
                .args([
                    "add-generic-password",
                    "-U",
                    "-a",
                    &self.account,
                    "-s",
                    &self.service,
                    "-X",
                    &hex,
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            ensure!(
                status.success(),
                "couldn't update Claude's Keychain credential"
            );
            ensure!(
                self.read()?.as_deref() == Some(data),
                "couldn't verify Claude's Keychain update"
            );
            Ok(())
        }
    }

    fn password(output: &[u8]) -> Result<Vec<u8>> {
        // `security -w` emits hex when the item contains nonprintable bytes.
        let output = output.strip_suffix(b"\n").unwrap_or(output);
        if output.trim_ascii_start().starts_with(b"{") {
            return Ok(output.to_vec());
        }
        let (pairs, remainder) = output.as_chunks::<2>();
        ensure!(remainder.is_empty(), "invalid Keychain password format");
        pairs
            .iter()
            .map(|pair| {
                let digit = |byte| {
                    char::from(byte)
                        .to_digit(16)
                        .context("invalid Keychain password format")
                };
                Ok((digit(pair[0])? * 16 + digit(pair[1])?) as u8)
            })
            .collect()
    }

    #[cfg(test)]
    #[test]
    fn profile_services_never_fall_back_to_default() {
        let custom = service(Some("/tmp/claude-work"));
        assert_eq!(custom, "Claude Code-credentials-bfc1769a");
        assert_eq!(service(None), BASE_SERVICE);
        assert_ne!(custom, service(Some("/tmp/claude-personal")));
        // The raw value is hashed, so a spelling of the same folder is
        // another slot, as it is for Claude Code.
        assert_ne!(custom, service(Some("/tmp//claude-work")));
        assert_eq!(password(b"7b7d\n").unwrap(), b"{}");
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn patch_preserves_scopes_and_other_credentials() {
        let data = br#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"old","expiresAt":1,
                                        "scopes":["user:inference"]},"mcpOAuth":{"x":1}}"#;
        let previous = decode(data).unwrap().unwrap();
        let renewed = OAuth {
            access_token: "new".into(),
            refresh_token: Some("new refresh".into()),
            expires_at: 20.0,
        };
        let output = patch(data, &previous, &renewed).unwrap();
        assert!(decode(&output).unwrap().as_ref() == Some(&renewed));
        assert!(patch(&output, &previous, &renewed).is_err());
        let json: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(json["claudeAiOauth"]["scopes"][0], "user:inference");
        assert_eq!(json["mcpOAuth"]["x"], 1);
    }

    #[test]
    fn aliased_credential_paths_share_a_renewal_lock() {
        let root = tempfile::tempdir().unwrap();
        let credential = root.path().join(".credentials.json");
        fs::write(&credential, "{}").unwrap();
        let alias = root.path().join("alias.json");
        symlink(&credential, &alias).unwrap();

        let store = Store::file(&credential).unwrap().unwrap();
        let alias_store = Store::file(&alias).unwrap().unwrap();
        let lock = store.try_lock().unwrap().unwrap();
        assert!(alias_store.try_lock().unwrap().is_none());
        // Explicitly unlock before closing so a concurrent test thread mid-spawn
        // cannot briefly hold the open file description via a cloned FD.
        lock.unlock().unwrap();
        drop(lock);
        assert!(alias_store.try_lock().unwrap().is_some());
    }
}
