//! One-time migration of an installation from the project's former name `cbackup`.
//!
//! Called by the package scripts (as root) before the services start: moves the old
//! configuration and data directories to their new names and rewrites old paths in
//! `agent.toml`. Idempotent: does nothing once the old directories are gone.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// (old, new) directory pairs for this platform.
pub fn default_pairs() -> Vec<(PathBuf, PathBuf)> {
    let p = |a: &str, b: &str| (PathBuf::from(a), PathBuf::from(b));
    if cfg!(target_os = "macos") {
        vec![
            p("/Library/Application Support/cbackup", "/Library/Application Support/skytender"),
            p("/Library/Application Support/cbackup-server", "/Library/Application Support/skytender-server"),
            p("/Library/Logs/cbackup", "/Library/Logs/skytender"),
        ]
    } else {
        vec![
            p("/etc/cbackup", "/etc/skytender"),
            p("/var/lib/cbackup", "/var/lib/skytender"),
            p("/var/lib/cbackup-server", "/var/lib/skytender-server"),
        ]
    }
}

/// Moves each old directory to its new name and fixes paths in `agent.toml`.
/// Returns one line per action taken (empty if there was nothing to migrate).
pub fn run(pairs: &[(PathBuf, PathBuf)]) -> Result<Vec<String>> {
    let mut done = Vec::new();
    for (old, new) in pairs {
        if !old.is_dir() {
            continue;
        }
        if new.exists() {
            if is_empty_dir(new)? {
                // Created by the package (tmpfiles, mkdir) before the migration ran.
                fs::remove_dir(new).with_context(|| format!("removing empty {}", new.display()))?;
            } else {
                done.push(format!("skipped {}: {} already exists", old.display(), new.display()));
                continue;
            }
        }
        fs::rename(old, new).with_context(|| format!("moving {} to {}", old.display(), new.display()))?;
        done.push(format!("moved {} → {}", old.display(), new.display()));
    }
    if !done.is_empty() {
        for (_, new) in pairs {
            let toml = new.join("agent.toml");
            if toml.is_file() && rewrite_paths(&toml, pairs)? {
                done.push(format!("updated paths in {}", toml.display()));
            }
        }
    }
    Ok(done)
}

fn is_empty_dir(p: &Path) -> Result<bool> {
    Ok(p.is_dir() && fs::read_dir(p)?.next().is_none())
}

/// Replaces old directory prefixes in a config file; keeps its permissions.
fn rewrite_paths(file: &Path, pairs: &[(PathBuf, PathBuf)]) -> Result<bool> {
    let text = fs::read_to_string(file)?;
    let mut new_text = text.clone();
    for (old, new) in pairs {
        new_text = new_text.replace(&*old.to_string_lossy(), &new.to_string_lossy());
    }
    if new_text == text {
        return Ok(false);
    }
    fs::write(file, new_text).with_context(|| format!("writing {}", file.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_dirs_and_rewrites_config() {
        let t = tempfile::tempdir().unwrap();
        let (etc_old, etc_new) = (t.path().join("etc/cbackup"), t.path().join("etc/skytender"));
        let (lib_old, lib_new) = (t.path().join("lib/cbackup"), t.path().join("lib/skytender"));
        let (srv_old, srv_new) = (t.path().join("lib/cbackup-server"), t.path().join("lib/skytender-server"));
        fs::create_dir_all(etc_old.join("secrets")).unwrap();
        fs::write(etc_old.join("secrets/pcloud.password"), "pw").unwrap();
        fs::write(
            etc_old.join("agent.toml"),
            format!("state_dir = \"{}\"\nsecrets_dir = \"{}/secrets\"\n", lib_old.display(), etc_old.display()),
        )
        .unwrap();
        fs::create_dir_all(lib_old.join("identity")).unwrap();
        fs::create_dir_all(&srv_old).unwrap();
        fs::create_dir_all(&etc_new).unwrap(); // empty, as left by tmpfiles
        let pairs = vec![
            (etc_old.clone(), etc_new.clone()),
            (lib_old.clone(), lib_new.clone()),
            (srv_old.clone(), srv_new.clone()),
        ];

        let done = run(&pairs).unwrap();
        assert_eq!(done.len(), 4, "{done:?}");
        assert!(!etc_old.exists() && !lib_old.exists() && !srv_old.exists());
        assert_eq!(fs::read_to_string(etc_new.join("secrets/pcloud.password")).unwrap(), "pw");
        assert!(lib_new.join("identity").is_dir() && srv_new.is_dir());
        let toml = fs::read_to_string(etc_new.join("agent.toml")).unwrap();
        assert!(toml.contains(&format!("state_dir = \"{}\"", lib_new.display())), "{toml}");
        assert!(toml.contains(&format!("{}/secrets", etc_new.display())), "{toml}");
        assert!(!toml.contains("cbackup"), "{toml}");

        // Second run: nothing left to do.
        assert!(run(&pairs).unwrap().is_empty());
    }

    #[test]
    fn keeps_both_when_new_dir_is_in_use() {
        let t = tempfile::tempdir().unwrap();
        let (old, new) = (t.path().join("cbackup"), t.path().join("skytender"));
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("agent.toml"), "x").unwrap();
        let done = run(&[(old.clone(), new.clone())]).unwrap();
        assert!(done[0].starts_with("skipped"));
        assert!(old.is_dir());
        assert_eq!(fs::read_to_string(new.join("agent.toml")).unwrap(), "x");
    }
}
