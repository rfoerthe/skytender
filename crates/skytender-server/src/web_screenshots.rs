//! Renders the web UI's main pages with invented sample data, for the screenshots in the
//! README. Run `docs/screenshots/render.sh`; it calls this ignored test with `SHOT_OUT` set
//! and photographs the pages with headless Chrome. No real hostnames, addresses or IDs.

use super::*;
fn ago(s: i64) -> When {
    When::at(Some(Utc::now() - chrono::Duration::seconds(s)))
}
fn due(s: i64) -> When {
    When::next(Some(Utc::now() + chrono::Duration::seconds(s)))
}
fn hist(spec: &str) -> Vec<HistCell> {
    spec.chars()
        .map(|c| HistCell {
            class: match c {
                'o' => "ok",
                'e' => "err",
                'w' => "warn",
                'r' => "run",
                _ => "none",
            },
            title: String::new(),
        })
        .collect()
}
#[allow(clippy::too_many_arguments)]
fn nv(
    name: &str,
    os: &str,
    addr: &str,
    online: bool,
    contact: i64,
    ok: usize,
    bad: usize,
    total: usize,
    sync: (&str, &'static str),
    h: &str,
    running: Vec<RunView>,
) -> NodeView {
    NodeView {
        id: format!("{name}-id"),
        name: name.into(),
        os: os_label(os).into(),
        version: version().into(),
        icon: os_icon(os),
        addr: addr.into(),
        online,
        last_contact: ago(contact),
        error: String::new(),
        sync: sync.0.into(),
        sync_class: sync.1,
        plans_ok: ok,
        plans_bad: bad,
        plans_overdue: 0,
        plans: (0..total)
            .map(|i| {
                let failed = i < bad;
                PlanSummary {
                    name: ["documents", "home", "photos"][i].into(),
                    target: ["kdrive", "pcloud", "internxt"][i].into(),
                    last_success: ago(if failed { 27 * 3600 } else { (i as i64 + 1) * 3600 }),
                    status: if failed { "Failed" } else { "Healthy" },
                    class: if failed { "err" } else { "ok" },
                }
            })
            .collect(),
        running,
        history: hist(h),
    }
}
fn run(plan: &str, target: &str, pct: &str, detail: &str) -> RunView {
    RunView {
        job_id: 1,
        plan: plan.into(),
        target: target.into(),
        percent: Some(pct.into()),
        percent_of: " read",
        detail: detail.into(),
        speed: Some("92 Mbit/s (avg 85 Mbit/s)".into()),
        chart: None,
        initial: false,
        cancelling: false,
        stop_note: stop_note(JobKind::Backup),
    }
}
#[allow(clippy::too_many_arguments)]
fn job(
    id: i64,
    plan: &str,
    trig: &str,
    start: i64,
    dur: &str,
    st: (&'static str, &'static str),
    new: &str,
    up: &str,
    mbit: &str,
    retries: u32,
    snap: &str,
    err: &str,
    detail: &str,
) -> JobView {
    JobView {
        id,
        plan: plan.into(),
        trigger: trig.into(),
        start: ago(start),
        duration: dur.into(),
        status: st.0,
        status_class: st.1,
        new_files: new.into(),
        uploaded: up.into(),
        mbit: mbit.into(),
        retries,
        snapshot: snap.into(),
        snapshot_href: if snap == "–" {
            String::new()
        } else {
            format!("/nodes/n1/targets/pcloud/snapshots/{snap}?path=/")
        },
        snapshot_deleted: false,
        plan_key: plan.into(),
        error: err.into(),
        detail: detail.into(),
    }
}

#[test]
#[ignore]
fn render_screenshot_pages() {
    let out = std::env::var("SHOT_OUT").unwrap();
    let dir = env!("CARGO_MANIFEST_DIR");
    let css = std::fs::read_to_string(format!("{dir}/static/app.css")).unwrap();
    let js = std::fs::read_to_string(format!("{dir}/static/app.js")).unwrap();
    // Pin the theme independently of the OS used to render the screenshots.
    let write = |name: &str, html: String| {
        let html = html
            .replacen(r#"<html lang="en">"#, r#"<html lang="en" data-theme="light">"#, 1)
            .replace(r#"src="/static/art/"#, &format!(r#"src="file://{dir}/static/art/"#))
            .replace(
                &format!(r#"<link rel="stylesheet" href="{}">"#, asset_url("app.css")),
                &format!("<style>{css}</style>"),
            )
            .replace(
                &format!(r#"<script src="{}" defer></script>"#, asset_url("app.js")),
                &format!("<script>{js}</script>"),
            );
        if name == "dashboard" {
            let dark = html.replacen(r#"data-theme="light""#, r#"data-theme="dark""#, 1);
            std::fs::write(format!("{out}/dashboard-dark.html"), dark).unwrap();
        }
        std::fs::write(format!("{out}/{name}.html"), html).unwrap();
    };

    write("login", LoginTpl { nav: "", err: String::new() }.render().unwrap());

    // ---- Dashboard
    let mut paired = vec![
        nv("nas", "linux", "192.168.1.10", true, 4, 3, 0, 3, ("up to date (rev 14)", "ok"), "oooooooooooooo", vec![]),
        nv(
            "studio-mac",
            "macos",
            "192.168.1.31",
            true,
            2,
            2,
            1,
            3,
            ("up to date (rev 9)", "ok"),
            "ooooooooooooee",
            vec![],
        ),
        nv(
            "workstation",
            "linux",
            "192.168.1.20",
            true,
            1,
            2,
            0,
            2,
            ("up to date (rev 6)", "ok"),
            "ooooowooooooor",
            vec![run("home", "pcloud", "64", "12.1 GiB / 18.9 GiB · running for 16 min")],
        ),
        nv(
            "homelab-vm",
            "linux",
            "192.168.1.44",
            false,
            14_400,
            1,
            0,
            1,
            ("pending (rev 3 → 4)", "warn"),
            "......oooooooo",
            vec![],
        ),
    ];
    let rates = [
        8., 12., 11., 18., 45., 33., 29., 48., 106., 78., 62., 82., 69., 41., 50., 52., 86., 115., 91., 90., 63., 79.,
        110., 92., 56., 55., 71., 68., 96., 119., 98., 101., 92.,
    ];
    let samples: Vec<_> = rates.iter().enumerate().map(|(i, v)| (i as i64 * 30, *v)).collect();
    paired[2].running[0].chart = rate_chart(&samples);
    paired[3].version = "1.6.0".into(); // offline during the last update
    let kpis = Kpis {
        online: 3,
        paired: 4,
        offline_note: "homelab-vm offline".into(),
        plans_ok: 8,
        plans_total: 9,
        plans_bad: 1,
        plans_overdue: 0,
        uploaded_value: "18.4".into(),
        uploaded_unit: "GiB".into(),
        uploaded_note: "46 runs · 2 failed".into(),
        oldest_value: "27".into(),
        oldest_unit: "h",
        oldest_note: "studio-mac / documents".into(),
    };
    let alerts = vec![AlertView {
        kind: "failed".into(),
        node_id: "studio-mac-id".into(),
        node: "studio-mac".into(),
        message: "documents → kdrive: rclone: invalid_grant (token expired)".into(),
        since: ago(3 * 3600),
    }];
    let pending = vec![SimpleNode {
        id: "f3a9c2d1-7b4e-4f0a-9c1d-2e8b6a5f4c3d".into(),
        name: "travel-laptop".into(),
        os: "macOS".into(),
        icon: "laptop",
        addr: "192.168.1.52".into(),
        seen: ago(95),
        fleet: String::new(),
    }];
    let body = DashboardBody { kpis, alerts, paired, pending, foreign: vec![] }.render().unwrap();
    write("dashboard", DashboardTpl { nav: "dashboard", flash: Flash::default(), body }.render().unwrap());

    // ---- Node page
    let node = || {
        nv(
            "workstation",
            "linux",
            "192.168.1.20",
            true,
            1,
            2,
            0,
            2,
            ("up to date (rev 6)", "ok"),
            "",
            vec![run("home", "pcloud", "64", "12.1 GiB / 18.9 GiB · running for 16 min")],
        )
    };
    let plan = |name: &str,
                src: &str,
                tgt: &str,
                sched: &str,
                cond: &str,
                last: i64,
                st: (&'static str, &'static str),
                next: i64,
                note: &str| {
        let (schedule, schedule_tip) = schedule_text(sched);
        PlanView {
            name: name.into(),
            source: src.into(),
            target: tgt.into(),
            schedule,
            schedule_tip,
            conditions: cond.into(),
            last_success: ago(last),
            status: st.0,
            status_class: st.1,
            next_due: due(next),
            note: note.into(),
            enabled: true,
        }
    };
    let plans = vec![
        plan("home", "home", "pcloud", "cron \"0 1 * * *\"", "", 13 * 3600, ("running", "run"), 11 * 3600, ""),
        plan(
            "projects",
            "projects",
            "kdrive",
            "at least every 6 h",
            "08:00–23:00",
            2 * 3600,
            ("ok", "ok"),
            4 * 3600,
            "",
        ),
    ];
    let maint = |label: &'static str, kind: &'static str, sched: &str, last: Option<i64>, next: i64| {
        let (schedule, schedule_tip) = schedule_text(sched);
        MaintView {
            kind,
            label,
            target: "pcloud".into(),
            schedule,
            schedule_tip,
            last_success: last.map(ago).unwrap_or_default(),
            status: if last.is_some() { "ok" } else { "–" },
            status_class: if last.is_some() { "ok" } else { "muted" },
            next_due: due(next),
            note: String::new(),
        }
    };
    let maint = vec![
        maint("Prune", "prune", "cron \"0 5 * * 0\"", Some(2 * 86_400), 5 * 86_400),
        maint("Check", "check", "cron \"0 6 * * 3\"", Some(6 * 86_400), 86_400),
        maint("Data check", "verify", "cron \"0 7 1 * *\"", Some(1_000), 30 * 86_400),
    ];
    let jobs = vec![
        job(128, "projects", "schedule", 2 * 3600, "41 s", ("ok", "ok"), "37", "214 MiB", "88", 0, "9f3c2a71", "", ""),
        job(127, "home", "schedule", 13 * 3600, "6 min", ("ok", "ok"), "1204", "1.4 GiB", "92", 0, "4be81d0c", "", ""),
        job(
            126,
            "projects",
            "catch-up",
            20 * 3600,
            "38 s",
            ("warning", "warn"),
            "12",
            "18 MiB",
            "61",
            2,
            "c07a5e93",
            "",
            "2 files could not be read",
        ),
        job(
            125,
            "Prune · pcloud",
            "schedule",
            2 * 86_400,
            "52 s",
            ("ok", "ok"),
            "–",
            "–",
            "–",
            0,
            "–",
            "",
            "14 snapshots removed, 1.2 GiB freed",
        ),
        job(
            124,
            "home",
            "retry",
            2 * 86_400 + 600,
            "12 s",
            ("failed", "err"),
            "–",
            "–",
            "–",
            3,
            "–",
            "rclone: 503 Service Unavailable",
            "",
        ),
    ];
    let ev = |seq: i64, secs: i64, text: &str| EventView { seq, time: ago(secs), text: text.into() };
    let events = NodeEvents {
        events: vec![
            ev(212, 3_600, "Woke from sleep (7 h 12 min)"),
            ev(198, 90_000, "Configuration loaded (rev 6, epoch 2, 2 plans)"),
            ev(197, 90_100, &format!("Agent {} started", version())),
            ev(196, 90_200, "Agent stopped"),
            ev(171, 4 * 86_400, "Woke from sleep (9 h 40 min)"),
            ev(150, 9 * 86_400, "Configuration loaded (rev 5, epoch 2, 2 plans)"),
            ev(149, 9 * 86_400 + 60, "Repo created on kdrive"),
            ev(
                148,
                9 * 86_400 + 90,
                "Repo password for kdrive generated (/etc/skytender/secrets/kdrive.password) – back it up!",
            ),
        ],
        older: Some(148),
        placeholder: true,
        runs: false,
    }
    .render()
    .unwrap();
    let body = NodeBody {
        kept_targets: vec![],
        waiting: vec![],
        node: node(),
        plans,
        maint_badge: maint_badge(&maint),
        maint,
        targets: vec!["kdrive".into(), "pcloud".into()],
        jobs,
        runs_page: 1,
        runs_pages: 13,
        runs_total: 128,
        runs_summary: runs_summary(1, 13, 128, 128, 0),
        runs_problems: 2,
        filter: RunsQuery::default(),
        filter_plans: vec![("home".into(), "home".into()), ("projects".into(), "projects".into())],
    }
    .render()
    .unwrap();
    let sources = vec![
        Source {
            name: "home".into(),
            paths: vec!["/home/alex".into()],
            excludes: vec!["**/node_modules".into(), "**/.cache".into()],
            default_excludes: true,
            exclude_caches: true,
            one_file_system: false,
        },
        Source {
            name: "projects".into(),
            paths: vec!["/srv/projects".into()],
            excludes: vec![],
            default_excludes: true,
            exclude_caches: true,
            one_file_system: true,
        },
    ];
    write(
        "node",
        NodeTpl {
            nav: "dashboard",
            flash: Flash::default(),
            node: node(),
            paired: true,
            state: "paired",
            managed: true,
            sources,
            max_parallel: 2,
            static_addr: String::new(),
            remotes: "pcloud, kdrive".into(),
            body,
            events,
        }
        .render()
        .unwrap(),
    );

    // ---- Restore browser
    let e = |name: &str, dir: bool, size: &str, m: &str| EntryView {
        name: name.into(),
        path: format!("/home/alex/{name}"),
        is_dir: dir,
        size: size.into(),
        mtime: m.into(),
    };
    write(
        "restore",
        BrowseTpl {
            nav: "dashboard",
            node_id: "workstation-id".into(),
            node_name: "workstation".into(),
            target: "pcloud".into(),
            snap: "4be81d0c5a2f".into(),
            path: "/home/alex".into(),
            parent: "/home".into(),
            crumbs: vec![
                ("/".into(), "/".into()),
                ("/home".into(), "home".into()),
                ("/home/alex".into(), "alex".into()),
            ],
            entries: vec![
                e("Documents", true, "", "2026-11-30 18:22"),
                e("Pictures", true, "", "2026-11-28 09:10"),
                e("projects", true, "", "2026-12-01 00:41"),
                e(".bashrc", false, "3.7 KiB", "2026-10-02 14:05"),
                e("notes.md", false, "12.4 KiB", "2026-11-30 22:17"),
            ],
            err: String::new(),
            gone: false,
            restore_dir: "/var/tmp/skytender-restore".into(),
            modes: vec![
                ("never", "never overwrite (recommended)"),
                ("if-newer", "overwrite if the snapshot is newer"),
                ("if-changed", "overwrite if changed"),
                ("always", "always overwrite"),
            ],
            flash: Flash::default(),
        }
        .render()
        .unwrap(),
    );

    // ---- Settings
    let smtp = Smtp {
        host: "smtp.example.org".into(),
        port: 587,
        security: "starttls".into(),
        user: "backup@example.org".into(),
        password: "x".into(),
        from: "skytender@example.org".into(),
        to: "admin@example.org".into(),
    };
    let t = |s: i64| fmt_time(Some(Utc::now() - chrono::Duration::seconds(s)));
    write(
        "settings",
        SettingsTpl {
            nav: "settings",
            flash: Flash::default(),
            mode: "active",
            passive: false,
            replica_source: String::new(),
            last_replica: String::new(),
            active_seen: String::new(),
            fenced_by: String::new(),
            secrets: vec![
                ("nas".into(), t(3 * 86_400), 3),
                ("studio-mac".into(), t(86_400), 3),
                ("workstation".into(), t(4 * 3600), 2),
                ("homelab-vm".into(), t(9 * 86_400), 1),
            ],
            secrets_missing: vec![],
            smtp,
            unreachable_hours: "168".into(),
            fallback_minutes: "60".into(),
            history_days: "180".into(),
            server_id: "server-3f2a9c81d4e7".into(),
            fleet: "a71c4e09b35d2f68".into(),
            epoch: 2,
            data: "/var/lib/skytender-server".into(),
            host: "skytender.local".into(),
            recent_alerts: vec![
                (
                    t(3 * 3600),
                    "open".into(),
                    "studio-mac".into(),
                    "Plan documents failed twice in a row: rclone: invalid_grant".into(),
                ),
                (
                    t(2 * 86_400),
                    format!("resolved {}", t(2 * 86_400 - 1800)),
                    "workstation".into(),
                    "Plan home failed twice in a row: rclone: 503 Service Unavailable".into(),
                ),
                (
                    t(6 * 86_400),
                    format!("resolved {}", t(5 * 86_400)),
                    "homelab-vm".into(),
                    "Node unreachable for more than 168 h".into(),
                ),
            ],
        }
        .render()
        .unwrap(),
    );

    // ---- Target form
    let f = TargetForm {
        name: "pcloud".into(),
        remote: "pcloud".into(),
        base_path: "restic".into(),
        connections: 16,
        pack_size_mib: 16,
        prune: "0 5 * * 0".into(),
        check: "0 6 * * 3".into(),
        verify: "0 7 1 * *".into(),
        verify_subset: "5%".into(),
        confirmed: None,
    };
    write(
        "target",
        TargetFormTpl {
            nav: "targets",
            original: "pcloud".into(),
            err: String::new(),
            password_file: String::new(),
            confirm: String::new(),
            f,
            remotes: remote_options(
                &crate::rclone::remotes("[pcloud]\ntype = pcloud\n[kdrive]\ntype = kdrive\n"),
                "pcloud",
            ),
        }
        .render()
        .unwrap(),
    );
}
