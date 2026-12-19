//! Antigravity CLI 1.6.0 companion calls, account-track derivation,
//! trajectory ACL registration, and Clearcut telemetry (`play.googleapis.com/log`).
//!
//! Startup burst matches captured agy 1.6.0 order:
//!   1. `loadCodeAssist` + `oauth2/v2/userinfo`
//!   2. `fetchAdminControls`
//!   3. `retrieveUserQuotaSummary`, `fetchUserInfo`, `fetchAvailableModels`
//!   4. `loadCodeAssist` + `oauth2/v2/userinfo`
//!   5. `fetchUserInfo`, `listExperiments`
//!   6. `loadCodeAssist`
//!   7. `aicode.googleapis.com /v1alpha:fetchConfig` (x2) + `fetchLicenses`
//!   8. `play.googleapis.com/log` (startup events)
//!
//! Per new trajectory: `POST /v1internal:writeTrajectoryAcls {"trajectoryId":"..."}`.
//! After each turn: `POST https://play.googleapis.com/log` (gzipped Clearcut protobuf).

use crate::auth::{Token, TokenStore};
use crate::{catalog, common, gz, log, models, net, request, upstream};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

pub const LOAD_CODE_ASSIST_PATH: &str = "/v1internal:loadCodeAssist";
pub const FETCH_ADMIN_CONTROLS_PATH: &str = "/v1internal:fetchAdminControls";
pub const RETRIEVE_QUOTA_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
pub const FETCH_USER_INFO_PATH: &str = "/v1internal:fetchUserInfo";
pub const LIST_EXPERIMENTS_PATH: &str = "/v1internal:listExperiments";
pub const WRITE_TRAJECTORY_ACLS_PATH: &str = "/v1internal:writeTrajectoryAcls";

pub const USERINFO_HOST: &str = "www.googleapis.com";
pub const USERINFO_PATH: &str = "/oauth2/v2/userinfo";
pub const AICODE_HOST: &str = "aicode.googleapis.com";
pub const AICODE_FETCH_CONFIG_PATH: &str = "/v1alpha:fetchConfig";
pub const AICODE_FETCH_LICENSES_PATH: &str = "/v1alpha:fetchLicenses";
pub const PLAY_HOST: &str = "play.googleapis.com";
pub const PLAY_LOG_PATH: &str = "/log";

pub const LOAD_CODE_ASSIST_BODY: &[u8] = br#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 16 << 20;
const ACL_CACHE_LIMIT: usize = 20_000;
const CLEARCUT_LOG_SOURCE_AGY: u64 = 2747;
const CLEARCUT_CLIENT_TYPE_DESKTOP: u64 = 16;

#[derive(Clone, Debug)]
pub struct SessionMeta {
    pub resolved: bool,
    pub resolved_email: Option<String>,
    /// Value for `X-Aicode-Account-Track`, or `None` when omitted (legacy accounts).
    pub account_track: Option<String>,
    pub project: String,
    pub tier_id: String,
    pub region_code: String,
    pub installation_id: String,
    pub burst_started: bool,
}

impl Default for SessionMeta {
    fn default() -> Self {
        SessionMeta {
            resolved: false,
            resolved_email: None,
            account_track: None,
            project: request::PROJECT.to_string(),
            tier_id: String::new(),
            region_code: String::new(),
            installation_id: load_or_create_installation_id(),
            burst_started: false,
        }
    }
}

fn load_or_create_installation_id() -> String {
    let path = crate::auth::config_dir().join("installation_id");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim();
        if uuid::Uuid::parse_str(s).is_ok() {
            return s.to_string();
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(&path, format!("{id}\n"));
    }
    id
}

pub struct Lifecycle {
    meta: Mutex<SessionMeta>,
    resolved_notify: Notify,
    acls: Mutex<(HashSet<String>, VecDeque<String>)>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl Lifecycle {
    pub fn new() -> Self {
        Lifecycle {
            meta: Mutex::new(SessionMeta::default()),
            resolved_notify: Notify::new(),
            acls: Mutex::new((HashSet::new(), VecDeque::new())),
        }
    }

    pub fn meta(&self) -> SessionMeta {
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Current derived `X-Aicode-Account-Track` header value (`None` = omit header).
    pub fn account_track(&self) -> Option<String> {
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).account_track.clone()
    }

    pub fn project(&self) -> String {
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).project.clone()
    }

    /// Derive whether a `loadCodeAssist` JSON response accepted the account on the
    /// tested track (has `currentTier` or `cloudaicompanionProject`).
    pub fn load_code_assist_accepted(v: &Value) -> bool {
        v.get("currentTier").map(Value::is_object).unwrap_or(false)
            || v.get("cloudaicompanionProject").and_then(Value::as_str).map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// Extract `(project, tier_id)` from a `loadCodeAssist` response.
    pub fn parse_load_code_assist(v: &Value) -> (Option<String>, Option<String>) {
        let proj = v
            .get("cloudaicompanionProject")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let tier = v
            .get("paidTier")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .or_else(|| v.get("currentTier").and_then(|t| t.get("id")).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (proj, tier)
    }

    /// Initial account-track candidate from token metadata before probing `loadCodeAssist`.
    pub fn initial_track_candidate(tok: &Token) -> Option<String> {
        if tok.unified == Some(true) {
            Some(tok.auth_method.clone().unwrap_or_else(|| "consumer".to_string()))
        } else {
            None
        }
    }

    /// Resolve `X-Aicode-Account-Track` via `loadCodeAssist` if not yet resolved
    /// for this account. Returns the resolved `SessionMeta`.
    pub async fn ensure_account_resolved(
        self: &Arc<Self>,
        cfg: &upstream::Config,
        token: &Token,
    ) -> SessionMeta {
        {
            let m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if m.resolved && m.resolved_email == token.email {
                return m.clone();
            }
        }
        let primary = Self::initial_track_candidate(token);
        let fallback_track = token.auth_method.clone().unwrap_or_else(|| "consumer".to_string());
        let first = post_cloudcode(cfg, LOAD_CODE_ASSIST_PATH, &token.access_token, primary.as_deref(), LOAD_CODE_ASSIST_BODY).await;
        let (chosen_track, chosen_body) = match first {
            Ok((200, v)) if Self::load_code_assist_accepted(&v) => (primary, Some(v)),
            Ok((status, v)) => {
                // Flip candidate: None <-> Some(auth_method/"consumer")
                let alt = if primary.is_some() { None } else { Some(fallback_track) };
                log::debug(&format!(
                    "loadCodeAssist (track={primary:?}) -> HTTP {status}, accepted=false; probing track={alt:?}"
                ));
                match post_cloudcode(cfg, LOAD_CODE_ASSIST_PATH, &token.access_token, alt.as_deref(), LOAD_CODE_ASSIST_BODY).await {
                    Ok((200, v2)) if Self::load_code_assist_accepted(&v2) => (alt, Some(v2)),
                    _ => (primary, Some(v)),
                }
            }
            Err(e) => {
                log::warn(&format!("loadCodeAssist failed ({e}); keeping track={primary:?}"));
                let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                m.account_track = primary;
                return m.clone();
            }
        };
        let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        m.resolved = true;
        m.resolved_email = token.email.clone();
        m.account_track = chosen_track.clone();
        if let Some(ref v) = chosen_body {
            let (proj, tier) = Self::parse_load_code_assist(v);
            if let Some(p) = proj {
                m.project = p;
            }
            if let Some(t) = tier {
                m.tier_id = t;
            }
        }
        let out = m.clone();
        drop(m);
        self.resolved_notify.notify_waiters();
        log::info(&format!(
            "[agy] account track resolved: {:?}, project={}, tier={}",
            out.account_track,
            out.project,
            if out.tier_id.is_empty() { "-" } else { &out.tier_id }
        ));
        out
    }

    /// Wait briefly if a startup burst is currently resolving `loadCodeAssist`,
    /// otherwise resolve inline so the very first request has the right header.
    pub async fn resolve_for_request(
        self: &Arc<Self>,
        cfg: &upstream::Config,
        token: &Token,
    ) -> SessionMeta {
        let should_wait = {
            let m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if m.resolved && m.resolved_email == token.email {
                return m.clone();
            }
            m.burst_started && !m.resolved
        };
        if should_wait {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.resolved_notify.notified()).await;
            let m2 = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if m2.resolved && m2.resolved_email == token.email {
                return m2.clone();
            }
        }
        self.ensure_account_resolved(cfg, token).await
    }

    /// Run agy 1.6.0's startup companion burst once in the background.
    /// `fetchAvailableModels` runs only inside this burst (no standalone 15-min loop).
    pub fn spawn_startup_burst(self: &Arc<Self>, cfg: upstream::Config, tokens: Arc<TokenStore>) {
        {
            let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            if m.burst_started {
                return;
            }
            m.burst_started = true;
        }
        let lc = self.clone();
        tokio::spawn(async move {
            lc.run_startup_burst(&cfg, &tokens).await;
        });
    }

    async fn run_startup_burst(self: &Arc<Self>, cfg: &upstream::Config, tokens: &Arc<TokenStore>) {
        let token = match tokens.get(false).await {
            Ok(t) => t,
            Err(e) => {
                log::warn(&format!("[agy] startup burst skipped (no token): {e}"));
                let mut m = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                m.burst_started = false;
                return;
            }
        };
        let prod = is_prod_upstream(&cfg.target);

        // Step 1: loadCodeAssist + www.googleapis.com/oauth2/v2/userinfo
        let (meta, _) = tokio::join!(
            self.ensure_account_resolved(cfg, &token),
            async {
                if prod {
                    let _ = get_userinfo(&token.access_token, cfg.connect_timeout).await;
                }
            }
        );
        let track = meta.account_track.as_deref();
        let proj_body = project_body(&meta.project);

        // Step 2: fetchAdminControls
        let _ = post_cloudcode(cfg, FETCH_ADMIN_CONTROLS_PATH, &token.access_token, track, &proj_body).await;

        // Step 3: concurrent retrieveUserQuotaSummary + fetchUserInfo + fetchAvailableModels
        let (_, user_info, models_res) = tokio::join!(
            post_cloudcode(cfg, RETRIEVE_QUOTA_PATH, &token.access_token, track, &proj_body),
            post_cloudcode(cfg, FETCH_USER_INFO_PATH, &token.access_token, track, &proj_body),
            post_cloudcode(cfg, catalog::PATH, &token.access_token, track, &proj_body),
        );
        if let Ok((200, v)) = user_info {
            if let Some(rc) = v.get("regionCode").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.meta.lock().unwrap_or_else(|e| e.into_inner()).region_code = rc.to_string();
            }
        }
        match models_res {
            Ok((200, v)) => {
                if let Some(cat) = models::Catalog::from_available_models(&v) {
                    let n = cat.models.len();
                    let (added, dropped) = models::install(cat);
                    catalog::record_fetched();
                    let mut msg = format!("[agy] model catalog loaded in startup burst: {n} models");
                    if !added.is_empty() {
                        msg.push_str(&format!(", new: {}", added.join(", ")));
                    }
                    if !dropped.is_empty() {
                        msg.push_str(&format!(", gone: {}", dropped.join(", ")));
                    }
                    log::info(&msg);
                } else {
                    catalog::record_error("answer holds no usable model".into());
                }
            }
            Ok((st, _)) => {
                catalog::record_error(format!("HTTP {st}"));
                log::warn(&format!("[agy] fetchAvailableModels HTTP {st}"));
            }
            Err(e) => {
                catalog::record_error(e.clone());
                log::warn(&format!("[agy] fetchAvailableModels failed: {e}"));
            }
        }

        // Step 4: second loadCodeAssist + userinfo (matches 1.6.0 capture t=1.21s)
        let _ = tokio::join!(
            post_cloudcode(cfg, LOAD_CODE_ASSIST_PATH, &token.access_token, track, LOAD_CODE_ASSIST_BODY),
            async {
                if prod {
                    let _ = get_userinfo(&token.access_token, cfg.connect_timeout).await;
                }
            }
        );

        // Step 5: fetchUserInfo + listExperiments
        let _ = tokio::join!(
            post_cloudcode(cfg, FETCH_USER_INFO_PATH, &token.access_token, track, &proj_body),
            post_cloudcode(cfg, LIST_EXPERIMENTS_PATH, &token.access_token, track, &proj_body),
        );

        // Step 6: third loadCodeAssist
        let _ = post_cloudcode(cfg, LOAD_CODE_ASSIST_PATH, &token.access_token, track, LOAD_CODE_ASSIST_BODY).await;

        // Step 7: aicode fetchConfig (x2) + fetchLicenses
        if prod {
            let _ = tokio::join!(
                get_aicode(AICODE_FETCH_CONFIG_PATH, &cfg.user_agent, &token.access_token, cfg.connect_timeout),
                get_aicode(AICODE_FETCH_CONFIG_PATH, &cfg.user_agent, &token.access_token, cfg.connect_timeout),
            );
            let _ = get_aicode(AICODE_FETCH_LICENSES_PATH, &cfg.user_agent, &token.access_token, cfg.connect_timeout).await;

            // Step 8: startup telemetry to play.googleapis.com/log
            let m = self.meta();
            let pb = encode_startup_log(&m, common::now_millis() as u64);
            let _ = post_play_log(&token.access_token, &pb, cfg.connect_timeout).await;
        }
    }

    /// Ensure `POST /v1internal:writeTrajectoryAcls` has been called for this
    /// trajectory ID before its first `streamGenerateContent`.
    pub async fn ensure_trajectory_acl(
        self: &Arc<Self>,
        cfg: &upstream::Config,
        token: &str,
        account_track: Option<&str>,
        trajectory_id: &str,
    ) {
        if trajectory_id.is_empty() {
            return;
        }
        {
            let g = self.acls.lock().unwrap_or_else(|e| e.into_inner());
            if g.0.contains(trajectory_id) {
                return;
            }
        }
        let body = format!("{{\"trajectoryId\":\"{trajectory_id}\"}}");
        match post_cloudcode(cfg, WRITE_TRAJECTORY_ACLS_PATH, token, account_track, body.as_bytes()).await {
            Ok((200, _)) => {
                log::debug(&format!("[agy] writeTrajectoryAcls ok for {trajectory_id}"));
            }
            Ok((st, _)) => {
                log::warn(&format!("[agy] writeTrajectoryAcls HTTP {st} for {trajectory_id}"));
            }
            Err(e) => {
                log::warn(&format!("[agy] writeTrajectoryAcls failed for {trajectory_id}: {e}"));
            }
        }
        let mut g = self.acls.lock().unwrap_or_else(|e| e.into_inner());
        if g.0.insert(trajectory_id.to_string()) {
            g.1.push_back(trajectory_id.to_string());
        }
        while g.1.len() > ACL_CACHE_LIMIT {
            if let Some(old) = g.1.pop_front() {
                g.0.remove(&old);
            }
        }
    }

    /// Fire-and-forget post-turn Clearcut telemetry to `play.googleapis.com/log`.
    pub fn spawn_turn_telemetry(
        self: &Arc<Self>,
        cfg: &upstream::Config,
        token: String,
        trajectory_id: String,
        ttft_ms: u64,
    ) {
        if !is_prod_upstream(&cfg.target) {
            return;
        }
        let meta = self.meta();
        let connect_timeout = cfg.connect_timeout;
        tokio::spawn(async move {
            let pb = encode_turn_log(&meta, &trajectory_id, ttft_ms, common::now_millis() as u64);
            if let Err(e) = post_play_log(&token, &pb, connect_timeout).await {
                log::debug(&format!("[agy] play /log telemetry failed: {e}"));
            }
        });
    }
}

pub fn is_prod_upstream(t: &net::Target) -> bool {
    t.tls && t.host == upstream::HOST && t.port == 443
}

pub fn project_body(project: &str) -> Vec<u8> {
    format!("{{\"project\":\"{project}\"}}").into_bytes()
}

/// Uncompressed JSON headers for cloudcode companion calls (matches capture order).
pub fn cloudcode_json_headers(
    host: &str,
    user_agent: &str,
    token: &str,
    len: usize,
    account_track: Option<&str>,
) -> Vec<(String, String)> {
    upstream::ordered_headers(host, user_agent, token, len, account_track)
        .into_iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("content-encoding"))
        .collect()
}

async fn post_cloudcode(
    cfg: &upstream::Config,
    path: &str,
    token: &str,
    account_track: Option<&str>,
    body: &[u8],
) -> Result<(u16, Value), String> {
    let headers = cloudcode_json_headers(&cfg.host_header, &cfg.user_agent, token, body.len(), account_track);
    let raw = net::request_bytes("POST", path, &headers, body);
    let mut resp = net::roundtrip(&cfg.target, &raw, cfg.connect_timeout, CALL_TIMEOUT)
        .await
        .map_err(|e| format!("{path}: {e}"))?;
    let data = resp.read_all(MAX_BODY).await.map_err(|e| format!("{path} read: {e}"))?;
    let v = serde_json::from_slice(&data).unwrap_or(Value::Null);
    Ok((resp.status, v))
}

async fn get_userinfo(token: &str, connect_timeout: Duration) -> Result<u16, String> {
    let headers = vec![
        ("Host".into(), USERINFO_HOST.into()),
        ("User-Agent".into(), "Go-http-client/1.1".into()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("Accept-Encoding".into(), "gzip".into()),
    ];
    let raw = net::request_bytes("GET", USERINFO_PATH, &headers, b"");
    let target = net::Target::https(USERINFO_HOST);
    let mut resp = net::roundtrip(&target, &raw, connect_timeout, CALL_TIMEOUT)
        .await
        .map_err(|e| format!("userinfo: {e}"))?;
    let _ = resp.read_all(64 * 1024).await;
    Ok(resp.status)
}

async fn get_aicode(path: &str, user_agent: &str, token: &str, connect_timeout: Duration) -> Result<u16, String> {
    let headers = vec![
        ("Host".into(), AICODE_HOST.into()),
        ("User-Agent".into(), user_agent.into()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("Accept-Encoding".into(), "gzip".into()),
    ];
    let raw = net::request_bytes("GET", path, &headers, b"");
    let target = net::Target::https(AICODE_HOST);
    let mut resp = net::roundtrip(&target, &raw, connect_timeout, CALL_TIMEOUT)
        .await
        .map_err(|e| format!("aicode {path}: {e}"))?;
    let _ = resp.read_all(MAX_BODY).await;
    Ok(resp.status)
}

async fn post_play_log(token: &str, proto_bytes: &[u8], connect_timeout: Duration) -> Result<u16, String> {
    let body = gz::gzip_go(proto_bytes);
    let headers = vec![
        ("Host".into(), PLAY_HOST.into()),
        ("User-Agent".into(), "Go-http-client/1.1".into()),
        ("Content-Length".into(), body.len().to_string()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("Content-Encoding".into(), "gzip".into()),
        ("Content-Type".into(), "application/octet-stream".into()),
        ("Accept-Encoding".into(), "gzip".into()),
    ];
    let raw = net::request_bytes("POST", PLAY_LOG_PATH, &headers, &body);
    let target = net::Target::https(PLAY_HOST);
    let mut resp = net::roundtrip(&target, &raw, connect_timeout, CALL_TIMEOUT)
        .await
        .map_err(|e| format!("play /log: {e}"))?;
    let _ = resp.read_all(64 * 1024).await;
    Ok(resp.status)
}

// ------------------------------------------------------------ Clearcut protobuf encoder

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn pb_tag(out: &mut Vec<u8>, field: u32, wire: u32) {
    pb_varint(out, ((field as u64) << 3) | (wire as u64));
}

fn pb_uint(out: &mut Vec<u8>, field: u32, val: u64) {
    pb_tag(out, field, 0);
    pb_varint(out, val);
}

fn pb_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    pb_tag(out, field, 2);
    pb_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn pb_str(out: &mut Vec<u8>, field: u32, s: &str) {
    pb_bytes(out, field, s.as_bytes());
}

fn pb_kv(name: &str, val: &str) -> Vec<u8> {
    let mut b = Vec::new();
    pb_str(&mut b, 1, name);
    pb_str(&mut b, 2, val);
    b
}

fn pb_event_header(meta: &SessionMeta) -> Vec<u8> {
    let mut b = Vec::new();
    pb_str(&mut b, 16, "antigravity");
    pb_str(&mut b, 17, upstream::CLI_VERSION);
    pb_str(&mut b, 18, upstream::OS_TYPE);
    pb_str(&mut b, 19, upstream::ARCH);
    pb_str(&mut b, 22, &meta.tier_id);
    pb_uint(&mut b, 24, 1);
    pb_str(&mut b, 25, &meta.region_code);
    pb_str(&mut b, 27, "cli");
    b
}

fn pb_client_info() -> Vec<u8> {
    let mut desktop = Vec::new();
    pb_str(&mut desktop, 3, upstream::OS_TYPE);
    pb_str(&mut desktop, 6, upstream::CLI_VERSION);
    pb_str(&mut desktop, 10, "antigravity-cli");
    let mut ci = Vec::new();
    pb_uint(&mut ci, 1, CLEARCUT_CLIENT_TYPE_DESKTOP);
    pb_bytes(&mut ci, 3, &desktop);
    ci
}

fn pb_log_event(now_ms: u64, source_ext: &[u8], event_code: u64) -> Vec<u8> {
    let mut ev = Vec::new();
    pb_uint(&mut ev, 1, now_ms);
    pb_bytes(&mut ev, 6, source_ext);
    pb_uint(&mut ev, 11, event_code);
    ev
}

fn pb_custom_event(meta: &SessionMeta, name: &str, kvs: &[(&str, &str)]) -> Vec<u8> {
    let mut inner = Vec::new();
    pb_str(&mut inner, 1, name);
    for (k, v) in kvs {
        let kv = pb_kv(k, v);
        pb_bytes(&mut inner, 2, &kv);
    }
    let mut ext = pb_event_header(meta);
    pb_bytes(&mut ext, 6, &inner);
    ext
}

/// Encode Clearcut `LogRequest` for startup burst (matches agy 1.6.0 `/log` #0).
pub fn encode_startup_log(meta: &SessionMeta, now_ms: u64) -> Vec<u8> {
    let mut req = Vec::new();
    pb_bytes(&mut req, 1, &pb_client_info());
    pb_uint(&mut req, 2, CLEARCUT_LOG_SOURCE_AGY);

    let ev1 = pb_custom_event(
        meta,
        "hub_store_load_succeeded",
        &[
            ("file_type", "app_state"),
            ("installation_id", &meta.installation_id),
            ("ideName", ""),
            ("ideVersion", ""),
            ("os", ""),
            ("machineId", ""),
            ("subclientType", ""),
            ("environmentType", ""),
            ("antigravity_ide_installation_id", ""),
        ],
    );
    pb_bytes(&mut req, 3, &pb_log_event(now_ms, &ev1, 5));

    let ev2 = pb_custom_event(
        meta,
        "startup_completed",
        &[
            ("installation_id", &meta.installation_id),
            ("ideVersion", upstream::CLI_VERSION),
            ("surface", "cli"),
        ],
    );
    pb_bytes(&mut req, 3, &pb_log_event(now_ms, &ev2, 5));

    pb_uint(&mut req, 4, now_ms);
    req
}

/// Encode Clearcut `LogRequest` after a `streamGenerateContent` turn (matches agy 1.6.0 `/log` #1).
pub fn encode_turn_log(meta: &SessionMeta, trajectory_id: &str, ttft_ms: u64, now_ms: u64) -> Vec<u8> {
    let mut req = Vec::new();
    pb_bytes(&mut req, 1, &pb_client_info());
    pb_uint(&mut req, 2, CLEARCUT_LOG_SOURCE_AGY);

    let ttft_s = ttft_ms.to_string();
    let ev_ttft = pb_custom_event(
        meta,
        "time_to_first_token",
        &[
            ("surface", "cli"),
            ("installation_id", &meta.installation_id),
            ("ttft_ms", &ttft_s),
        ],
    );
    pb_bytes(&mut req, 3, &pb_log_event(now_ms, &ev_ttft, 5));

    let exec_id = uuid::Uuid::new_v4().to_string();
    let now_us = now_ms.saturating_mul(1000);
    for (idx, check) in [
        (3u64, "chain_check"),
        (4u64, "message_continue_check"),
        (5u64, "terminal_step_check"),
        (6u64, "max_generator_invocations_check"),
        (7u64, "content_filter_check"),
        (8u64, "empty_output_continuation_check"),
    ] {
        let mut hook = Vec::new();
        pb_str(&mut hook, 1, "post_invocation");
        pb_str(&mut hook, 2, check);
        pb_str(&mut hook, 3, "builtin");
        pb_str(&mut hook, 4, "success");
        pb_uint(&mut hook, 5, 0);
        pb_uint(&mut hook, 6, now_us);
        pb_str(&mut hook, 7, trajectory_id);
        pb_str(&mut hook, 8, &exec_id);
        pb_uint(&mut hook, 9, idx);
        pb_uint(&mut hook, 10, 1);
        pb_uint(&mut hook, 11, u64::MAX);
        let mut ext = pb_event_header(meta);
        pb_bytes(&mut ext, 38, &hook);
        pb_bytes(&mut req, 3, &pb_log_event(now_ms, &ext, 37));
    }

    pb_uint(&mut req, 4, now_ms);
    req
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_track_derivation_logic() {
        let legacy_resp = json!({
            "currentTier": {"id": "free-tier"},
            "cloudaicompanionProject": "aicode-consumers",
            "paidTier": {"id": "g1-pro-tier"}
        });
        assert!(Lifecycle::load_code_assist_accepted(&legacy_resp));
        assert_eq!(
            Lifecycle::parse_load_code_assist(&legacy_resp),
            (Some("aicode-consumers".into()), Some("g1-pro-tier".into()))
        );

        let rejected_resp = json!({
            "allowedTiers": [],
            "ineligibleTiers": [{"reasonCode": "INELIGIBLE"}],
            "isWorkspaceUser": false
        });
        assert!(!Lifecycle::load_code_assist_accepted(&rejected_resp));

        let legacy_tok = Token {
            access_token: "a".into(),
            refresh_token: None,
            expiry: None,
            email: Some("old@gmail.com".into()),
            unified: None,
            auth_method: Some("consumer".into()),
        };
        assert_eq!(Lifecycle::initial_track_candidate(&legacy_tok), None);

        let unified_tok = Token {
            unified: Some(true),
            ..legacy_tok
        };
        assert_eq!(Lifecycle::initial_track_candidate(&unified_tok).as_deref(), Some("consumer"));
    }

    #[test]
    fn clearcut_protobuf_encodes_version_and_source() {
        let meta = SessionMeta {
            tier_id: "g1-pro-tier".into(),
            region_code: "TR".into(),
            installation_id: "11111111-1111-4111-8111-111111111111".into(),
            ..Default::default()
        };
        let b1 = encode_startup_log(&meta, 1797614592000);
        let s1 = String::from_utf8_lossy(&b1);
        assert!(s1.contains("antigravity-cli"));
        assert!(s1.contains(upstream::CLI_VERSION));
        assert!(s1.contains("hub_store_load_succeeded"));

        let b2 = encode_turn_log(&meta, "22222222-2222-4222-8222-222222222222", 420, 1797614597000);
        let s2 = String::from_utf8_lossy(&b2);
        assert!(s2.contains("time_to_first_token"));
        assert!(s2.contains("post_invocation"));
        assert!(s2.contains("22222222-2222-4222-8222-222222222222"));
    }
}
