use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

use crate::storage::agent_home;

const SKILL: &str = include_str!("../skills/usage-limits/SKILL.md");

pub fn print() -> Result<()> {
    io::stdout().write_all(SKILL.as_bytes())?;
    Ok(())
}

pub fn install(agent: &str) -> Result<()> {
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
    let installed = install_at(&folder)
        .with_context(|| format!("can't install skill in {}", folder.display()))?;
    let action = if installed {
        "Installed"
    } else {
        "Kept existing"
    };
    println!("{action} {}", folder.join("SKILL.md").display());
    Ok(())
}

fn install_at(folder: &Path) -> Result<bool> {
    let destination = folder.join("SKILL.md");
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir_all(folder)?;
    let mut file = NamedTempFile::new_in(folder)?;
    file.write_all(SKILL.as_bytes())?;
    match file.persist_noclobber(&destination) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_keeps_existing_skill() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("skills/usage-limits");
        let destination = folder.join("SKILL.md");

        assert!(install_at(&folder).unwrap());
        assert_eq!(fs::read_to_string(&destination).unwrap(), SKILL);
        fs::write(&destination, "custom skill").unwrap();
        assert!(!install_at(&folder).unwrap());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "custom skill");
    }
}
