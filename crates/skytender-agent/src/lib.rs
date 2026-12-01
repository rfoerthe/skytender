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

pub mod config;
pub mod control;
pub mod api;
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

#[cfg(test)]
mod tests {
    #[test]
    fn bytes() {
        assert_eq!(super::fmt_bytes(512), "512 B");
        assert_eq!(super::fmt_bytes(1536), "1.5 KiB");
        assert_eq!(super::fmt_bytes(6_606_952_988), "6.2 GiB");
    }
}
