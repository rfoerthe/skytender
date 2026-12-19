//! Central rclone config: uploaded in the web UI, stored encrypted in the vault and
//! distributed to all agents along with the managed config
//! (`ManagedConfig::rclone_config`).
//!
//! The agent stores it as `<state_dir>/rclone.conf` and only overwrites it when the
//! server's version changes.
//!
//! **OAuth tokens with a refresh token** (e.g. kDrive) are managed by the server alone:
//! such providers issue a new refresh token on every refresh and invalidate the old one,
//! so several Nodes sharing a token would lock each other out. The server keeps the token
//! in the vault, refreshes it in time using rclone itself ([`refresh_due`]) and distributes
//! the rclone.conf without those `token` lines. The agents only get the current access
//! token, without the refresh token (`PUT /v1/rclone/tokens`), and write it into their
//! copy; rclone re-reads it there as soon as its own one expires.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::State;

const KEY: &str = "rclone_conf";
const KEY_AT: &str = "rclone_conf_updated";
const KEY_TOKENS: &str = "rclone_tokens";
/// How long before expiry the server refreshes an access token (kDrive: valid for 2 h).
const REFRESH_BEFORE: TimeDelta = TimeDelta::minutes(45);
/// After a failed refresh, wait this long before trying again.
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(10);
const RCLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Serializes changes to the tokens (refresh, upload, paste).
static TOKENS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Size limit for the file (real configs are a few KiB).
pub const MAX_LEN: usize = 256 * 1024;

/// Stored config (decrypted) and upload time.
pub fn load(st: &State) -> Result<Option<(String, Option<DateTime<Utc>>)>> {
    let Some(hex_body) = st.db.setting(KEY)? else { return Ok(None) };
    let enc = hex::decode(hex_body.trim()).context("rclone.conf in the vault is not hex")?;
    let plain = st.fleet().vault.decrypt(&enc).context("decrypting rclone.conf")?;
    let text = String::from_utf8(plain).context("rclone.conf is not UTF-8")?;
    let at = st.db.setting(KEY_AT)?.and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|d| d.with_timezone(&Utc));
    Ok(Some((text, at)))
}

/// The version sent to the agents (for the config push): without the `token` lines
/// of the remotes whose tokens the server manages.
pub fn content(st: &State) -> Result<Option<String>> {
    let Some((text, _)) = load(st)? else { return Ok(None) };
    let managed: Vec<String> = tokens(st)?.into_keys().collect();
    Ok(Some(distributed(&text, &managed)))
}

/// Stores an uploaded file and adopts its OAuth tokens (see [`adopt_tokens`]).
pub async fn save(st: &State, text: &str) -> Result<()> {
    let _g = TOKENS_LOCK.lock().await;
    let enc = st.fleet().vault.encrypt(text.as_bytes());
    st.db.set_setting(KEY, &hex::encode(enc))?;
    st.db.set_setting(KEY_AT, &Utc::now().to_rfc3339())?;
    let mut map = tokens(st)?;
    adopt_tokens(&mut map, text);
    save_tokens(st, &map)
}

pub async fn delete(st: &State) -> Result<()> {
    let _g = TOKENS_LOCK.lock().await;
    st.db.delete_setting(KEY)?;
    st.db.delete_setting(KEY_AT)?;
    st.db.delete_setting(KEY_TOKENS)?;
    Ok(())
}

/// Existing installation (before 0.3.0): adopt the refreshable tokens of the already
/// uploaded file. `true` if the server now manages tokens.
pub async fn migrate(st: &State) -> Result<bool> {
    if st.mode() != crate::role::Mode::Active {
        return Ok(false);
    }
    let _g = TOKENS_LOCK.lock().await;
    if st.db.setting(KEY_TOKENS)?.is_some() {
        return Ok(false);
    }
    let Some((text, _)) = load(st)? else { return Ok(false) };
    let mut map = BTreeMap::new();
    adopt_tokens(&mut map, &text);
    if map.is_empty() {
        return Ok(false);
    }
    save_tokens(st, &map)?;
    tracing::info!(remotes = ?map.keys().collect::<Vec<_>>(), "adopted OAuth tokens from rclone.conf; the server refreshes them from now on");
    Ok(true)
}

/// State of an OAuth token managed by the server.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenState {
    /// Full token JSON (with refresh token), as rclone writes it.
    pub token: String,
    /// Last successful refresh by the server.
    #[serde(default)]
    pub refreshed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_at: Option<DateTime<Utc>>,
}

/// Tokens managed by the server (remote → state), encrypted in the vault.
pub fn tokens(st: &State) -> Result<BTreeMap<String, TokenState>> {
    let Some(hex_body) = st.db.setting(KEY_TOKENS)? else { return Ok(BTreeMap::new()) };
    let enc = hex::decode(hex_body.trim()).context("rclone tokens in the vault are not hex")?;
    let plain = st.fleet().vault.decrypt(&enc).context("decrypting rclone tokens")?;
    serde_json::from_slice(&plain).context("rclone tokens unreadable")
}

fn save_tokens(st: &State, map: &BTreeMap<String, TokenState>) -> Result<()> {
    if map.is_empty() {
        return st.db.delete_setting(KEY_TOKENS);
    }
    let enc = st.fleet().vault.encrypt(&serde_json::to_vec(map)?);
    st.db.set_setting(KEY_TOKENS, &hex::encode(enc))
}

/// Adopts the refreshable tokens of an uploaded file. A token the server is already
/// refreshing without errors is kept unless the uploaded one is newer; otherwise
/// re-uploading the same file would bring back a token that was invalidated long ago.
/// Remotes no longer in the file are dropped.
pub fn adopt_tokens(map: &mut BTreeMap<String, TokenState>, text: &str) {
    let found = oauth_remotes(text);
    let all = remotes(text);
    map.retain(|k, _| all.iter().any(|r| &r.name == k));
    for (name, tok) in found {
        let keep = match map.get(&name) {
            Some(cur) if cur.token == tok => true,
            Some(cur) => cur.error.is_none() && expiry(&cur.token) >= expiry(&tok),
            None => false,
        };
        if !keep {
            map.insert(name, TokenState { token: tok, ..Default::default() });
        }
    }
}

/// Sets a new token for a remote (output of `rclone authorize`).
/// `true` if this makes the server manage the remote for the first time.
pub async fn set_token(st: &State, remote: &str, pasted: &str) -> Result<bool> {
    let token = extract_token(pasted)?;
    let _g = TOKENS_LOCK.lock().await;
    let Some((text, _)) = load(st)? else { bail!("no central rclone.conf") };
    if !remotes(&text).iter().any(|r| r.name == remote) {
        bail!("remote [{remote}] is not in the rclone.conf");
    }
    let mut map = tokens(st)?;
    let new = map.insert(remote.to_string(), TokenState { token, ..Default::default() }).is_none();
    save_tokens(st, &map)?;
    crate::alerts::clear(st, &alert_key(remote)).await;
    Ok(new)
}

/// Extracts the token JSON from pasted text, including the full output of
/// `rclone authorize` (between "Paste the following" and "<---End paste").
pub fn extract_token(pasted: &str) -> Result<String> {
    let (Some(a), Some(b)) = (pasted.find('{'), pasted.rfind('}')) else {
        bail!("no token found; expected JSON like {{\"access_token\":…,\"refresh_token\":…}}")
    };
    let json = pasted[a..=b].trim();
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| anyhow::anyhow!("token is not valid JSON: {e}"))?;
    if v.get("access_token").and_then(|x| x.as_str()).is_none_or(str::is_empty) {
        bail!("token has no access_token");
    }
    if !refreshable(json) {
        bail!("token has no refresh_token or expiry, so the server doesn't need to refresh it");
    }
    Ok(serde_json::to_string(&v)?)
}

/// Token JSON → expiry (`None`: none or "never", as with pCloud).
pub fn expiry(token: &str) -> Option<DateTime<Utc>> {
    let v: serde_json::Value = serde_json::from_str(token).ok()?;
    let e = DateTime::parse_from_rfc3339(v.get("expiry")?.as_str()?).ok()?.with_timezone(&Utc);
    (e.timestamp() > 0).then_some(e)
}

/// Does the server refresh this token? Only with a refresh token and a real expiry.
pub fn refreshable(token: &str) -> bool {
    let v: Option<serde_json::Value> = serde_json::from_str(token).ok();
    let refresh =
        v.as_ref().and_then(|v| v.get("refresh_token")).and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty());
    refresh && expiry(token).is_some()
}

/// Token JSON for the agents: without the refresh token.
pub fn agent_token(token: &str) -> String {
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(token) {
        Ok(mut m) => {
            m.remove("refresh_token");
            serde_json::to_string(&m).unwrap_or_default()
        }
        Err(_) => String::new(),
    }
}

/// Tokens for an agent (remote → token without refresh token).
pub fn agent_tokens(st: &State) -> Result<BTreeMap<String, String>> {
    Ok(tokens(st)?.into_iter().map(|(k, v)| (k, agent_token(&v.token))).collect())
}

/// Checksums of [`agent_tokens`], the same values the agent reports in `NodeStatus::rclone_tokens`.
pub fn tokens_digest(t: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    t.iter().map(|(k, v)| (k.clone(), sha256(v))).collect()
}

/// Value of a key in a section.
pub fn section_value(text: &str, remote: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim() == remote;
        } else if inside
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// Remotes with a refreshable token (name, token JSON).
pub fn oauth_remotes(text: &str) -> Vec<(String, String)> {
    remotes(text)
        .into_iter()
        .filter_map(|r| section_value(text, &r.name, "token").filter(|t| refreshable(t)).map(|t| (r.name, t)))
        .collect()
}

/// Sets or removes (`None`) the `token` line of the given sections.
fn with_tokens(text: &str, tokens: &BTreeMap<&str, Option<&str>>) -> String {
    let mut out = String::with_capacity(text.len() + 256);
    let mut current: Option<String> = None;
    let mut pending: Option<String> = None;
    let mut blank = 0usize;
    let flush = |out: &mut String, pending: &mut Option<String>, blank: &mut usize| {
        if let Some(t) = pending.take() {
            out.push_str(&format!("token = {t}\n"));
        }
        for _ in 0..std::mem::take(blank) {
            out.push('\n');
        }
    };
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            blank += 1;
            continue;
        }
        if let Some(name) = t.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            flush(&mut out, &mut pending, &mut blank);
            current = Some(name.trim().to_string());
            pending = current.as_deref().and_then(|c| tokens.get(c)).and_then(|t| t.map(str::to_string));
        } else {
            for _ in 0..std::mem::take(&mut blank) {
                out.push('\n');
            }
            let is_token = line.split_once('=').is_some_and(|(k, _)| k.trim() == "token");
            if is_token && current.as_deref().is_some_and(|c| tokens.contains_key(c)) {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    flush(&mut out, &mut pending, &mut blank);
    out
}

/// Version for the agents: `token` lines of the managed remotes removed.
pub fn distributed(text: &str, managed: &[String]) -> String {
    with_tokens(text, &managed.iter().map(|m| (m.as_str(), None)).collect())
}

/// Full version with the current tokens (plain-text view, emergency kit).
pub fn merged(text: &str, tokens: &BTreeMap<String, TokenState>) -> String {
    with_tokens(text, &tokens.iter().map(|(k, v)| (k.as_str(), Some(v.token.as_str()))).collect())
}

/// Full central rclone.conf with current tokens (`None`: no central config).
pub fn full(st: &State) -> Result<Option<String>> {
    let Some((text, _)) = load(st)? else { return Ok(None) };
    Ok(Some(merged(&text, &tokens(st)?)))
}

pub fn alert_key(remote: &str) -> String {
    format!("rclone-token:{remote}")
}

/// Refreshes all managed tokens that expire soon (active server only).
/// `true` if a token is new (the agents should then get it soon).
pub async fn refresh_due(st: &State) -> bool {
    if st.mode() != crate::role::Mode::Active {
        return false;
    }
    let _g = TOKENS_LOCK.lock().await;
    let (text, mut map) = match (load(st), tokens(st)) {
        (Ok(Some((text, _))), Ok(map)) if !map.is_empty() => (text, map),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!("reading rclone tokens: {e:#}");
            return false;
        }
        _ => return false,
    };
    let now = Utc::now();
    let mut refreshed = false;
    let mut dirty = false;
    for (name, state) in map.iter_mut() {
        let due = expiry(&state.token).is_none_or(|e| e - now < REFRESH_BEFORE);
        if !due || state.error_at.is_some_and(|t| now - t < RETRY_AFTER) {
            continue;
        }
        dirty = true;
        match refresh_one(st, &text, name, &state.token).await {
            Ok(token) => {
                tracing::info!(remote = %name, until = ?expiry(&token), "OAuth token refreshed centrally");
                *state = TokenState { token, refreshed_at: Some(now), error: None, error_at: None };
                refreshed = true;
                crate::alerts::clear(st, &alert_key(name)).await;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!(remote = %name, "OAuth token not refreshed: {msg}");
                let first = state.error.is_none();
                state.error = Some(msg.clone());
                state.error_at = Some(now);
                if first || expiry(&state.token).is_none_or(|e| e < now) {
                    crate::alerts::raise(
                        st,
                        &alert_key(name),
                        "rclone",
                        None,
                        None,
                        &format!(
                            "Token for rclone remote {name} could not be refreshed ({msg}). Get a new token with \
                             `rclone authorize \"{}\"` and paste it under Targets → rclone configuration.",
                            section_value(&text, name, "type").unwrap_or_default()
                        ),
                    )
                    .await;
                }
            }
        }
    }
    if dirty && let Err(e) = save_tokens(st, &map) {
        tracing::error!("saving rclone tokens: {e:#}");
    }
    refreshed
}

/// rclone on the server (`SKYTENDER_RCLONE` environment variable or PATH).
fn rclone_binary() -> Result<PathBuf> {
    skytender_agent::config::find_binary("rclone", std::env::var_os("SKYTENDER_RCLONE").map(PathBuf::from))
        .context("rclone not found on the server (install it or set SKYTENDER_RCLONE)")
}

/// Refreshes a token using rclone itself: the section goes into a separate config with
/// the token marked as expired, a short `rclone lsf` forces the refresh, and rclone
/// writes the new token back. rclone knows the provider's client ID/secret and token
/// URL on its own.
async fn refresh_one(st: &State, text: &str, remote: &str, token: &str) -> Result<String> {
    let rclone = rclone_binary()?;
    let dir = st.data.join("rclone-refresh");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let conf = dir.join("rclone.conf");
    let mut v: serde_json::Map<String, serde_json::Value> = serde_json::from_str(token).context("token unreadable")?;
    v.insert("expiry".into(), "2000-01-01T00:00:00Z".into());
    let expired = serde_json::to_string(&v)?;
    let section =
        section_text(text, remote).with_context(|| format!("remote [{remote}] is missing from the rclone.conf"))?;
    let section = with_tokens(&section, &BTreeMap::from([(remote, Some(expired.as_str()))]));
    write_private(&conf, &section)?;
    let result = run_refresh(&rclone, &conf, &dir, remote).await;
    let after = std::fs::read_to_string(&conf).unwrap_or_default();
    let _ = std::fs::remove_file(&conf);
    let access = |t: &str| {
        serde_json::from_str::<serde_json::Value>(t)
            .ok()
            .and_then(|x| x.get("access_token")?.as_str().map(str::to_string))
    };
    // A new token counts even if the subsequent listing failed; the old refresh token
    // may already be invalidated by then.
    match section_value(&after, remote, "token").filter(|t| refreshable(t) && access(t) != access(token)) {
        Some(t) => Ok(t),
        None => {
            result?;
            bail!("rclone did not write a new token")
        }
    }
}

async fn run_refresh(rclone: &Path, conf: &Path, dir: &Path, remote: &str) -> Result<()> {
    let mut c = tokio::process::Command::new(rclone);
    c.arg("--config")
        .arg(conf)
        .arg("--cache-dir")
        .arg(dir.join("cache"))
        .args(["--low-level-retries", "2", "--retries", "1", "lsf", "--max-depth", "1", "--dirs-only"])
        .arg(format!("{remote}:"))
        .env_remove("RCLONE_CONFIG")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(RCLONE_TIMEOUT, c.output())
        .await
        .context("rclone not responding")?
        .context("starting rclone")?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    bail!("{}", short_rclone_error(line))
}

/// rclone error line without timestamp/prefix; for token errors only the core (without
/// rclone's advice to run `rclone config reconnect`, which doesn't apply to the server).
fn short_rclone_error(line: &str) -> String {
    let mut l = line;
    for lvl in [" CRITICAL: ", " ERROR : ", " NOTICE: ", " ERROR: "] {
        if let Some((_, rest)) = l.split_once(lvl) {
            l = rest;
            break;
        }
    }
    if let Some(i) = l.find("couldn't fetch token: ") {
        l = &l[i..];
    }
    let l = l.split(" - try refreshing").next().unwrap_or(l).trim();
    if l.is_empty() { "rclone failed without a message".into() } else { l.chars().take(400).collect() }
}

/// Section `[remote]` including its header line.
fn section_text(text: &str, remote: &str) -> Option<String> {
    let mut out = String::new();
    let mut inside = false;
    for line in text.lines() {
        if let Some(name) = line.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim() == remote;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    (!out.is_empty()).then_some(out)
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// SHA-256 (hex), the same value the agent reports as `rclone_config_sha256`.
pub fn sha256(text: &str) -> String {
    hex::encode(skytender_pki::fingerprint(text.as_bytes()))
}

/// First agent version that adopts the central rclone.conf and reports its checksum.
const AGENT_SINCE: (u64, u64, u64) = (0, 2, 0);

/// Can an agent of this version adopt the central rclone.conf? Older agents silently
/// drop the field and report no checksum.
pub fn agent_supports(version: &str) -> bool {
    let mut parts =
        version.trim().trim_start_matches('v').split(['.', '-', '+']).map(|p| p.parse::<u64>().unwrap_or(0));
    let v = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    v >= AGENT_SINCE
}

/// Normalizes line endings and adds a trailing newline.
pub fn normalize(text: &str) -> String {
    let mut s = text.replace("\r\n", "\n").replace('\r', "\n").trim().to_string();
    s.push('\n');
    s
}

/// A remote (section `[name]`) with its `type`.
#[derive(Clone, Debug, PartialEq)]
pub struct Remote {
    pub name: String,
    pub kind: String,
}

/// Sections of the file, in order.
pub fn remotes(text: &str) -> Vec<Remote> {
    let mut out: Vec<Remote> = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push(Remote { name: name.trim().to_string(), kind: String::new() });
        } else if let Some((k, v)) = line.split_once('=')
            && k.trim() == "type"
            && let Some(r) = out.last_mut()
        {
            r.kind = v.trim().to_string();
        }
    }
    out
}

/// Validates an uploaded file; `Err` with a human-readable message.
pub fn validate(text: &str) -> std::result::Result<(), String> {
    if text.trim().is_empty() {
        return Err("The file is empty".into());
    }
    if text.len() > MAX_LEN {
        return Err(format!("The file is too large (at most {} KiB)", MAX_LEN / 1024));
    }
    if text.contains("RCLONE_ENCRYPT_V0:") {
        return Err("The rclone.conf is password-encrypted, which the agent can't open unattended. \
                    Export it unencrypted (`rclone config encryption remove`) and upload it again."
            .into());
    }
    let mut section = false;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let name = name.trim();
            if name.is_empty() || name.contains(':') {
                return Err(format!("Line {}: invalid remote name \"{name}\"", i + 1));
            }
            section = true;
        } else if let Some((k, v)) = line.split_once('=') {
            if !section {
                return Err(format!("Line {}: entry before the first remote section [name]", i + 1));
            }
            if v.trim() == MASK {
                return Err(format!(
                    "Line {}: \"{}\" still has the hidden placeholder {MASK} instead of its real value",
                    i + 1,
                    k.trim()
                ));
            }
        } else {
            return Err(format!("Line {}: neither [remote] nor key = value: \"{line}\"", i + 1));
        }
    }
    let rs = remotes(text);
    if rs.is_empty() {
        return Err("No remotes found; expected an rclone.conf with sections like [pcloud]".into());
    }
    if let Some(r) = rs.iter().find(|r| r.kind.is_empty()) {
        return Err(format!("Remote [{}] has no type", r.name));
    }
    let mut names: Vec<&str> = rs.iter().map(|r| r.name.as_str()).collect();
    names.sort_unstable();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        return Err(format!("Remote [{}] is duplicated", w[0]));
    }
    Ok(())
}

/// Per-remote options that break restic's `rclone serve restic --stdio` connection:
/// progress output lands on the protocol's stdout, interactive mode waits for an answer.
/// Agents from 1.0.2 on switch them off for restic; older agents fail on such a remote.
const STDIO_BREAKING: [&str; 2] = ["global.progress", "global.interactive"];

/// Settings in the file that break restic on agents up to 1.0.1, as `[remote] key = value`.
pub fn stdio_breaking_options(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut remote = "";
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            remote = name.trim();
        } else if let Some((k, v)) = line.split_once('=')
            && STDIO_BREAKING.contains(&k.trim())
            // rclone reads booleans like Go's strconv.ParseBool
            && !matches!(v.trim(), "false" | "False" | "FALSE" | "f" | "F" | "0")
        {
            out.push(format!("[{remote}] {} = {}", k.trim(), v.trim()));
        }
    }
    out
}

/// Keys whose values are secrets (tokens, passwords, keys).
fn is_secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    if k.ends_with("_url") {
        return false;
    }
    ["token", "pass", "secret", "key", "credential"].iter().any(|s| k.contains(s))
}

/// What [`masked`] shows instead of a secret value.
pub const MASK: &str = "••••••••";

/// Display version with secrets masked.
pub fn masked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        match line.split_once('=') {
            Some((k, v)) if !line.trim_start().starts_with('[') && is_secret_key(k.trim()) && !v.trim().is_empty() => {
                out.push_str(k);
                out.push_str("= ");
                out.push_str(MASK);
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "[pcloud]\ntype = pcloud\ntoken = {\"access_token\":\"secret\"}\n\n[kdrive]\ntype = webdav\nurl = https://x.connect.kdrive.infomaniak.com\nuser = me@example.org\npass = obscured\n\n[crypt]\ntype = crypt\nremote = kdrive:enc\npassword = abc\n";

    #[test]
    fn finds_options_that_break_restic() {
        let text = "[filen]\ntype = filen\nglobal.transfers = 8\nglobal.progress = true\nglobal.stats_unit = bits\n\n\
                    [kd]\ntype = webdav\nglobal.progress = false\nglobal.interactive=1\n";
        assert_eq!(stdio_breaking_options(text), vec!["[filen] global.progress = true", "[kd] global.interactive = 1"]);
        assert!(stdio_breaking_options(SAMPLE).is_empty());
    }

    #[test]
    fn agent_version_gate() {
        assert!(!agent_supports("0.1.0"));
        assert!(!agent_supports("0.1.9-dev"));
        assert!(!agent_supports(""));
        assert!(agent_supports("0.2.0"));
        assert!(agent_supports("v0.2.1"));
        assert!(agent_supports("0.10.0"));
        assert!(agent_supports("1.0.0"));
    }

    #[test]
    fn parses_remotes() {
        let r = remotes(SAMPLE);
        assert_eq!(
            r.iter().map(|r| (r.name.as_str(), r.kind.as_str())).collect::<Vec<_>>(),
            [("pcloud", "pcloud"), ("kdrive", "webdav"), ("crypt", "crypt")]
        );
        assert!(validate(SAMPLE).is_ok());
    }

    #[test]
    fn masks_secrets() {
        let m = masked(SAMPLE);
        assert!(!m.contains("secret") && !m.contains("obscured") && !m.contains("abc"));
        assert!(m.contains("url = https://x.connect.kdrive.infomaniak.com"));
        assert!(m.contains("user = me@example.org"));
        assert!(m.contains("[pcloud]") && m.contains("remote = kdrive:enc"));
    }

    #[test]
    fn rejects_bad_files() {
        assert!(validate("").is_err());
        assert!(
            validate("# Encrypted rclone configuration File\n\nRCLONE_ENCRYPT_V0:\nabc")
                .unwrap_err()
                .contains("password-encrypted")
        );
        assert!(validate("type = pcloud\n").unwrap_err().contains("before the first"));
        assert!(validate("[a]\nurl = x\n").unwrap_err().contains("has no type"));
        assert!(validate("[a]\ntype = x\n[a]\ntype = y\n").unwrap_err().contains("duplicated"));
        assert!(validate("<html>\n").unwrap_err().contains("Line 1"));
        // Saving the masked view would replace the secrets with the placeholder.
        let e = validate(&masked(SAMPLE)).unwrap_err();
        assert!(e.contains("Line 3") && e.contains("\"token\"") && e.contains(MASK), "{e}");
    }

    #[test]
    fn normalizes_line_endings() {
        assert_eq!(normalize("\r\n[a]\r\ntype = x\r\n\r\n"), "[a]\ntype = x\n");
    }

    const KD: &str = "{\"access_token\":\"a1\",\"token_type\":\"Bearer\",\"refresh_token\":\"r1\",\"expiry\":\"2026-11-30T20:00:00+01:00\",\"expires_in\":7200}";
    const PC: &str = "{\"access_token\":\"p\",\"token_type\":\"bearer\",\"expiry\":\"0001-01-01T00:00:00Z\"}";

    fn conf() -> String {
        format!(
            "[pcloud]\ntype = pcloud\ntoken = {PC}\n\n[kdrive]\ntype = kdrive\ntoken = {KD}\ndrive_id = 42\n\n[internxt]\ntype = internxt\npass = x\n"
        )
    }

    #[test]
    fn finds_refreshable_tokens_only() {
        assert!(refreshable(KD));
        assert!(!refreshable(PC), "pCloud: no refresh token, never expires");
        assert_eq!(expiry(PC), None);
        assert_eq!(expiry(KD).unwrap().to_rfc3339(), "2026-11-30T19:00:00+00:00");
        assert_eq!(oauth_remotes(&conf()), vec![("kdrive".to_string(), KD.to_string())]);
        assert!(!agent_token(KD).contains("refresh_token") && agent_token(KD).contains("\"access_token\":\"a1\""));
    }

    #[test]
    fn distributed_and_merged_versions() {
        let c = conf();
        let d = distributed(&c, &["kdrive".into()]);
        assert!(!d.contains("r1") && d.contains(PC));
        assert!(d.contains("[kdrive]\ntype = kdrive\ndrive_id = 42\n\n[internxt]"));
        assert!(validate(&d).is_ok());
        // unchanged without managed remotes
        assert_eq!(distributed(&c, &[]), c);

        let fresh = KD.replace("a1", "a2").replace("r1", "r2");
        let map = BTreeMap::from([("kdrive".to_string(), TokenState { token: fresh.clone(), ..Default::default() })]);
        let m = merged(&c, &map);
        assert!(m.contains(&format!("drive_id = 42\ntoken = {fresh}\n\n[internxt]")) && !m.contains("r1"));
        assert_eq!(section_value(&m, "kdrive", "token").as_deref(), Some(fresh.as_str()));
        assert_eq!(section_text(&m, "pcloud").unwrap(), format!("[pcloud]\ntype = pcloud\ntoken = {PC}\n\n"));
    }

    #[test]
    fn upload_keeps_fresher_server_token() {
        let mut map = BTreeMap::new();
        adopt_tokens(&mut map, &conf());
        assert_eq!(map["kdrive"].token, KD);

        // server has refreshed in the meantime → re-uploading the old file changes nothing
        let newer = KD.replace("a1", "a2").replace("r1", "r2").replace("20:00", "21:00");
        map.get_mut("kdrive").unwrap().token = newer.clone();
        adopt_tokens(&mut map, &conf());
        assert_eq!(map["kdrive"].token, newer);

        // … unless the refresh fails (chain broken) and the file brings a different token
        map.get_mut("kdrive").unwrap().error = Some("invalid_grant".into());
        adopt_tokens(&mut map, &conf());
        assert_eq!(map["kdrive"].token, KD);
        assert!(map["kdrive"].error.is_none());

        // remote no longer in the file → token gone
        adopt_tokens(&mut map, "[pcloud]\ntype = pcloud\n");
        assert!(map.is_empty());
    }

    #[test]
    fn extracts_token_from_authorize_output() {
        let out = format!("Paste the following into your remote machine --->\n{KD}\n<---End paste\n");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&extract_token(&out).unwrap()).unwrap()["refresh_token"],
            "r1"
        );
        assert!(extract_token(PC).unwrap_err().to_string().contains("refresh_token"));
        assert!(extract_token("nothing").is_err());
        assert!(extract_token("{broken}").is_err());
    }

    #[test]
    fn shortens_rclone_errors() {
        let l =
            "2026/11/30 18:25:44 CRITICAL: Failed to create file system for \"kdrive:\": failed to find root folder";
        assert_eq!(short_rclone_error(l), "Failed to create file system for \"kdrive:\": failed to find root folder");
        let l = "2026/11/30 19:45:14 NOTICE: Failed to lsf with 2 errors: last error was: Get \"https://x\": couldn't fetch token: invalid_grant: maybe token expired? - try refreshing with \"rclone config reconnect pc:\"";
        assert_eq!(short_rclone_error(l), "couldn't fetch token: invalid_grant: maybe token expired?");
        assert_eq!(short_rclone_error(""), "rclone failed without a message");
    }
}
