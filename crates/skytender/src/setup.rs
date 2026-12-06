//! `skytender server setup`: makes this machine a Skytender server in one step.
//!
//! Runs as root. Makes sure the server's system user exists (macOS: creates `_skytender`
//! with the alias `skytender`; Linux: the package's sysusers entry has created `skytender`),
//! prepares the data directory, creates the fleet or imports a bundle, hands the data over to
//! the server user and starts the service (launchd or systemd). The fleet itself is created by
//! the caller (`main.rs`), so `setup` prints the same output as `init`/`import-bundle`.
//!
//! [`prepare`] is the part without fleet and start; the macOS package calls it on updates
//! (`skytender server prepare`), so servers set up by earlier packages, which ran as root,
//! move to the server user.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

const MAC_USER: &str = "_skytender";
const MAC_ALIAS: &str = "skytender";
const MAC_REAL_NAME: &str = "Skytender management server";
const MAC_DATA: &str = "/Library/Application Support/skytender-server";
const MAC_LOG: &str = "/Library/Logs/skytender/server.log";
const MAC_PLIST_SRC: &str = "/usr/local/share/skytender/de.skytender.server.plist";
const MAC_PLIST: &str = "/Library/LaunchDaemons/de.skytender.server.plist";
const MAC_LABEL: &str = "de.skytender.server";
const LINUX_USER: &str = "skytender";
const LINUX_DATA: &str = "/var/lib/skytender-server";
const LINUX_UNIT: &str = "skytender-server";

/// Range for the macOS system user's UID/GID; searched from the top, like other daemons do.
const MAC_ID_RANGE: std::ops::RangeInclusive<u32> = 200..=499;

/// The server's system user.
#[derive(Debug, Clone, Copy)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
}

/// Data directory the service runs with (fixed in the launchd plist and the systemd unit).
pub fn data_dir() -> PathBuf {
    PathBuf::from(if cfg!(target_os = "macos") { MAC_DATA } else { LINUX_DATA })
}

pub fn user_name() -> &'static str {
    if cfg!(target_os = "macos") { MAC_USER } else { LINUX_USER }
}

pub fn require_root() -> Result<()> {
    let out = Command::new("id").arg("-u").output().context("running id")?;
    if String::from_utf8_lossy(&out.stdout).trim() != "0" {
        bail!("run this as root: sudo skytender server …");
    }
    Ok(())
}

/// Whether a fleet already exists in `data` (set up before).
pub fn is_set_up(data: &Path) -> bool {
    data.join("fleet").join("ca.pem").exists()
}

/// System user, data directory and log, without fleet and without starting anything.
/// Idempotent; hands over files that belong to someone else (servers that ran as root).
pub fn prepare() -> Result<Account> {
    let acct = ensure_account()?;
    let data = data_dir();
    if !data.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&data)?;
    }
    hand_over(&data, acct)?;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700))?;
    if cfg!(target_os = "macos") {
        let log = Path::new(MAC_LOG);
        if let Some(dir) = log.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::OpenOptions::new().create(true).append(true).open(log)?;
        fs::set_permissions(log, fs::Permissions::from_mode(0o600))?;
        std::os::unix::fs::lchown(log, Some(acct.uid), Some(acct.gid))?;
    }
    Ok(acct)
}

/// Gives `dir` and everything in it to the server user (without following symlinks).
pub fn hand_over(dir: &Path, acct: Account) -> Result<()> {
    std::os::unix::fs::lchown(dir, Some(acct.uid), Some(acct.gid))
        .with_context(|| format!("chown {}", dir.display()))?;
    if fs::symlink_metadata(dir)?.is_dir() {
        for entry in fs::read_dir(dir)? {
            hand_over(&entry?.path(), acct)?;
        }
    }
    Ok(())
}

/// Starts the server service, or restarts it if it is running; enabled for every boot.
pub fn start_service() -> Result<()> {
    if cfg!(target_os = "macos") {
        let src = Path::new(MAC_PLIST_SRC);
        if !src.exists() {
            bail!("{} is missing; install the Skytender package first", src.display());
        }
        fs::copy(src, MAC_PLIST).with_context(|| format!("copying the plist to {MAC_PLIST}"))?;
        fs::set_permissions(MAC_PLIST, fs::Permissions::from_mode(0o644))?;
        // Whoever runs setup wants the server running: undo a `launchctl disable`, which would
        // otherwise make bootstrap fail with "Input/output error".
        run("launchctl", &["enable", &format!("system/{MAC_LABEL}")])?;
        let _ = Command::new("launchctl").args(["bootout", &format!("system/{MAC_LABEL}")]).output();
        // bootout returns before launchd has removed the job; bootstrap fails until it has.
        let mut last = String::new();
        for _ in 0..20 {
            let out = Command::new("launchctl").args(["bootstrap", "system", MAC_PLIST]).output()?;
            if out.status.success() {
                return Ok(());
            }
            last = String::from_utf8_lossy(&out.stderr).trim().to_string();
            std::thread::sleep(Duration::from_millis(500));
        }
        bail!("launchctl bootstrap {MAC_PLIST}: {last}");
    }
    run("systemctl", &["enable", LINUX_UNIT])?;
    run("systemctl", &["restart", LINUX_UNIT])
}

/// How the server's log is read on this platform.
pub fn log_hint() -> &'static str {
    if cfg!(target_os = "macos") { MAC_LOG } else { "journalctl -u skytender-server" }
}

fn ensure_account() -> Result<Account> {
    if let Some(a) = lookup(user_name())? {
        return Ok(a);
    }
    if !cfg!(target_os = "macos") {
        bail!("system user {LINUX_USER} is missing; reinstall the Skytender package (it creates the user)");
    }
    create_mac_account()?;
    lookup(MAC_USER)?.with_context(|| format!("{MAC_USER} was created but can't be found"))
}

fn lookup(name: &str) -> Result<Option<Account>> {
    let id = |flag: &str| -> Result<Option<u32>> {
        let out = Command::new("id").args([flag, name]).output().context("running id")?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse().ok())
    };
    Ok(match (id("-u")?, id("-g")?) {
        (Some(uid), Some(gid)) => Some(Account { uid, gid }),
        _ => None,
    })
}

/// Hidden system user and group `_skytender` (alias `skytender`, like Apple's `_www`/`www`),
/// no login shell, home = data directory.
fn create_mac_account() -> Result<()> {
    let group = format!("/Groups/{MAC_USER}");
    let user = format!("/Users/{MAC_USER}");
    let gid = match dscl_read(&group, "PrimaryGroupID")? {
        Some(gid) => gid,
        None => {
            let id = free_mac_id()?;
            dscl(&["-create", &group, "PrimaryGroupID", &id.to_string()])?;
            dscl(&["-create", &group, "RealName", MAC_REAL_NAME])?;
            dscl(&["-create", &group, "Password", "*"])?;
            if dscl_read(&format!("/Groups/{MAC_ALIAS}"), "PrimaryGroupID")?.is_none() {
                dscl(&["-append", &group, "RecordName", MAC_ALIAS])?;
            }
            id
        }
    };
    // Same number for user and group if it is free, otherwise the next free one
    let uid = if id_in_use("/Users", "UniqueID", gid)? { free_mac_id()? } else { gid };
    dscl(&["-create", &user, "UniqueID", &uid.to_string()])?;
    dscl(&["-create", &user, "PrimaryGroupID", &gid.to_string()])?;
    dscl(&["-create", &user, "UserShell", "/usr/bin/false"])?;
    dscl(&["-create", &user, "NFSHomeDirectory", MAC_DATA])?;
    dscl(&["-create", &user, "RealName", MAC_REAL_NAME])?;
    dscl(&["-create", &user, "Password", "*"])?;
    dscl(&["-create", &user, "IsHidden", "1"])?;
    if dscl_read(&format!("/Users/{MAC_ALIAS}"), "UniqueID")?.is_none() {
        dscl(&["-append", &user, "RecordName", MAC_ALIAS])?;
    }
    println!("System user {MAC_USER} (alias {MAC_ALIAS}) created, ID {uid}");
    Ok(())
}

fn free_mac_id() -> Result<u32> {
    let mut used = dscl_ids("/Users", "UniqueID")?;
    used.extend(dscl_ids("/Groups", "PrimaryGroupID")?);
    MAC_ID_RANGE
        .rev()
        .find(|id| !used.contains(id))
        .with_context(|| format!("no free ID for {MAC_USER} in {MAC_ID_RANGE:?}"))
}

fn id_in_use(path: &str, key: &str, id: u32) -> Result<bool> {
    Ok(dscl_ids(path, key)?.contains(&id))
}

fn dscl_ids(path: &str, key: &str) -> Result<Vec<u32>> {
    let out = Command::new("dscl").args([".", "-list", path, key]).output().context("running dscl")?;
    if !out.status.success() {
        bail!("dscl -list {path} {key}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(parse_id_list(&String::from_utf8_lossy(&out.stdout)))
}

/// `dscl . -list /Users UniqueID` → the IDs (second column).
fn parse_id_list(text: &str) -> Vec<u32> {
    text.lines().filter_map(|l| l.split_whitespace().nth(1)?.parse().ok()).collect()
}

/// A numeric attribute of a record, `None` if the record doesn't exist.
fn dscl_read(record: &str, key: &str) -> Result<Option<u32>> {
    let out = Command::new("dscl").args([".", "-read", record, key]).output().context("running dscl")?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8_lossy(&out.stdout).split_whitespace().nth(1).and_then(|v| v.parse().ok()))
}

fn dscl(args: &[&str]) -> Result<()> {
    let mut all = vec!["."];
    all.extend_from_slice(args);
    run("dscl", &all)
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(cmd).args(args).output().with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dscl_id_lists() {
        let text = "_www                     70\nroot                     0\n_skytender               499\nodd\n";
        assert_eq!(parse_id_list(text), vec![70, 0, 499]);
    }

    #[test]
    fn hands_over_a_tree_to_the_owner_it_already_has() {
        // Without root only a chown to oneself works; that still walks the whole tree.
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("fleet/sub")).unwrap();
        fs::write(t.path().join("fleet/sub/ca.pem"), "x").unwrap();
        std::os::unix::fs::symlink("/nonexistent", t.path().join("dangling")).unwrap();
        let out = Command::new("id").arg("-un").output().unwrap();
        let me = lookup(String::from_utf8_lossy(&out.stdout).trim()).unwrap().unwrap();
        hand_over(t.path(), me).unwrap();
        assert!(!is_set_up(t.path()));
    }
}
