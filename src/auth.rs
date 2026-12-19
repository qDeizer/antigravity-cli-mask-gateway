//! Access-token source.
//!
//! * macOS: the keychain item agy itself maintains (service `gemini`,
//!   `go-keyring-base64:` blob) — read via `/usr/bin/security`.
//! * Linux (or `--token-file`): a JSON file, default
//!   `~/.config/agy-gateway/token.json`, with `access_token` / `refresh_token`
//!   (flat, or agy's `{"token": {...}}` shape).
//!
//! When the access token is expired and a refresh_token plus OAuth client
//! credentials are available (env `AGY_OAUTH_CLIENT_ID` /
//! `AGY_OAUTH_CLIENT_SECRET`, `--oauth-client <json>`,
//! `~/.config/agy-gateway/oauth_client.json`, or keys in the token file), the
//! gateway refreshes it itself. File tokens are written back atomically
//! (0600); keychain tokens are only refreshed in memory (agy owns that item).

use crate::net;
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Shown whenever the token cannot be used or refreshed (refresh_token
/// rejected, missing, or upstream 401 after a refresh): a fresh login is needed.
pub const EXPIRED_HINT: &str = "Antigravity re-login required: the access token expired and could not be refreshed. \
Run `agy login`, then `agy-gateway export-token`, and copy the token file to the gateway host \
(`~/.config/agy-gateway/token.json`); retry afterwards.";
/// Refresh failed for a (probably) transient reason, e.g. network error.
pub const REFRESH_RETRY_HINT: &str = "Antigravity token refresh failed (network/temporary error); retry shortly. \
If it persists, re-login: run `agy login`, then `agy-gateway export-token`, and copy the token file \
to the gateway host (`~/.config/agy-gateway/token.json`).";
pub const TOKEN_ENDPOINT: &str = "oauth2.googleapis.com";
const SKEW: f64 = 60.0;

#[derive(Clone)]
pub struct Token {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expiry: Option<f64>, // epoch seconds
    pub email: Option<String>,
    /// `true` on unified/new accounts (e.g. agy's unified OAuth store) where
    /// cloudcode expects `X-Aicode-Account-Track`.
    pub unified: Option<bool>,
    /// Account track hint from the token document (e.g. `"consumer"`).
    pub auth_method: Option<String>,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Token(email={:?}, expiry={:?})", self.email, self.expiry)
    }
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

impl Token {
    pub fn seconds_left(&self) -> Option<f64> {
        self.expiry.map(|e| e - now())
    }
    fn fresh(&self) -> bool {
        self.seconds_left().map(|l| l > SKEW).unwrap_or(true)
    }
}

#[derive(Clone, Debug)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone, Debug)]
pub enum Source {
    Keychain { service: String },
    File(PathBuf),
    /// Tests: fixed token value.
    Static(String),
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(x).join("agy-gateway");
    }
    home().join(".config").join("agy-gateway")
}

pub fn default_token_file() -> PathBuf {
    config_dir().join("token.json")
}

// ------------------------------------------------------------ parsing

/// RFC 3339 timestamp -> epoch seconds (handles fractional seconds + offsets).
pub fn parse_rfc3339(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    let num = |a: usize, l: usize| -> Option<i64> { s.get(a..a + l)?.parse().ok() };
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b't' || b[10] == b' ') {
        return None;
    }
    let mut i = 19;
    let mut frac = 0.0;
    if i < b.len() && b[i] == b'.' {
        let st = i + 1;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        frac = format!("0.{}", &s[st..i]).parse().unwrap_or(0.0);
    }
    let mut offset: i64 = 0;
    if i < b.len() {
        match b[i] {
            b'Z' | b'z' => {}
            b'+' | b'-' => {
                let sign = if b[i] == b'-' { -1 } else { 1 };
                let oh: i64 = s.get(i + 1..i + 3)?.parse().ok()?;
                let om: i64 = s.get(i + 4..i + 6).and_then(|x| x.parse().ok()).unwrap_or(0);
                offset = sign * (oh * 3600 + om * 60);
            }
            _ => return None,
        }
    }
    // days from civil (Howard Hinnant)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + h * 3600 + mi * 60 + se - offset) as f64 + frac)
}

pub fn format_rfc3339(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn expiry_of(tok: &Value) -> Option<f64> {
    if let Some(s) = tok.get("expiry").and_then(Value::as_str) {
        return parse_rfc3339(s);
    }
    for k in ["expires_at", "expiry_date"] {
        if let Some(n) = tok.get(k).and_then(Value::as_f64) {
            // expiry_date (google-auth-library) is in milliseconds.
            return Some(if n > 1e11 { n / 1000.0 } else { n });
        }
    }
    None
}

/// Parse a token document: agy's keychain blob (`go-keyring-base64:...`),
/// agy's JSON shape `{"token": {...}, "id_token_email": ...}` or a flat
/// `{"access_token", "refresh_token", "expiry"|"expires_at"}` object.
pub fn parse_token_doc(raw: &str) -> Result<(Token, Value), String> {
    let raw = raw.trim();
    let doc: Value = if let Some(blob) = raw.strip_prefix("go-keyring-base64:") {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(blob.trim())
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(blob.trim().trim_end_matches('=')))
            .map_err(|e| format!("keychain blob not base64: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("keychain blob not JSON: {e}"))?
    } else {
        serde_json::from_str(raw).map_err(|e| format!("token is not JSON: {e}"))?
    };
    let tok = doc.get("token").filter(|t| t.is_object()).unwrap_or(&doc);
    let access = tok.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    let refresh = tok.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if access.is_empty() && refresh.is_none() {
        return Err("token document has neither access_token nor refresh_token".into());
    }
    let email = doc
        .get("id_token_email")
        .or_else(|| doc.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let unified = doc.get("unified").and_then(Value::as_bool);
    let auth_method = doc
        .get("auth_method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((
        Token { access_token: access, refresh_token: refresh, expiry: expiry_of(tok), email, unified, auth_method },
        doc,
    ))
}

// ------------------------------------------------------------ oauth client

fn client_from_value(v: &Value) -> Option<OAuthClient> {
    let v = v.get("installed").or_else(|| v.get("web")).unwrap_or(v);
    let id = v.get("client_id")?.as_str()?.to_string();
    let secret = v.get("client_secret")?.as_str()?.to_string();
    if id.is_empty() || secret.is_empty() {
        return None;
    }
    Some(OAuthClient { client_id: id, client_secret: secret })
}

/// Lookup order: explicit file, env vars, token document keys, default file.
pub fn find_oauth_client(explicit: Option<&Path>, token_doc: Option<&Value>) -> Option<OAuthClient> {
    if let Some(p) = explicit {
        if let Some(c) = std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).and_then(|v: Value| client_from_value(&v)) {
            return Some(c);
        }
    }
    if let (Ok(id), Ok(secret)) = (std::env::var("AGY_OAUTH_CLIENT_ID"), std::env::var("AGY_OAUTH_CLIENT_SECRET")) {
        if !id.is_empty() && !secret.is_empty() {
            return Some(OAuthClient { client_id: id, client_secret: secret });
        }
    }
    if let Some(doc) = token_doc {
        if let Some(c) = client_from_value(doc) {
            return Some(c);
        }
        if let Some(c) = doc.get("token").and_then(client_from_value) {
            return Some(c);
        }
    }
    let p = config_dir().join("oauth_client.json");
    std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).and_then(|v: Value| client_from_value(&v))
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{:02X}", b),
            })
            .collect()
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// POST https://oauth2.googleapis.com/token (grant_type=refresh_token).
/// Why a refresh failed. `rejected` = the OAuth server refused the grant
/// (e.g. `invalid_grant`: refresh_token expired/revoked) -> re-login needed.
#[derive(Debug, Clone)]
pub struct RefreshError {
    pub rejected: bool,
    pub reason: String,
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

pub async fn refresh_access_token(
    client: &OAuthClient,
    refresh_token: &str,
    endpoint: &net::Target,
) -> Result<(String, Option<f64>, Option<String>), RefreshError> {
    let transient = |reason: String| RefreshError { rejected: false, reason };
    let body = form_encode(&[
        ("client_id", &client.client_id),
        ("client_secret", &client.client_secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ]);
    let headers = vec![
        ("Host".to_string(), endpoint.host.clone()),
        ("User-Agent".to_string(), "Go-http-client/1.1".to_string()),
        ("Content-Length".to_string(), body.len().to_string()),
        ("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string()),
        ("Accept-Encoding".to_string(), "gzip".to_string()),
    ];
    let raw = net::request_bytes("POST", "/token", &headers, body.as_bytes());
    let mut resp = net::roundtrip(endpoint, &raw, Duration::from_secs(20), Duration::from_secs(30))
        .await
        .map_err(|e| transient(format!("token refresh failed: {e}")))?;
    let data = resp.read_all(1 << 20).await.map_err(|e| transient(format!("token refresh failed: {e}")))?;
    let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    if resp.status != 200 {
        let code = v.get("error").and_then(Value::as_str);
        let desc = v.get("error_description").and_then(Value::as_str);
        let msg = match (code, desc) {
            (Some(c), Some(d)) => format!("{c}: {d}"),
            (Some(c), None) => c.to_string(),
            (None, Some(d)) => d.to_string(),
            (None, None) => String::from_utf8_lossy(&data).chars().take(200).collect(),
        };
        // 4xx (invalid_grant, invalid_client, unauthorized_client, ...) = the
        // grant itself is bad; 5xx / 429 are worth retrying.
        let rejected = (400..500).contains(&resp.status) && resp.status != 429;
        let verb = if rejected { "rejected" } else { "failed" };
        let reason = format!("token refresh {verb} (HTTP {}): {}", resp.status, msg);
        return Err(RefreshError { rejected, reason });
    }
    let access = v
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| transient("token refresh: no access_token in response".into()))?
        .to_string();
    let exp = v.get("expires_in").and_then(Value::as_f64).map(|s| now() + s);
    let new_refresh = v.get("refresh_token").and_then(Value::as_str).map(str::to_string);
    Ok((access, exp, new_refresh))
}

// ------------------------------------------------------------ token store

pub fn read_keychain(service: &str) -> Result<String, String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("cannot run security: {e}"))?;
    if !out.status.success() {
        return Err(format!("no keychain item for service '{service}'; log in with `agy` first"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Write the refreshed token back into the file, preserving its shape.
fn write_back(path: &Path, doc: &Value, tok: &Token) -> std::io::Result<()> {
    let mut doc = doc.clone();
    {
        let target = if doc.get("token").map(Value::is_object).unwrap_or(false) { &mut doc["token"] } else { &mut doc };
        target["access_token"] = json!(tok.access_token);
        if let Some(r) = &tok.refresh_token {
            target["refresh_token"] = json!(r);
        }
        if let Some(e) = tok.expiry {
            if target.get("expires_at").is_some() {
                target["expires_at"] = json!(e.floor() as i64);
            } else {
                target["expiry"] = json!(format_rfc3339(e));
            }
            if target.get("expires_in").is_some() {
                target["expires_in"] = json!((e - now()).max(0.0) as i64);
            }
        }
    }
    let tmp = path.with_extension("json.tmp");
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        use std::io::Write;
        f.write_all(serde_json::to_string_pretty(&doc).unwrap().as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

pub struct TokenStore {
    source: Source,
    oauth_file: Option<PathBuf>,
    endpoint: net::Target,
    state: tokio::sync::Mutex<Option<(Token, Value)>>,
    status: std::sync::Mutex<AuthStatus>,
}

/// Last token/refresh outcome, surfaced on /health. Cleared on success.
#[derive(Clone, Debug, Default)]
pub struct AuthStatus {
    /// A fresh `agy login` + `agy-gateway export-token` is needed.
    pub reauth_required: bool,
    /// Short text of the last token/refresh error (None after a success).
    pub token_error: Option<String>,
}

struct Fail {
    reauth: bool,
    reason: String,
}

impl Fail {
    fn reauth(reason: impl Into<String>) -> Self {
        Fail { reauth: true, reason: reason.into() }
    }
}

impl TokenStore {
    pub fn new(source: Source, oauth_file: Option<PathBuf>) -> Self {
        TokenStore {
            source,
            oauth_file,
            endpoint: net::Target::https(TOKEN_ENDPOINT),
            state: tokio::sync::Mutex::new(None),
            status: std::sync::Mutex::new(AuthStatus::default()),
        }
    }

    pub fn status(&self) -> AuthStatus {
        self.status.lock().unwrap().clone()
    }

    fn set_status(&self, st: AuthStatus) {
        *self.status.lock().unwrap() = st;
    }

    /// The upstream still rejected the (possibly just refreshed) token.
    pub fn mark_rejected(&self, reason: &str) {
        self.set_status(AuthStatus { reauth_required: true, token_error: Some(short(reason)) });
    }

    pub fn with_endpoint(mut self, t: net::Target) -> Self {
        self.endpoint = t;
        self
    }

    pub fn describe(&self) -> String {
        match &self.source {
            Source::Keychain { service } => format!("macOS keychain (service '{service}')"),
            Source::File(p) => format!("file {}", p.display()),
            Source::Static(_) => "static".into(),
        }
    }

    fn load(&self) -> Result<(Token, Value), String> {
        match &self.source {
            Source::Keychain { service } => parse_token_doc(&read_keychain(service)?),
            Source::File(p) => {
                let s = std::fs::read_to_string(p).map_err(|e| {
                    format!("cannot read token file {}: {e} (create it with `agy-gateway export-token` on a Mac, or write {{\"access_token\":…,\"refresh_token\":…}})", p.display())
                })?;
                parse_token_doc(&s)
            }
            Source::Static(t) => Ok((
                Token { access_token: t.clone(), refresh_token: None, expiry: None, email: None, unified: None, auth_method: None },
                json!({}),
            )),
        }
    }

    /// A token believed valid; refreshes via OAuth when possible.
    /// `force_reload` = the upstream rejected the cached token (401).
    /// On failure the error text tells the user how to re-login, and
    /// [`status`](Self::status) records `reauth_required` / `token_error`.
    pub async fn get(&self, force_reload: bool) -> Result<Token, String> {
        match self.get_inner(force_reload).await {
            Ok(t) => {
                self.set_status(AuthStatus::default());
                Ok(t)
            }
            Err(f) => {
                self.set_status(AuthStatus { reauth_required: f.reauth, token_error: Some(short(&f.reason)) });
                let hint = if f.reauth { EXPIRED_HINT } else { REFRESH_RETRY_HINT };
                crate::log::warn(&format!("token unavailable: {}", f.reason));
                Err(format!("{hint} ({})", f.reason))
            }
        }
    }

    async fn get_inner(&self, force_reload: bool) -> Result<Token, Fail> {
        let mut st = self.state.lock().await;
        let usable = |t: &Token| t.fresh() && !t.access_token.is_empty();
        let rejected = st.as_ref().map(|(t, _)| t.access_token.clone());
        if !force_reload {
            if let Some((t, _)) = st.as_ref() {
                if usable(t) {
                    return Ok(t.clone());
                }
            }
        }
        let (tok, doc) = match self.load() {
            Ok(l) => l,
            Err(e) => match st.clone() {
                Some(c) => c,
                None => return Err(Fail::reauth(e)),
            },
        };
        let is_new = !force_reload || rejected.as_deref() != Some(tok.access_token.as_str());
        if usable(&tok) && is_new {
            *st = Some((tok.clone(), doc));
            return Ok(tok);
        }
        // expired / rejected: refresh with the refresh_token
        let refresh = tok
            .refresh_token
            .clone()
            .or_else(|| st.as_ref().and_then(|(t, _)| t.refresh_token.clone()));
        let Some(refresh) = refresh else {
            return Err(Fail::reauth("access token expired and no refresh_token available"));
        };
        let Some(client) = find_oauth_client(self.oauth_file.as_deref(), Some(&doc)) else {
            return Err(Fail::reauth(format!(
                "access token expired; no OAuth client credentials to refresh it (set AGY_OAUTH_CLIENT_ID/AGY_OAUTH_CLIENT_SECRET or {})",
                config_dir().join("oauth_client.json").display()
            )));
        };
        let (access, exp, new_refresh) = refresh_access_token(&client, &refresh, &self.endpoint)
            .await
            .map_err(|e| Fail { reauth: e.rejected, reason: e.reason })?;
        let fresh = Token {
            access_token: access,
            refresh_token: Some(new_refresh.unwrap_or(refresh)),
            expiry: exp,
            email: tok.email.clone(),
            unified: tok.unified,
            auth_method: tok.auth_method.clone(),
        };
        if let Source::File(p) = &self.source {
            if let Err(e) = write_back(p, &doc, &fresh) {
                crate::log::warn(&format!("could not write refreshed token to {}: {e}", p.display()));
            }
        }
        crate::log::info(&format!(
            "access token refreshed via OAuth (expires in {}s)",
            fresh.seconds_left().map(|s| s as i64).unwrap_or(-1)
        ));
        *st = Some((fresh.clone(), doc));
        Ok(fresh)
    }

    /// Best-effort token for /health; never refreshes.
    pub async fn peek(&self) -> Option<Token> {
        let mut st = self.state.lock().await;
        if st.as_ref().map(|(t, _)| !t.fresh()).unwrap_or(true) {
            if let Ok(l) = self.load() {
                if st.as_ref().map(|(m, _)| l.0.expiry.unwrap_or(0.0) >= m.expiry.unwrap_or(0.0)).unwrap_or(true) {
                    // a new, still-valid token appeared (re-login / export-token): clear the error
                    let replaced = st.as_ref().map(|(m, _)| m.access_token != l.0.access_token).unwrap_or(true);
                    if replaced && l.0.fresh() && !l.0.access_token.is_empty() {
                        self.set_status(AuthStatus::default());
                    }
                    *st = Some(l);
                }
            }
        }
        st.as_ref().map(|(t, _)| t.clone())
    }

    pub async fn can_refresh(&self) -> bool {
        let st = self.state.lock().await;
        let doc = st.as_ref().map(|(_, d)| d.clone());
        let has_refresh = st.as_ref().and_then(|(t, _)| t.refresh_token.clone()).is_some();
        has_refresh && find_oauth_client(self.oauth_file.as_deref(), doc.as_ref()).is_some()
    }
}

fn short(s: &str) -> String {
    const MAX: usize = 240;
    let s = s.trim();
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(MAX).collect::<String>())
    }
}

/// `agy-gateway export-token`: write the keychain token as a portable file.
pub fn export_token(service: &str, out: &Path) -> Result<(), String> {
    let (tok, doc) = parse_token_doc(&read_keychain(service)?)?;
    let mut flat = json!({
        "access_token": tok.access_token,
        "refresh_token": tok.refresh_token,
        "expiry": tok.expiry.map(format_rfc3339),
        "token_type": "Bearer",
    });
    if let Some(e) = doc.get("id_token_email") {
        flat["email"] = e.clone();
    }
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    write_back(out, &flat, &tok).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0.0));
        let a = parse_rfc3339("2026-12-17T13:30:12.001156+03:00").unwrap();
        let b = parse_rfc3339("2026-12-17T10:30:12Z").unwrap();
        assert!((a - b - 0.001156).abs() < 1e-6);
        assert_eq!(format_rfc3339(b), "2026-12-17T10:30:12Z");
        assert_eq!(format_rfc3339(951782400.0), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn parses_keychain_blob_and_flat_json() {
        let inner = json!({"token": {"access_token": "ya29.X", "refresh_token": "1//r", "expiry": "2999-01-01T00:00:00Z"}, "id_token_email": "u@example.com"});
        let blob = format!("go-keyring-base64:{}", base64::engine::general_purpose::STANDARD.encode(inner.to_string()));
        let (t, _) = parse_token_doc(&blob).unwrap();
        assert_eq!(t.access_token, "ya29.X");
        assert_eq!(t.refresh_token.as_deref(), Some("1//r"));
        assert_eq!(t.email.as_deref(), Some("u@example.com"));
        let (t, _) = parse_token_doc(r#"{"access_token":"a","refresh_token":"r","expires_at":4102444800}"#).unwrap();
        assert_eq!(t.expiry, Some(4102444800.0));
        let (t, _) = parse_token_doc(r#"{"access_token":"a","expiry_date":4102444800000}"#).unwrap();
        assert_eq!(t.expiry, Some(4102444800.0));
    }

    #[test]
    fn oauth_client_lookup_from_doc() {
        let doc = json!({"installed": {"client_id": "id", "client_secret": "sec"}});
        let c = client_from_value(&doc).unwrap();
        assert_eq!((c.client_id.as_str(), c.client_secret.as_str()), ("id", "sec"));
        assert_eq!(form_encode(&[("a b", "1/2")]), "a%20b=1%2F2");
    }
}
