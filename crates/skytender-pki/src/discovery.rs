//! mDNS/DNS-SD: `_cbackup._tcp.local.`; agents announce themselves, servers browse.
//!
//! Phase 0 showed that without a filter, announcements also go out over Docker/VM
//! bridges, loopback and IPv6. So we only use IPv4 on physical LAN interfaces.

use std::collections::HashMap;
use std::net::IpAddr;

use anyhow::{Context, Result};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::SERVICE;

/// Interfaces Skytender never uses (containers, VMs, VPNs, Apple internals).
const VIRTUAL_IF_PREFIXES: &[&str] = &[
    "lo",
    "docker",
    "veth",
    "br-",
    "virbr",
    "vnet",
    "tap",
    "tun",
    "utun",
    "wg",
    "zt",
    "tailscale",
    "bridge",
    "awdl",
    "llw",
    "anpi",
    "ap1",
    "cni",
    "flannel",
    "podman",
];

pub fn is_virtual_interface(name: &str) -> bool {
    VIRTUAL_IF_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn lan_daemon() -> Result<ServiceDaemon> {
    let d = ServiceDaemon::new().context("starting mDNS")?;
    d.disable_interface(IfKind::IPv6)?;
    let _ = d.disable_interface(IfKind::LoopbackV4);
    for itf in if_addrs::get_if_addrs().unwrap_or_default() {
        if itf.is_loopback() || is_virtual_interface(&itf.name) {
            let _ = d.disable_interface(IfKind::Name(itf.name.clone()));
        }
    }
    Ok(d)
}

/// An agent's TXT data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub name: String,
    pub version: String,
    pub os: String,
    /// Short fingerprint of the fleet CA, or `unpaired`.
    pub fleet: String,
    pub port: u16,
}

pub const UNPAIRED: &str = "unpaired";

/// An agent's announcement.
pub struct Announcer {
    daemon: ServiceDaemon,
    current: std::sync::Mutex<(Announcement, String)>,
}

impl Announcer {
    pub fn start(a: Announcement) -> Result<Self> {
        let daemon = lan_daemon()?;
        let fullname = register(&daemon, &a)?;
        Ok(Announcer { daemon, current: std::sync::Mutex::new((a, fullname)) })
    }

    /// New TXT data (e.g. after pairing).
    pub fn update(&self, f: impl FnOnce(&mut Announcement)) -> Result<()> {
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.daemon.unregister(&cur.1);
        f(&mut cur.0);
        cur.1 = register(&self.daemon, &cur.0)?;
        Ok(())
    }

    pub fn shutdown(&self) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(rx) = self.daemon.unregister(&cur.1) {
            let _ = rx.recv_timeout(std::time::Duration::from_secs(1));
        }
        let _ = self.daemon.shutdown();
    }
}

fn register(d: &ServiceDaemon, a: &Announcement) -> Result<String> {
    let host = hostname::get().ok().and_then(|h| h.into_string().ok()).unwrap_or_else(|| a.id.clone());
    let host = host.trim_end_matches(".local").split('.').next().unwrap_or("node").to_string();
    let props = [
        ("id", a.id.as_str()),
        ("name", a.name.as_str()),
        ("v", a.version.as_str()),
        ("os", a.os.as_str()),
        ("fleet", a.fleet.as_str()),
    ];
    let info = ServiceInfo::new(SERVICE, &a.id, &format!("{host}.local."), "", a.port, &props[..])
        .context("describing mDNS service")?
        .enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    d.register(info).context("registering mDNS service")?;
    Ok(fullname)
}

/// A discovered agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub announcement: Announcement,
    pub addrs: Vec<IpAddr>,
}

#[derive(Clone, Debug)]
pub enum BrowseEvent {
    Resolved(Found),
    /// Instance ID (node ID) has gone away.
    Removed(String),
}

/// Browses for agents; events arrive on the returned channel (std thread internally).
/// Repeated resolutions of the same node are merged (addresses combined).
pub fn browse() -> Result<(ServiceDaemon, std::sync::mpsc::Receiver<BrowseEvent>)> {
    let daemon = lan_daemon()?;
    let rx = daemon.browse(SERVICE).context("starting mDNS browse")?;
    let (tx, out) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("mdns-browse".into()).spawn(move || {
        let mut known: HashMap<String, Found> = HashMap::new();
        while let Ok(ev) = rx.recv() {
            match ev {
                ServiceEvent::ServiceResolved(s) => {
                    let get = |k: &str| s.get_property_val_str(k).unwrap_or_default().to_string();
                    let id = get("id");
                    if id.is_empty() {
                        continue;
                    }
                    let mut addrs: Vec<IpAddr> =
                        s.get_addresses().iter().map(|a| a.to_ip_addr()).filter(|a| a.is_ipv4()).collect();
                    addrs.sort();
                    addrs.dedup();
                    let found = Found {
                        announcement: Announcement {
                            id: id.clone(),
                            name: get("name"),
                            version: get("v"),
                            os: get("os"),
                            fleet: get("fleet"),
                            port: s.get_port(),
                        },
                        addrs,
                    };
                    if known.get(&id) != Some(&found) {
                        known.insert(id, found.clone());
                        if tx.send(BrowseEvent::Resolved(found)).is_err() {
                            break;
                        }
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    let id = fullname.split('.').next().unwrap_or_default().to_string();
                    known.remove(&id);
                    if tx.send(BrowseEvent::Removed(id)).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
    })?;
    Ok((daemon, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_interfaces() {
        for n in ["docker0", "veth12ab", "virbr0", "br-1234", "utun3", "awdl0", "lo0", "tailscale0"] {
            assert!(is_virtual_interface(n), "{n}");
        }
        for n in ["en0", "eth0", "enp3s0", "wlan0", "wlp2s0"] {
            assert!(!is_virtual_interface(n), "{n}");
        }
    }
}
