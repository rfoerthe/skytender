//! Fleet bundle: CA, vault key and (optionally) the database, password-encrypted.
//!
//! * **Migration:** import the bundle on the new machine → new server ID, epoch + 1
//!   (an old instance that's still running gets rejected by the agents and fences itself).
//! * **Standby:** import with `--standby <active-server>` → certificate with role
//!   `standby`, epoch unchanged, the DB arrives via replication from then on.
//! * **CA only (`--ca-only`):** new, empty DB; the server adopts the config from the
//!   agents (adoption).

use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use skytender_pki::ca::FleetCa;
use skytender_pki::identity::Role;
use skytender_pki::sealed;

use crate::db::Db;
use crate::fleet::Fleet;
use crate::role::{Mode, RoleFile};

#[derive(Serialize, Deserialize)]
struct Bundle {
    version: u32,
    created: DateTime<Utc>,
    /// Server the bundle was exported from (TLS name for a standby).
    server_id: String,
    server_name: String,
    ca_pem: String,
    ca_key: String,
    vault_key: String,
    epoch: u64,
    /// SQLite file (hex), missing for "CA only".
    db: Option<String>,
}

pub fn export(data: &Path, db: &Db, fleet: &Fleet, passphrase: &str, include_db: bool) -> Result<Vec<u8>> {
    let db_bytes = if include_db { Some(hex::encode(db.snapshot_bytes(&data.join("bundle.tmp"))?)) } else { None };
    let b = Bundle {
        version: 1,
        created: Utc::now(),
        server_id: fleet.server_id.clone(),
        server_name: db.setting("server_name")?.unwrap_or_default(),
        ca_pem: fleet.ca.cert_pem.clone(),
        ca_key: fleet.ca.key_pem().to_string(),
        vault_key: hex::encode(fleet.vault_key()),
        epoch: db.epoch()?,
        db: db_bytes,
    };
    sealed::seal(passphrase, &serde_json::to_vec(&b)?)
}

#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// Set up as standby; value = server API of the active server (`host[:8444]`).
    pub standby: Option<String>,
    /// Import only the CA, empty database (adoption via the agents).
    pub ca_only: bool,
}

pub struct Imported {
    pub server_id: String,
    pub fleet: String,
    pub epoch: u64,
    pub mode: Mode,
    /// New admin password (only when no database was included).
    pub admin_password: Option<String>,
    pub from_server: String,
    pub created: DateTime<Utc>,
}

pub fn import(bytes: &[u8], passphrase: &str, data: &Path, opts: &ImportOptions) -> Result<Imported> {
    let plain = sealed::open(passphrase, bytes)?;
    let b: Bundle = serde_json::from_slice(&plain).context("bundle contents unreadable")?;
    if b.version != 1 {
        bail!("bundle version {} is not supported", b.version);
    }
    if data.join("server.db").exists() || data.join("fleet").exists() {
        bail!("{} is not empty; import only into a new data directory", data.display());
    }
    let ca = FleetCa::from_pem(&b.ca_pem, &b.ca_key)?;
    let vault_key = hex::decode(&b.vault_key).context("vault key in bundle is corrupt")?;
    let role = if opts.standby.is_some() { Role::Standby } else { Role::Server };
    Fleet::create(data, &ca, &vault_key, role)?;

    let db_path = data.join("server.db");
    let mut admin_password = None;
    match (&b.db, opts.ca_only) {
        (Some(hexdb), false) => {
            skytender_agent::config::write_private_file(
                &db_path,
                &hex::decode(hexdb).context("DB in bundle is corrupt")?,
            )?;
        }
        _ => {
            let db = Db::open(&db_path)?;
            db.set_setting("server_name", &b.server_name)?;
            let pw = crate::auth::generate_password();
            db.set_setting("admin_hash", &crate::auth::hash_password(&pw)?)?;
            admin_password = Some(pw);
        }
    }
    let db = Db::open(&db_path)?;
    // migration: a higher epoch fences the old instance. Standby: epoch stays, arrives via replication.
    let epoch = if opts.standby.is_some() { b.epoch } else { b.epoch + 1 };
    db.set_epoch(epoch)?;

    let mut rf = RoleFile::load(data)?;
    rf.mode = if opts.standby.is_some() { Mode::Standby } else { Mode::Active };
    rf.replica_source = opts.standby.clone();
    rf.replica_server_id = opts.standby.as_ref().map(|_| b.server_id.clone());
    rf.save(data)?;
    let fleet = Fleet::load(data)?;
    Ok(Imported {
        server_id: fleet.server_id.clone(),
        fleet: fleet.fingerprint(),
        epoch,
        mode: rf.mode,
        admin_password,
        from_server: b.server_id,
        created: b.created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_import_move_standby_and_ca_only() {
        skytender_pki::install_crypto_provider();
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        crate::init(&a, "test").unwrap();
        let db = Db::open(&a.join("server.db")).unwrap();
        db.set_epoch(4).unwrap();
        db.set_setting("marker", "yes").unwrap();
        let fleet = Fleet::load(&a).unwrap();
        let pw = "a long passphrase";
        let bundle = export(&a, &db, &fleet, pw, true).unwrap();
        assert!(import(&bundle, "wrong passphrase!", &d.path().join("x"), &ImportOptions::default()).is_err());

        // migration: same CA, new server ID, epoch + 1, DB included
        let b = d.path().join("b");
        let r = import(&bundle, pw, &b, &ImportOptions::default()).unwrap();
        assert_eq!((r.mode, r.epoch, r.admin_password.is_none()), (Mode::Active, 5, true));
        assert_eq!(r.fleet, fleet.fingerprint());
        assert_ne!(r.server_id, fleet.server_id);
        assert_eq!(Db::open(&b.join("server.db")).unwrap().setting("marker").unwrap().as_deref(), Some("yes"));
        let fb = Fleet::load(&b).unwrap();
        assert_eq!(fb.role, Role::Server);
        assert_eq!(fb.vault_key(), fleet.vault_key());

        // standby: role standby, epoch stays, source stored
        let s = d.path().join("s");
        let r =
            import(&bundle, pw, &s, &ImportOptions { standby: Some("laptop:8444".into()), ca_only: false }).unwrap();
        assert_eq!((r.mode, r.epoch), (Mode::Standby, 4));
        assert_eq!(Fleet::load(&s).unwrap().role, Role::Standby);
        let rf = RoleFile::load(&s).unwrap();
        assert_eq!(rf.replica_server_id.as_deref(), Some(fleet.server_id.as_str()));

        // CA only: empty DB, new admin password
        let c = d.path().join("c");
        let r = import(&bundle, pw, &c, &ImportOptions { standby: None, ca_only: true }).unwrap();
        assert!(r.admin_password.is_some());
        assert_eq!(Db::open(&c.join("server.db")).unwrap().setting("marker").unwrap(), None);

        // not into a non-empty directory
        assert!(import(&bundle, pw, &b, &ImportOptions::default()).is_err());
    }
}
