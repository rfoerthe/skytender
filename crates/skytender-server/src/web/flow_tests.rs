use axum::body::{Body, to_bytes};
use serde_json::{Value, json};
use skytender_proto::api::{ManagedConfig, NodeStatus};
use tower_service::Service;

use super::*;

struct Fixture {
    st: State,
    dir: tempfile::TempDir,
}

/// A server with one paired node `n1` ("lap"), the targets `a` and `b` and the source `home`.
fn setup() -> Fixture {
    skytender_pki::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("srv");
    crate::init(&data, "test").unwrap();
    let st = crate::open_state(&data).unwrap();
    let f = Fixture { st, dir };
    f.discover();
    for name in ["a", "b"] {
        let t: Target = serde_json::from_value(json!({"name": name, "remote": "r"})).unwrap();
        f.st.db.put_target(&t).unwrap();
    }
    f.put("source", "home", json!({"name": "home", "paths": ["/x"]}));
    f
}

fn plan(name: &str, target: &str) -> Value {
    json!({"name": name, "source": "home", "target": target, "schedule": {"cron": "0 1 * * *"}})
}

const PLAN_FORM: &str = "source=home&kind=cron&cron=0+1+*+*+*&keep_daily=7&keep_weekly=4&keep_monthly=1&keep_yearly=0";

impl Fixture {
    /// The paired agent announces itself via mDNS.
    fn discover(&self) {
        let fleet = self.st.fleet().fingerprint();
        let found = skytender_pki::discovery::Found {
            announcement: skytender_pki::discovery::Announcement {
                id: "n1".into(),
                name: "lap".into(),
                version: "1.5.0".into(),
                os: "macos".into(),
                fleet: fleet.clone(),
                port: 7443,
            },
            addrs: vec![],
        };
        self.st.db.upsert_discovered(&found, &fleet).unwrap();
    }

    fn put(&self, kind: &str, name: &str, body: Value) {
        self.st.db.put_item("n1", kind, name, &body).unwrap();
        self.st.db.bump_rev("n1").unwrap();
    }

    fn node(&self) -> NodeRow {
        self.st.db.node("n1").unwrap().unwrap()
    }

    fn config(&self) -> ManagedConfig {
        agents::build_config(&self.st, &self.node()).unwrap()
    }

    fn config_targets(&self) -> Vec<String> {
        self.config().targets.into_iter().map(|t| t.name).collect()
    }

    /// Status of an agent running `config`; all its plans have succeeded, or none has.
    fn status(&self, config: &ManagedConfig, succeeded: bool) -> NodeStatus {
        let plans: Vec<Value> = config
            .plans
            .iter()
            .map(|p| {
                json!({"kind": "backup", "name": p.name, "source": p.source, "target": p.target, "enabled": true,
                    "schedule": "x", "last_success": succeeded.then(Utc::now), "last_attempt": null,
                    "last_status": succeeded.then_some("success"), "consecutive_failures": 0, "next_due": null,
                    "blocked_by": null, "queued": false})
            })
            .collect();
        serde_json::from_value(json!({
            "agent": {"node_id": "n1", "node_name": "lap", "version": "1.5.0", "restic_version": "restic 0.18.0",
                "rclone_version": null, "rev": config.rev, "epoch": config.epoch, "started_at": Utc::now(),
                "awake_since": Utc::now(), "power": null, "running": [], "plans": plans},
            "managed": true, "config": config, "remotes": ["r"], "last_event_seq": 0, "seen_epoch": config.epoch
        }))
        .unwrap()
    }

    /// What a poll does with the agent's status, up to the push.
    fn contact(&self, status: &NodeStatus) {
        let before = self.node();
        self.st.db.contact_ok("n1", status).unwrap();
        agents::adopt(&self.st, &before, status).unwrap();
    }

    /// The agent has the current config and has reported back.
    fn sync(&self, succeeded: bool) {
        self.contact(&self.status(&self.config(), succeeded));
    }

    async fn request(&self, method: &str, uri: &str, form: &str) -> (StatusCode, String, String) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("{}={}", auth::COOKIE, self.st.sessions.create()))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap();
        let resp = router(self.st.clone()).call(req).await.unwrap();
        let status = resp.status();
        let location =
            resp.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, location, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn get(&self, uri: &str) -> String {
        let (status, _, body) = self.request("GET", uri, "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    }

    async fn post(&self, uri: &str, form: &str) -> String {
        let (status, location, body) = self.request("POST", uri, form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{uri}: {body}");
        assert!(!location.contains("err="), "{uri}: {location}");
        location
    }

    /// Repo passwords the agent hands over for the emergency kit when it runs the current config.
    async fn kit_passwords(&self) -> Vec<(String, Option<String>)> {
        let agent = self.dir.path().join("agent");
        std::fs::create_dir_all(agent.join("secrets")).unwrap();
        std::fs::write(agent.join("secrets/a.password"), "pw-a").unwrap();
        let base: AgentConfig = serde_json::from_value(json!({"node_id": "n1", "node_name": "lap"})).unwrap();
        let mut cfg = skytender_agent::config::Loaded::assemble(base, Some(&self.config()), &agent.join("agent.toml"))
            .expect("the agent accepts the config");
        assert!(
            !cfg.tasks.iter().any(|t| t.kind.is_maintenance() && !cfg.cfg.plans.iter().any(|p| p.target == t.target))
        );
        // don't ask an installed rclone for its config
        cfg.rclone_config = Some(agent.join("rclone.conf"));
        skytender_agent::secrets::collect(&cfg).await.repos.into_iter().map(|r| (r.target, r.password)).collect()
    }
}

#[tokio::test]
async fn kept_backups_stay_reachable() {
    let f = setup();
    f.put("plan", "p", plan("p", "a"));
    f.sync(true);
    let msg = f.post("/nodes/n1/plans/p/delete", "backups=keep&target=a").await;
    assert!(msg.contains("are%20kept"), "{msg}");

    assert!(f.config().plans.is_empty());
    assert_eq!(f.kit_passwords().await, [("a".to_string(), Some("pw-a".to_string()))]);
    f.sync(true);
    let html = f.get("/nodes/n1").await;
    assert!(
        html.contains(r#"href="/nodes/n1/targets/a/snapshots""#) && html.contains("No plan on this node backs up to a")
    );

    // changes to the target still reach the node, and it can't be renamed
    let rev = f.node().config_rev;
    let form = "remote=r&base_path=restic&connections=8&verify_subset=5%25&name=";
    f.post("/targets/a", &format!("{form}a")).await;
    assert_eq!((f.node().config_rev, f.config().targets[0].connections), (rev + 1, 8));
    assert!(f.request("POST", "/targets/a", &format!("{form}c")).await.2.contains("be renamed"));

    // deleting the target gives the backups up, after a warning
    assert!(f.get("/targets").await.contains("It still holds backups of lap."));
    f.post("/targets/a/delete", "").await;
    assert!(f.config_targets().is_empty() && f.st.db.kept_targets("n1").unwrap().is_empty());
    assert!(f.node().config_rev > rev + 1);
}

#[tokio::test]
async fn moving_a_plan_keeps_the_old_target() {
    let f = setup();
    f.put("plan", "p", plan("p", "a"));
    f.sync(true);
    f.post("/nodes/n1/plans/p", &format!("name=p&target=b&{PLAN_FORM}")).await;
    assert_eq!(f.config_targets(), ["a", "b"]);
    // a correction before the node got the plan leaves nothing on `b`
    f.post("/nodes/n1/plans/p", &format!("name=q&target=a&{PLAN_FORM}")).await;
    assert_eq!(f.config_targets(), ["a"]);
}

#[tokio::test]
async fn targets_without_backups_are_not_kept() {
    let f = setup();
    // not on the node yet
    f.put("plan", "p", plan("p", "a"));
    f.contact(&f.status(&ManagedConfig { plans: vec![], ..f.config() }, false));
    f.post("/nodes/n1/plans/p", &format!("name=p&target=b&{PLAN_FORM}")).await;
    assert_eq!(f.config_targets(), ["b"]);
    // on the node, but never succeeded
    f.sync(false);
    f.post("/nodes/n1/plans/p/delete", "backups=keep&target=b").await;
    assert!(f.config_targets().is_empty());

    // the node is offline: it may have backed up in the meantime
    f.put("plan", "p", plan("p", "a"));
    f.sync(false);
    f.st.db.contact_error("n1", "timeout").unwrap();
    f.post("/nodes/n1/plans/p/delete", "backups=keep&target=a").await;
    assert_eq!(f.config_targets(), ["a"]);
}

#[test]
fn delete_dialog_names_the_backups_that_stay() {
    let f = setup();
    let p: Plan = serde_json::from_value(plan("p", "a")).unwrap();
    f.put("plan", "p", plan("p", "a"));
    f.put("plan", "stays", plan("stays", "a"));
    f.put("plan", "moved", plan("moved", "b"));
    let snap = |id: &str, tags: Value| -> SnapshotInfo {
        serde_json::from_value(json!({"id": id, "short_id": id, "time": Utc::now(), "hostname": "lap",
            "paths": ["/x"], "tags": tags}))
        .unwrap()
    };
    let html = |snaps: &[SnapshotInfo]| delete_backups_view(&f.st, &f.node(), &p, snaps).render().unwrap();
    let own = snap("1", json!(["plan:p"]));
    assert!(!html(std::slice::from_ref(&own)).contains(r#"name="orphan""#));
    let tags = [json!(["plan:old"]), json!([]), json!(["plan:moved"]), json!(["plan:stays"])];
    let all = html(&[vec![own], tags.map(|t| snap("2", t)).to_vec()].concat());
    for orphan in ["old", "", "moved"] {
        assert!(all.contains(&format!(r#"name="orphan" value="{orphan}""#)), "{orphan}: {all}");
    }
    assert_eq!(all.matches(r#"name="orphan""#).count(), 3, "{all}");
}

#[tokio::test]
async fn a_target_may_be_called_rclone() {
    let f = setup();
    crate::rclone::save(&f.st, "[r]\ntype = pcloud\n").await.unwrap();
    f.post("/targets/new", "name=rclone&remote=r&base_path=restic&connections=16&verify_subset=5%25").await;
    f.get("/targets/rclone").await;
    f.post("/targets/rclone/delete", "").await;
    assert!(f.st.db.target("rclone").unwrap().is_none());
    assert!(crate::rclone::load(&f.st).unwrap().is_some(), "the central rclone.conf is still there");

    let html = f.get("/targets").await;
    assert!(html.contains(r#"action="/rclone/delete""#) && html.contains(r#"action="/rclone/token""#));
    f.post("/rclone/delete", "").await;
    assert!(crate::rclone::load(&f.st).unwrap().is_none());
}

#[tokio::test]
async fn deleted_items_do_not_come_back() {
    let f = setup();
    f.put("plan", "p", plan("p", "a"));
    let running = f.config();
    f.sync(false);
    // the node is offline while everything is deleted
    f.post("/nodes/n1/plans/p/delete", "backups=keep&target=a").await;
    f.post("/nodes/n1/sources/home/delete", "").await;
    assert!(!f.get("/nodes/n1").await.contains("data-plan-delete="), "a deleted plan isn't listed any more");
    // back online, still with the old config
    f.contact(&f.status(&running, false));
    assert!(f.st.db.plans("n1").unwrap().is_empty() && f.st.db.sources("n1").unwrap().is_empty());
    assert!(f.node().config_rev > running.rev, "and the agent gets the empty config");
}

#[tokio::test]
async fn forgotten_nodes_leave_nothing_behind() {
    let f = setup();
    f.put("plan", "p", plan("p", "a"));
    f.sync(true);
    f.post("/nodes/n1/plans/p/delete", "backups=keep&target=a").await;
    f.post("/nodes/n1/sources/home/delete", "").await;
    f.sync(true);
    let running = f.config();
    let html = f.get("/nodes/n1").await;
    assert!(html.contains("repo passwords") && html.contains("skytender agent unpair"));

    crate::alerts::raise(&f.st, "config:n1", "config", Some("n1"), None, "Config rejected").await;
    crate::alerts::evaluate(&f.st).await;
    assert_eq!(f.st.db.open_alert_keys().unwrap(), ["config:n1"], "stays open while the node is there");
    f.post("/nodes/n1/forget", "").await;
    assert!(f.st.db.open_alert_keys().unwrap().is_empty());
    assert!(f.st.db.target_keepers("a").unwrap().is_empty());

    // an alert left behind by an earlier version, or raised by a poll that was still running
    crate::alerts::raise(&f.st, "config:n1", "config", Some("n1"), None, "Config rejected").await;
    crate::alerts::evaluate(&f.st).await;
    assert!(f.st.db.open_alert_keys().unwrap().is_empty());

    // it is still paired and comes back: its config is adopted, including the kept target
    f.discover();
    f.contact(&f.status(&running, true));
    assert_eq!(f.st.db.kept_targets("n1").unwrap(), ["a"]);
    assert_eq!(f.node().config_rev, running.rev);
}

/// As if the node had been paired a month ago.
fn paired_long_ago(f: &Fixture) {
    let c = rusqlite::Connection::open(crate::db_path(&f.st.data)).unwrap();
    let then = (Utc::now() - chrono::Duration::days(30)).to_rfc3339();
    assert_eq!(c.execute("UPDATE nodes SET paired_at = ?1", [then]).unwrap(), 1);
}

async fn alert_keys(f: &Fixture) -> Vec<String> {
    crate::alerts::evaluate(&f.st).await;
    f.st.db.open_alert_keys().unwrap()
}

/// The agent's last contact, with all plans' last success (and last contact) `days` ago.
fn succeeded(f: &Fixture, days: i64) {
    let mut s = f.status(&f.config(), true);
    s.agent.plans.iter_mut().for_each(|p| p.last_success = Some(Utc::now() - chrono::Duration::days(days)));
    f.contact(&s);
}

#[tokio::test]
async fn new_and_changed_plans_are_not_overdue_yet() {
    let f = setup();
    paired_long_ago(&f);
    f.post("/nodes/n1/plans/new", &format!("name=p&target=a&enabled=on&{PLAN_FORM}")).await;
    f.sync(false);
    assert!(alert_keys(&f).await.is_empty(), "just created");
    assert!(f.get("/").await.contains("1 without a successful run yet"));

    // renamed: the agent starts from scratch under the new name
    f.post("/nodes/n1/plans/p", &format!("name=q&target=a&enabled=on&{PLAN_FORM}")).await;
    f.sync(false);
    assert!(alert_keys(&f).await.is_empty(), "just renamed");
    assert!(f.st.db.plan_since("n1", "p").unwrap().is_none());

    // switched on again after a long break
    f.post("/nodes/n1/plans/q", &format!("name=q&target=a&{PLAN_FORM}")).await;
    succeeded(&f, 20);
    assert!(alert_keys(&f).await.is_empty(), "off");
    f.post("/nodes/n1/plans/q", &format!("name=q&target=a&enabled=on&{PLAN_FORM}")).await;
    succeeded(&f, 20);
    assert!(alert_keys(&f).await.is_empty(), "just switched on");

    // any other change doesn't put the alert off
    let since = f.st.db.plan_since("n1", "q").unwrap();
    assert!(since.is_some());
    f.post("/nodes/n1/plans/q", &format!("name=q&target=a&enabled=on&tags=x&{PLAN_FORM}")).await;
    assert_eq!(f.st.db.plan_since("n1", "q").unwrap(), since);
}

#[tokio::test]
async fn dashboard_and_alerts_agree_on_overdue_plans() {
    let f = setup();
    paired_long_ago(&f);
    f.put("plan", "p", plan("p", "a"));
    succeeded(&f, 0);
    assert!(alert_keys(&f).await.is_empty());
    assert!(f.get("/").await.contains("all plans succeeded"));

    succeeded(&f, 5);
    assert_eq!(alert_keys(&f).await, ["overdue:n1:p"]);
    let html = f.get("/").await;
    assert!(!html.contains("all plans succeeded") && html.contains(r#"<div class="d bad">1 overdue</div>"#), "{html}");
    assert!(html.contains("1 overdue</span>") && html.contains("0 ok</span>"), "{html}");
    assert!(f.get("/nodes/n1").await.contains(r#"<span class="dot warn">overdue</span>"#));

    // it recovers
    succeeded(&f, 0);
    assert!(alert_keys(&f).await.is_empty());
    assert!(f.get("/").await.contains("all plans succeeded"));
}

/// Moves the last contact with the node into the past.
fn last_contact(f: &Fixture, ago: chrono::Duration) {
    let c = rusqlite::Connection::open(crate::db_path(&f.st.data)).unwrap();
    assert_eq!(c.execute("UPDATE nodes SET last_contact = ?1", [(Utc::now() - ago).to_rfc3339()]).unwrap(), 1);
}

#[tokio::test]
async fn offline_node_is_not_overdue_until_it_had_time_to_catch_up() {
    let f = setup();
    paired_long_ago(&f);
    f.put("plan", "p", plan("p", "a"));
    let healthy = "all plans succeeded";

    // switched off right after a backup, 5 days ago
    succeeded(&f, 5);
    last_contact(&f, chrono::Duration::days(5));
    assert!(alert_keys(&f).await.is_empty(), "offline");
    assert!(f.get("/").await.contains(healthy));

    // back, but the backup hasn't run yet
    succeeded(&f, 5);
    assert_eq!(f.st.db.absences("n1").unwrap().len(), 1);
    assert!(alert_keys(&f).await.is_empty(), "just back");
    assert!(f.get("/").await.contains(healthy));

    // still no backup after four hours online
    let c = rusqlite::Connection::open(crate::db_path(&f.st.data)).unwrap();
    let back = (Utc::now() - chrono::Duration::hours(4)).to_rfc3339();
    assert_eq!(c.execute("UPDATE absences SET back = ?1", [back]).unwrap(), 1);
    assert_eq!(alert_keys(&f).await, ["overdue:n1:p"]);
    assert!(f.get("/").await.contains(r#"<div class="d bad">1 overdue</div>"#));

    // the alert stays open when the node goes offline again, and closes with the next backup
    last_contact(&f, chrono::Duration::minutes(30));
    assert_eq!(alert_keys(&f).await, ["overdue:n1:p"]);
    succeeded(&f, 0);
    assert!(alert_keys(&f).await.is_empty());

    // away for more than a week: reported once, as unreachable
    last_contact(&f, chrono::Duration::days(8));
    assert_eq!(alert_keys(&f).await, ["unreachable:n1"]);

    f.st.db.delete_node("n1").unwrap();
    assert!(f.st.db.absences("n1").unwrap().is_empty());
}

/// A plan's saved bandwidth rules.
fn rules(f: &Fixture, plan: &str) -> Value {
    json!(f.st.db.plans("n1").unwrap().into_iter().find(|p| p.name == plan).unwrap().bandwidth)
}

#[tokio::test]
async fn plan_form_keeps_bandwidth_settings_it_does_not_show() {
    let f = setup();
    let rule = |w: Option<&str>, up: Option<u32>, down: Option<u32>| json!({"window": w, "upload_kib": up, "download_kib": down});
    let day = rule(Some("08:00-22:00"), Some(1000), Some(5000));
    let night = rule(None, None, Some(9000));
    let set = |r: Value| {
        let mut p = plan("p", "a");
        p["bandwidth"] = r;
        f.put("plan", "p", p);
    };
    let save = async |bw: &str| {
        f.post("/nodes/n1/plans/p", &format!("name=p&target=a&enabled=on&{PLAN_FORM}&{bw}")).await;
        rules(&f, "p")
    };

    set(json!([day, night]));
    let html = f.get("/nodes/n1/plans/p").await;
    assert!(html.contains("<code>08:00-22:00: download limit 5000 KiB/s</code>"), "{html}");
    assert!(html.contains("<code>otherwise: download limit 9000 KiB/s</code>"), "{html}");
    let shown = "upload_kib=1000&bw_window=08:00-22:00";
    assert_eq!(save(shown).await, json!([day, night]), "nothing changed");
    let changed = rule(Some("09:00-17:00"), Some(500), Some(5000));
    assert_eq!(save("upload_kib=500&bw_window=09:00-17:00").await, json!([changed, night]));
    // also when the form comes back with an error, and when the plan is renamed
    let (_, _, html) =
        f.request("POST", "/nodes/n1/plans/p", &format!("name=p&target=a&{PLAN_FORM}&upload_kib=x")).await;
    assert!(html.contains("is not a number") && html.contains("download limit 5000 KiB/s"), "{html}");
    f.post("/nodes/n1/plans/p", &format!("name=q&target=a&{PLAN_FORM}&upload_kib=500&bw_window=09:00-17:00")).await;
    assert_eq!(rules(&f, "q"), json!([changed, night]));

    // removed on request only
    set(json!([day, night]));
    let only = rule(Some("08:00-22:00"), Some(1000), None);
    assert_eq!(save(&format!("{shown}&drop_more_bandwidth=on")).await, json!([only]));
    assert!(!f.get("/nodes/n1/plans/p").await.contains("drop_more_bandwidth"));
    assert_eq!(save("upload_kib=&bw_window=").await, json!([]));

    // a window without a limit, and "always unlimited" in front of other rules
    let free = rule(Some("22:00-06:00"), None, None);
    set(json!([free, day]));
    assert_eq!(save("upload_kib=&bw_window=22:00-06:00").await, json!([free, day]));
    assert!(
        f.get("/nodes/n1/plans/p").await.contains("08:00-22:00: upload limit 1000 KiB/s, download limit 5000 KiB/s")
    );
    set(json!([rule(None, None, None), day]));
    assert_eq!(save("upload_kib=&bw_window=").await, json!([rule(None, None, None), day]));
}

#[tokio::test]
async fn target_form_keeps_the_password_file() {
    let f = setup();
    let mut t = f.st.db.target("a").unwrap().unwrap();
    t.password_file = Some("/etc/skytender/a.pw".into());
    f.st.db.put_target(&t).unwrap();
    assert!(f.get("/targets/a").await.contains("<code>/etc/skytender/a.pw</code>"));
    assert!(!f.get("/targets/b").await.contains("read this target"));
    let form = "remote=:local&base_path=/srv/x&connections=8&pack_size_mib=16&verify_subset=5%25&prune=&check=&verify=";
    f.post("/targets/a", &format!("name=a&{form}")).await;
    let t = f.st.db.target("a").unwrap().unwrap();
    assert_eq!((t.connections, t.password_file), (8, Some("/etc/skytender/a.pw".into())));
    let (_, _, html) = f.request("POST", "/targets/a", &format!("name=a&{form}").replace("=8", "=0")).await;
    assert!(html.contains("1 to 64") && html.contains("/etc/skytender/a.pw"), "{html}");
}
