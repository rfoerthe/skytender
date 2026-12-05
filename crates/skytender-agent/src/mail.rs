//! Sending mail via SMTP (used by the server for alerts and by the agent as a fallback).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use skytender_proto::api::SmtpConfig;

pub async fn send(cfg: &SmtpConfig, subject: &str, body: &str) -> Result<()> {
    if !cfg.configured() {
        bail!("SMTP is not configured");
    }
    let b = match cfg.security.as_str() {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host)?,
        "none" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host)?,
    };
    let port = if cfg.port == 0 { 587 } else { cfg.port };
    let mut b = b.port(port).timeout(Some(Duration::from_secs(20)));
    if !cfg.user.is_empty() {
        b = b.credentials(Credentials::new(cfg.user.clone(), cfg.password.clone()));
    }
    let mut m = Message::builder().from(cfg.from.parse().context("invalid sender address")?).subject(subject);
    for to in cfg.to.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        m = m.to(to.parse().with_context(|| format!("invalid recipient '{to}'"))?);
    }
    let msg = m.header(ContentType::TEXT_PLAIN).body(body.to_string())?;
    b.build().send(msg).await.context("sending via SMTP")?;
    Ok(())
}
