//! Skytender agent: autonomous backup agent for a single node.
//!
//! * [`config`]   – load/validate/create the TOML configuration
//! * [`schedule`] – scheduling logic (cron, opportunistic, catch-up, conditions)
//! * [`restic`]   – restic as a child process, JSON parsing
//! * [`job`]      – a backup run including repo init and lock cleanup
//! * [`store`]    – SQLite: job history, plan state, event buffer
//! * [`daemon`]   – main loop, signals, control socket
//! * [`control`]  – local control protocol for the CLI
//! * [`platform`] – power, keep-awake, default excludes

pub mod api;
pub mod config;
pub mod control;
pub mod daemon;
pub mod identity;
pub mod job;
pub mod mail;
pub mod platform;
pub mod restic;
pub mod schedule;
pub mod secrets;
pub mod store;

/// Human-readable bytes (binary units).
pub fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{b} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// Mbit/s with one decimal below 10, e.g. "3.4 Mbit/s", "92 Mbit/s".
fn fmt_mbit(v: f64) -> String {
    // 9.95 and up would round to "10.0"
    if v < 9.95 { format!("{v:.1} Mbit/s") } else { format!("{v:.0} Mbit/s") }
}

/// Current and average speed of a running backup, e.g. "92 Mbit/s (avg 85 Mbit/s)".
pub fn fmt_transfer(t: &skytender_proto::status::Transfer) -> String {
    format!("{} (avg {})", fmt_mbit(t.current_mbit_s), fmt_mbit(t.average_mbit_s))
}

#[cfg(test)]
mod tests {
    #[test]
    fn transfer() {
        let t = skytender_proto::status::Transfer { bytes: 1, current_mbit_s: 92.4, average_mbit_s: 9.94 };
        assert_eq!(super::fmt_transfer(&t), "92 Mbit/s (avg 9.9 Mbit/s)");
        assert_eq!(super::fmt_mbit(9.96), "10 Mbit/s");
        assert_eq!(super::fmt_mbit(0.0), "0.0 Mbit/s");
    }

    #[test]
    fn bytes() {
        assert_eq!(super::fmt_bytes(512), "512 B");
        assert_eq!(super::fmt_bytes(1536), "1.5 KiB");
        assert_eq!(super::fmt_bytes(6_606_952_988), "6.2 GiB");
    }
}
