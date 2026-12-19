//! Live model catalog: agy's own `v1internal:fetchAvailableModels` call.
//!
//! In Antigravity CLI, `fetchAvailableModels` is called ONLY inside the
//! startup companion burst (`lifecycle::Lifecycle::spawn_startup_burst`),
//! never standalone on a timer or mid-conversation.

use crate::auth::TokenStore;
use crate::upstream::{self, Upstream};
use crate::{models, net, request};
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const PATH: &str = "/v1internal:fetchAvailableModels";
const MAX_BODY: usize = 16 << 20;

#[derive(Default)]
struct State {
    fetched: Option<Instant>,
    last_error: Option<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn record_fetched() {
    let mut st = state();
    st.fetched = Some(Instant::now());
    st.last_error = None;
}

pub fn record_error(err: String) {
    let mut st = state();
    st.last_error = Some(err);
}

/// Request body agy sends.
pub fn body() -> Vec<u8> {
    format!("{{\"project\":\"{}\"}}", request::PROJECT).into_bytes()
}

/// Header list (names, order, casing) agy sends on its uncompressed cloudcode
/// calls: the `streamGenerateContent` list without `Content-Encoding`.
pub fn ordered_headers(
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

/// Kick off the agy startup burst (which includes `fetchAvailableModels` once).
/// Never fires standalone periodic `fetchAvailableModels` refreshes.
pub fn check(up: &Upstream) {
    up.lifecycle.spawn_startup_burst(up.cfg.clone(), up.tokens.clone());
}

/// One `fetchAvailableModels` call; a 401 reloads the token once.
pub async fn fetch(
    cfg: &upstream::Config,
    tokens: &Arc<TokenStore>,
    account_track: Option<&str>,
) -> Result<models::Catalog, String> {
    let body = body();
    let mut token = tokens.get(false).await?;
    let mut reloaded = false;
    loop {
        let headers = ordered_headers(&cfg.host_header, &cfg.user_agent, &token.access_token, body.len(), account_track);
        let raw = net::request_bytes("POST", PATH, &headers, &body);
        let mut resp = net::roundtrip(&cfg.target, &raw, cfg.connect_timeout, Duration::from_secs(60))
            .await
            .map_err(|e| format!("cannot reach upstream: {e}"))?;
        let data = resp.read_all(MAX_BODY).await.map_err(|e| format!("read failed: {e}"))?;
        if resp.status == 401 && !reloaded {
            reloaded = true;
            if let Ok(fresh) = tokens.get(true).await {
                if fresh.access_token != token.access_token {
                    token = fresh;
                    continue;
                }
            }
        }
        if resp.status != 200 {
            return Err(format!("HTTP {}", resp.status));
        }
        let v: Value = serde_json::from_slice(&data).map_err(|e| format!("bad JSON: {e}"))?;
        return models::Catalog::from_available_models(&v).ok_or_else(|| "answer holds no usable model".to_string());
    }
}

/// Catalog state for /health.
pub fn status() -> Value {
    let cur = models::current();
    let st = state();
    json!({
        "live": cur.live,
        "models": cur.models.len(),
        "age_s": st.fetched.map(|t| t.elapsed().as_secs()),
        "last_error": st.last_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_matches_agy() {
        assert_eq!(body(), br#"{"project":"aicode-consumers"}"#);
        let without: Vec<String> = ordered_headers("h", "ua", "t", 30, None).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            without,
            ["Host", "User-Agent", "Content-Length", "Authorization", "Content-Type", "Accept-Encoding"]
        );
        let with_track: Vec<String> = ordered_headers("h", "ua", "t", 30, Some("consumer")).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            with_track,
            ["Host", "User-Agent", "Content-Length", "Authorization", "Content-Type", "X-Aicode-Account-Track", "Accept-Encoding"]
        );
    }
}
