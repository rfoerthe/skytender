//! Email (SMTP) for alerts. Sent via `skytender_agent::mail` (the same code as the agents'
//! mail fallback; the agents receive the same settings through their config).

use anyhow::Result;
pub use skytender_proto::api::SmtpConfig as Smtp;

use crate::State;
use crate::db::Db;

pub fn load(db: &Db) -> Result<Smtp> {
    let g = |k: &str| db.setting(k).map(|v| v.unwrap_or_default());
    Ok(Smtp {
        host: g("smtp_host")?,
        port: g("smtp_port")?.parse().unwrap_or(587),
        security: Some(g("smtp_security")?).filter(|s| !s.is_empty()).unwrap_or_else(|| "starttls".into()),
        user: g("smtp_user")?,
        password: g("smtp_password")?,
        from: g("smtp_from")?,
        to: g("smtp_to")?,
    })
}

pub fn save(db: &Db, s: &Smtp) -> Result<()> {
    db.set_setting("smtp_host", &s.host)?;
    db.set_setting("smtp_port", &s.port.to_string())?;
    db.set_setting("smtp_security", &s.security)?;
    db.set_setting("smtp_user", &s.user)?;
    db.set_setting("smtp_password", &s.password)?;
    db.set_setting("smtp_from", &s.from)?;
    db.set_setting("smtp_to", &s.to)?;
    Ok(())
}

pub async fn send(s: &Smtp, subject: &str, body: &str) -> Result<()> {
    skytender_agent::mail::send(s, subject, body).await
}

/// Send a notification if SMTP is configured (errors are only logged).
pub async fn notify(st: &State, subject: &str, body: &str) {
    let smtp = match load(&st.db) {
        Ok(s) if s.configured() => s,
        _ => return,
    };
    let text = format!("{body}\n\n-- \nSkytender server {} ({})", st.fleet().server_id, st.mode().label());
    if let Err(e) = send(&smtp, subject, &text).await {
        tracing::warn!("alert mail not sent: {e:#}");
    }
}
