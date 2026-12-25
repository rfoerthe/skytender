//! Names for the browser certificate only. Never derive them from an HTTP request.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, DnsName, ServerName};

pub(super) struct WebNames {
    pub dns: Vec<String>,
    pub ips: Vec<IpAddr>,
}

impl WebNames {
    pub fn detect() -> Self {
        let host = hostname::get().ok().and_then(|h| h.into_string().ok()).unwrap_or_else(|| "localhost".into());
        let mut ips = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
        for itf in if_addrs::get_if_addrs().unwrap_or_default() {
            if !itf.is_loopback() && itf.ip().is_ipv4() && !skytender_pki::discovery::is_virtual_interface(&itf.name) {
                ips.push(itf.ip());
            }
        }
        ips.sort();
        ips.dedup();

        let mut names = Self::for_host(&host, ips);
        let fqdn = std::env::var("SKYTENDER_WEB_FQDN").ok();
        let conf = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        names.add_fqdn(fqdn.as_deref(), &conf);
        names
    }

    fn add_fqdn(&mut self, configured: Option<&str>, conf: &str) {
        if let Some(name) = configured {
            let name = normalize(name);
            if name.contains('.') && valid_name(&name) {
                self.add(name);
                return;
            }
            tracing::warn!("ignoring invalid SKYTENDER_WEB_FQDN");
        }
        let candidates = self.candidates(conf);
        if let Some(name) = resolve(candidates, self.ips.clone()) {
            self.add(name);
        }
    }

    fn for_host(host: &str, ips: Vec<IpAddr>) -> Self {
        let host = normalize(host);
        let short = host.split('.').next().filter(|s| valid_name(s)).unwrap_or("localhost");
        let mut names = Self { dns: vec![short.to_owned(), format!("{short}.local")], ips };
        names.add("localhost".into());
        if valid_name(&host) {
            names.add(host);
        }
        names
    }

    fn add(&mut self, name: String) {
        if !self.dns.contains(&name) {
            self.dns.push(name);
        }
    }

    fn candidates(&self, conf: &str) -> Vec<String> {
        let short = &self.dns[0];
        if short == "localhost" || self.ips.iter().all(IpAddr::is_loopback) {
            return vec![];
        }
        // The last search/domain directive takes precedence. DHCP can supply these
        // suffixes, so never use them to request a certificate for a public domain.
        let mut candidates = Vec::new();
        for line in conf.lines().rev() {
            let mut fields = line.split(['#', ';']).next().unwrap_or_default().split_whitespace();
            let limit = match fields.next() {
                Some("search") => 6,
                Some("domain") => 1,
                _ => continue,
            };
            for suffix in fields.take(limit) {
                let name = format!("{short}.{}", normalize(suffix));
                if [".internal", ".home.arpa", ".lan", ".local"].iter().any(|zone| name.ends_with(zone))
                    && valid_name(&name)
                    && !self.dns.contains(&name)
                    && !candidates.contains(&name)
                {
                    candidates.push(name);
                }
            }
            break;
        }
        candidates
    }

    /// Missing names trigger an upgrade. A temporary DNS outage must not remove
    /// working names, and changes of address alone need not rotate the certificate.
    pub fn missing_dns_name(&self, der: &[u8]) -> anyhow::Result<bool> {
        let der = CertificateDer::from(der);
        let cert = rustls::server::ParsedCertificate::try_from(&der)?;
        for name in &self.dns {
            let server = ServerName::try_from(name.as_str())?;
            if rustls::client::verify_server_name(&cert, &server).is_err() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn normalize(name: &str) -> String {
    let name = name.trim();
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

fn valid_name(name: &str) -> bool {
    !name.ends_with('.') && !name.contains('_') && DnsName::try_from(name).is_ok()
}

/// Bound the wait for the OS resolver, including on startup without a network.
/// The trailing dot prevents a second search suffix from changing the lookup.
fn resolve(candidates: Vec<String>, ips: Vec<IpAddr>) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("web-dns".into())
        .spawn(move || {
            let found = find_local(candidates, &ips, |name| (name, 0).to_socket_addrs());
            let _ = tx.send(found);
        })
        .ok()?;
    rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
}

fn find_local<I: Iterator<Item = std::net::SocketAddr>>(
    candidates: Vec<String>,
    ips: &[IpAddr],
    lookup: impl Fn(&str) -> std::io::Result<I>,
) -> Option<String> {
    candidates.into_iter().find(|name| {
        lookup(&format!("{name}."))
            .is_ok_and(|mut addrs| addrs.any(|addr| !addr.ip().is_loopback() && ips.contains(&addr.ip())))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::{Fleet, issue_web_cert};
    use skytender_pki::identity::pem_to_der;

    fn names(host: &str) -> WebNames {
        WebNames::for_host(host, vec!["127.0.0.1".parse().unwrap(), "192.0.2.8".parse().unwrap()])
    }

    #[test]
    fn search_requires_an_absolute_match_on_a_lan_interface() {
        let names = names("Backup.local.");
        let conf =
            "domain stale.internal\nsearch public.example local bad!.lan home.arpa vpn.lan LAN.Internal. # ignore.lan";
        let candidates = names.candidates(conf);
        assert_eq!(candidates, ["backup.home.arpa", "backup.vpn.lan", "backup.lan.internal"]);
        let found = find_local(candidates, &names.ips, |query| {
            let answers = match query {
                "backup.home.arpa." => return Err(std::io::ErrorKind::NotFound.into()),
                "backup.vpn.lan." => vec!["127.0.0.1:0", "192.0.2.99:0"],
                "backup.lan.internal." => vec!["192.0.2.8:0"],
                _ => panic!("unexpected lookup: {query}"),
            };
            Ok(answers.into_iter().map(|addr| addr.parse().unwrap()))
        });
        assert_eq!(found.as_deref(), Some("backup.lan.internal"));
        assert_eq!(names.candidates("domain home.arpa"), ["backup.home.arpa"]);
        assert!(names.candidates("search *.internal other.example ; private.lan").is_empty());
    }

    #[test]
    fn full_hostname_and_configured_name_are_normalized_and_unique() {
        let mut names = names("Backup.Office.Example.");
        names.add_fqdn(Some("BACKUP.office.example"), "");
        names.add_fqdn(Some("dashboard.example.org."), "search lan.internal");
        names.add_fqdn(Some("*.example.org"), "");
        names.add_fqdn(Some("192.0.2.9"), "");
        assert_eq!(
            names.dns,
            ["backup", "backup.local", "localhost", "backup.office.example", "dashboard.example.org"]
        );
    }

    #[test]
    fn existing_fleet_upgrades_only_the_web_certificate_once() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        Fleet::init(data, "test").unwrap();
        let before = Fleet::load(data).unwrap();
        issue_web_cert(&before.dir, &before.ca, &before.server_id, names("backup")).unwrap();
        let old = Fleet::load(data).unwrap();
        assert!(old.renew_certificates(names("backup.lan.internal")).unwrap());
        let new = Fleet::load(data).unwrap();
        assert_eq!(old.ca.cert_pem, new.ca.cert_pem);
        assert_eq!(old.server_cert, new.server_cert);
        assert_ne!(old.web_cert, new.web_cert);
        skytender_pki::tls::web_server(&new.web_cert, &new.web_key).unwrap();

        let der = CertificateDer::from(pem_to_der(&new.web_cert).unwrap());
        let cert = rustls::server::ParsedCertificate::try_from(&der).unwrap();
        for name in ["backup", "backup.local", "localhost", "backup.lan.internal", "127.0.0.1", "192.0.2.8"] {
            rustls::client::verify_server_name(&cert, &ServerName::try_from(name).unwrap()).unwrap();
        }
        assert!(!new.renew_certificates(names("backup.lan.internal")).unwrap());
        assert!(!new.renew_certificates(names("backup")).unwrap());
        assert_eq!(new.web_cert, Fleet::load(data).unwrap().web_cert);
    }
}
