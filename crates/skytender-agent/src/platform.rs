//! Platform specifics: power supply, keeping the machine awake during a backup,
//! default excludes.
//!
//! Deliberately without FFI: macOS via `pmset`/`caffeinate`, Linux via sysfs.
//! The daemon detects sleep from the jump between the wall clock and the
//! monotonic clock (on both platforms `Instant` stands still during sleep).

use skytender_proto::status::PowerInfo;

/// Current power status; `None` if it can't be determined.
pub async fn power_info() -> Option<PowerInfo> {
    #[cfg(target_os = "macos")]
    {
        let out = tokio::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().await.ok()?;
        parse_pmset(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(target_os = "macos"))]
    {
        tokio::task::spawn_blocking(|| linux_power(std::path::Path::new("/sys/class/power_supply")))
            .await
            .ok()
            .flatten()
    }
}

/// Parses `pmset -g batt`, e.g.
/// ```text
/// Now drawing from 'Battery Power'
///  -InternalBattery-0 (id=1234)<TAB>76%; discharging; 4:12 remaining present: true
/// ```
pub fn parse_pmset(s: &str) -> Option<PowerInfo> {
    let first = s.lines().next()?;
    let on_ac = if first.contains("'AC Power'") {
        true
    } else if first.contains("'Battery Power'") {
        false
    } else {
        return None;
    };
    let battery_percent = s
        .lines()
        .find(|l| l.contains("InternalBattery"))
        .and_then(|l| l.split('\t').nth(1))
        .and_then(|rest| rest.split('%').next())
        .and_then(|p| p.trim().parse().ok());
    Some(PowerInfo { on_ac, battery_percent })
}

/// Reads `/sys/class/power_supply/*`. Without a battery the machine counts as "on AC power".
pub fn linux_power(root: &std::path::Path) -> Option<PowerInfo> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
    let mut mains_online = None;
    let mut battery = None;
    let mut discharging = false;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        match read(dir.join("type")).as_deref() {
            Some("Mains") | Some("USB") => {
                let online = read(dir.join("online")).as_deref() == Some("1");
                mains_online = Some(mains_online.unwrap_or(false) || online);
            }
            Some("Battery") => {
                if read(dir.join("scope")).as_deref() == Some("Device") {
                    continue; // ignore mouse/keyboard batteries
                }
                battery = read(dir.join("capacity")).and_then(|c| c.parse::<u8>().ok()).or(battery);
                discharging |= read(dir.join("status")).as_deref() == Some("Discharging");
            }
            _ => {}
        }
    }
    let on_ac = match (mains_online, battery) {
        (Some(m), _) => m && !discharging,
        (None, Some(_)) => !discharging,
        (None, None) => true,
    };
    Some(PowerInfo { on_ac, battery_percent: battery })
}

/// Keeps the machine awake while process `pid` is running – macOS: `caffeinate -i -s -w`.
/// `-i` prevents idle sleep, on battery too; `-s` prevents system sleep, but according to
/// Apple only on AC power. On battery the laptop therefore still sleeps when the lid is closed
/// or when it was only in a dark wake; the run then continues or is retried after wake-up.
/// The returned child process is killed on drop.
pub fn keep_awake(pid: u32) -> Option<tokio::process::Child> {
    #[cfg(target_os = "macos")]
    {
        tokio::process::Command::new("/usr/bin/caffeinate")
            .args(["-i", "-s", "-w", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .inspect_err(|e| tracing::warn!("caffeinate not started, the Mac may sleep during this job: {e}"))
            .ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid; // Linux nodes are servers/VMs; laptop support via a logind inhibitor later
        None
    }
}

/// Default excludes per operating system (restic patterns).
pub fn default_excludes() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &[
            "/Users/*/Library/Caches",
            "/Users/*/Library/Containers/*/Data/Library/Caches",
            "/Users/*/Library/Logs",
            "/Users/*/.Trash",
            "/Users/*/.cache",
            "/Library/Caches",
            "/System/Volumes",
            "/Volumes",
            "/private/var/vm",
            "/private/var/folders",
            "/.Spotlight-V100",
            "/.fseventsd",
            "/.DocumentRevisions-V100",
            "/.MobileBackups",
            "/.Trashes",
        ]
    } else {
        &[
            "/proc",
            "/sys",
            "/dev",
            "/run",
            "/tmp",
            "/var/tmp",
            "/var/cache",
            "/var/lib/libvirt/images",
            "/var/lib/docker/overlay2",
            "/home/*/.cache",
            "/root/.cache",
            "/lost+found",
            "/swapfile",
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_battery() {
        let s = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=21364835)\t76%; discharging; 4:12 remaining present: true\n";
        assert_eq!(parse_pmset(s), Some(PowerInfo { on_ac: false, battery_percent: Some(76) }));
    }

    #[test]
    fn pmset_ac_desktop() {
        assert_eq!(
            parse_pmset("Now drawing from 'AC Power'\n"),
            Some(PowerInfo { on_ac: true, battery_percent: None })
        );
        assert_eq!(parse_pmset("garbage"), None);
    }

    #[test]
    fn linux_sysfs() {
        let d = tempfile::tempdir().unwrap();
        let mk = |name: &str, files: &[(&str, &str)]| {
            let p = d.path().join(name);
            std::fs::create_dir(&p).unwrap();
            for (f, v) in files {
                std::fs::write(p.join(f), format!("{v}\n")).unwrap();
            }
        };
        // Server without a battery
        assert_eq!(linux_power(d.path()), Some(PowerInfo { on_ac: true, battery_percent: None }));
        mk("AC", &[("type", "Mains"), ("online", "0")]);
        mk("BAT0", &[("type", "Battery"), ("capacity", "41"), ("status", "Discharging")]);
        mk("hidpp_battery_0", &[("type", "Battery"), ("scope", "Device"), ("capacity", "5")]);
        assert_eq!(linux_power(d.path()), Some(PowerInfo { on_ac: false, battery_percent: Some(41) }));
    }
}
