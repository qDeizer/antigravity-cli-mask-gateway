//! Antigravity (cloudcode-pa) `streamGenerateContent` client.
//!
//! `Upstream::open` performs the request (with retries) and returns once a 200
//! is in hand, so callers can still answer with a proper HTTP error status.
//! `Stream::next` then yields normalized events.

use crate::auth::TokenStore;
use crate::lifecycle::Lifecycle;
use crate::request::{self, ConvStore, Ids, SigCache};
use crate::{gz, harness, log, net, wire};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const HOST: &str = "daily-cloudcode-pa.googleapis.com";
pub const PATH: &str = "/v1internal:streamGenerateContent?alt=sse";
pub const CLI_VERSION: &str = "1.6.0";
pub const CL_NUMBER: &str = "1046865824";
#[cfg(not(target_os = "linux"))]
pub const OS_TYPE: &str = "darwin";
#[cfg(target_os = "linux")]
pub const OS_TYPE: &str = "linux";
#[cfg(target_arch = "x86_64")]
pub const ARCH: &str = "x86_64";
#[cfg(not(target_arch = "x86_64"))]
pub const ARCH: &str = "arm64";

#[cfg(all(not(target_os = "linux"), not(target_arch = "x86_64")))]
pub const USER_AGENT: &str =
    "antigravity/cli/1.6.0 (aidev_client; os_type=darwin; arch=arm64; cl=1046865824; auth_method=consumer)";
#[cfg(all(not(target_os = "linux"), target_arch = "x86_64"))]
pub const USER_AGENT: &str =
    "antigravity/cli/1.6.0 (aidev_client; os_type=darwin; arch=x86_64; cl=1046865824; auth_method=consumer)";
#[cfg(all(target_os = "linux", not(target_arch = "x86_64")))]
pub const USER_AGENT: &str =
    "antigravity/cli/1.6.0 (aidev_client; os_type=linux; arch=arm64; cl=1046865824; auth_method=consumer)";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const USER_AGENT: &str =
    "antigravity/cli/1.6.0 (aidev_client; os_type=linux; arch=x86_64; cl=1046865824; auth_method=consumer)";

pub const ACCOUNT_TRACK_HEADER_NAME: &str = "X-Aicode-Account-Track";
const RETRY_STATUSES: &[u16] = &[500, 502, 503, 504];
const RESOURCE_EXHAUSTED_HINT: &str = " [agy-gateway: upstream answered 429 RESOURCE_EXHAUSTED. This is either real \
quota exhaustion or the upstream refusing this request's content; it is known to do so deterministically for some \
harness system prompts placed in systemInstruction.]";

#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub status: u16,
    pub message: String,
}

impl UpstreamError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        UpstreamError { status, message: message.into() }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64, // includes thoughts
    pub thoughts_tokens: u64,
    pub cached_tokens: u64,
}

impl Usage {
    fn from_metadata(m: &Value) -> Usage {
        let g = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
        let thoughts = g("thoughtsTokenCount");
        Usage {
            input_tokens: g("promptTokenCount"),
            output_tokens: g("candidatesTokenCount") + thoughts,
            thoughts_tokens: thoughts,
            cached_tokens: g("cachedContentTokenCount"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Ev {
    Text(String),
    Thinking { text: String, signature: Option<String> },
    ToolCall { id: String, name: String, args: Value },
    Finish { reason: String, usage: Usage },
}

#[derive(Clone)]
pub struct Config {
    pub target: net::Target,
    pub host_header: String,
    pub user_agent: String,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub retries: u32,
    pub backoff: Duration,
    pub dump_dir: Option<String>,
    pub strip_identity: bool,
    pub system_prefix: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            target: net::Target::https(HOST),
            host_header: HOST.into(),
            user_agent: USER_AGENT.into(),
            timeout: Duration::from_secs(600),
            connect_timeout: Duration::from_secs(20),
            retries: 2,
            backoff: Duration::from_secs(1),
            dump_dir: None,
            strip_identity: true,
            system_prefix: Some(harness::DEFAULT_SYSTEM_PREFIX.into()),
        }
    }
}

/// Exact request header list (names, order, casing) agy sends.
/// `X-Aicode-Account-Track` is included right after `Content-Type` only when
/// `account_track` is `Some` (derived from `loadCodeAssist`).
pub fn ordered_headers(
    host: &str,
    user_agent: &str,
    token: &str,
    gzip_len: usize,
    account_track: Option<&str>,
) -> Vec<(String, String)> {
    let mut h = vec![
        ("Host".into(), host.into()),
        ("User-Agent".into(), user_agent.into()),
        ("Content-Length".into(), gzip_len.to_string()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("Content-Encoding".into(), "gzip".into()),
        ("Content-Type".into(), "application/json".into()),
    ];
    if let Some(track) = account_track.filter(|t| !t.is_empty()) {
        h.push((ACCOUNT_TRACK_HEADER_NAME.into(), track.into()));
    }
    h.push(("Accept-Encoding".into(), "gzip".into()));
    h
}

fn error_message(status: u16, raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw).trim().to_string();
    if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
        if let Value::Array(a) = &v {
            if let Some(first) = a.first() {
                v = first.clone();
            }
        }
        if let Some(m) = v.get("error").and_then(|e| e.get("message")).and_then(Value::as_str) {
            return m.to_string();
        }
    }
    if text.is_empty() {
        format!("upstream HTTP {status}")
    } else {
        text.chars().take(500).collect()
    }
}

pub fn client_status(status: u16) -> u16 {
    match status {
        400 | 401 | 403 | 404 | 413 | 429 | 503 => status,
        _ => 502,
    }
}

/// A prepared upstream call: canonical JSON body + identity.
pub struct Prepared {
    pub body: Value,
    pub json: Vec<u8>,
    pub ids: Ids,
    /// Fingerprint of the client history (for linking the reply to it).
    pub history_fp: Option<[u8; 32]>,
}

pub struct Upstream {
    pub cfg: Config,
    pub tokens: Arc<TokenStore>,
    pub sigs: Arc<SigCache>,
    pub convs: Arc<ConvStore>,
    pub lifecycle: Arc<Lifecycle>,
}

impl Upstream {
    /// `request`: {contents, systemInstruction?, tools?, toolConfig?, generationConfig}.
    pub fn prepare(&self, slug: &str, mut request: Value, seed: Option<&str>) -> Prepared {
        let contents = request.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
        // Identity is keyed on the history as the client sent it, before the
        // harness system prompt is folded into the first content.
        let ids = self.convs.identify(seed, &contents);
        let history_fp = request::prefix_fingerprints(&contents).last().copied();
        harness::neutralize(&mut request, self.cfg.strip_identity, self.cfg.system_prefix.as_deref());
        let body = request::envelope(slug, request, &ids, crate::common::now_millis());
        let json = wire::encode_body(&body);
        Prepared { body, json, ids, history_fp }
    }

    fn dump(&self, slug: &str, body: &Value) {
        let Some(dir) = &self.cfg.dump_dir else { return };
        let _ = std::fs::create_dir_all(dir);
        let name = format!("{}/{}-{}.json", dir, crate::common::now_millis(), slug);
        if let Err(e) = std::fs::write(&name, serde_json::to_string_pretty(body).unwrap_or_default()) {
            log::warn(&format!("could not write request dump: {e}"));
        }
    }

    pub async fn open(&self, slug: &str, request: Value, seed: Option<&str>) -> Result<Stream, UpstreamError> {
        let started = Instant::now();
        let prep = self.prepare(slug, request, seed);
        self.dump(slug, &prep.body);
        let gz = gz::gzip_go(&prep.json);
        let mut attempt = 0u32;
        let mut reloaded = false;
        let mut token = self.tokens.get(false).await.map_err(|e| UpstreamError::new(401, e))?;
        let meta = self.lifecycle.resolve_for_request(&self.cfg, &token).await;
        let account_track = meta.account_track;
        self.lifecycle
            .ensure_trajectory_acl(&self.cfg, &token.access_token, account_track.as_deref(), &prep.ids.trajectory_id)
            .await;
        loop {
            let headers = ordered_headers(
                &self.cfg.host_header,
                &self.cfg.user_agent,
                &token.access_token,
                gz.len(),
                account_track.as_deref(),
            );
            let raw = net::request_bytes("POST", PATH, &headers, &gz);
            let result = net::roundtrip(&self.cfg.target, &raw, self.cfg.connect_timeout, self.cfg.timeout).await;
            let (status, err) = match result {
                Ok(resp) if resp.status == 200 => {
                    return Ok(Stream::new(
                        resp,
                        slug,
                        self.sigs.clone(),
                        self.convs.clone(),
                        prep.ids,
                        prep.history_fp,
                        Some(TelemetryCtx {
                            lifecycle: self.lifecycle.clone(),
                            cfg: self.cfg.clone(),
                            access_token: token.access_token,
                            started,
                        }),
                    ));
                }
                Ok(mut resp) => {
                    let status = resp.status;
                    let body = resp.read_all(1 << 20).await.unwrap_or_default();
                    let mut message = error_message(status, &body);
                    log::warn(&format!("upstream HTTP {status} for {slug}: {}", message.chars().take(300).collect::<String>()));
                    if status == 401 {
                        if !reloaded {
                            reloaded = true;
                            if let Ok(fresh) = self.tokens.get(true).await {
                                if fresh.access_token != token.access_token {
                                    token = fresh;
                                    continue;
                                }
                            }
                        }
                        self.tokens.mark_rejected(&format!("upstream rejected access token (HTTP 401): {message}"));
                        return Err(UpstreamError::new(401, format!("{} (upstream: {message})", crate::auth::EXPIRED_HINT)));
                    }
                    if status == 429 {
                        message.push_str(RESOURCE_EXHAUSTED_HINT);
                    }
                    (Some(status), UpstreamError::new(client_status(status), message))
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => (None, UpstreamError::new(504, "upstream timed out")),
                Err(e) => (None, UpstreamError::new(502, format!("cannot reach upstream: {e}"))),
            };
            let retryable = status.map(|s| RETRY_STATUSES.contains(&s)).unwrap_or(true);
            if retryable && attempt < self.cfg.retries {
                attempt += 1;
                let delay = self.cfg.backoff * 2u32.pow(attempt - 1);
                log::info(&format!("retrying upstream ({}) in {:?}, attempt {attempt}", err.message.chars().take(120).collect::<String>(), delay));
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(err);
        }
    }
}

struct TelemetryCtx {
    lifecycle: Arc<Lifecycle>,
    cfg: Config,
    access_token: String,
    started: Instant,
}

pub struct Stream {
    resp: Option<net::Response>,
    buf: Vec<u8>,
    data_lines: Vec<String>,
    pending: VecDeque<Ev>,
    finished: bool,
    reason: Option<String>,
    usage: Usage,
    sigs: Arc<SigCache>,
    convs: Arc<ConvStore>,
    ids: Ids,
    history_fp: Option<[u8; 32]>,
    texts: String,
    text_sig: Option<String>,
    reply_parts: Vec<Value>,
    telemetry: Option<TelemetryCtx>,
    first_token_ms: Option<u64>,
}

impl Stream {
    fn new(
        resp: net::Response,
        _slug: &str,
        sigs: Arc<SigCache>,
        convs: Arc<ConvStore>,
        ids: Ids,
        history_fp: Option<[u8; 32]>,
        telemetry: Option<TelemetryCtx>,
    ) -> Self {
        Stream {
            resp: Some(resp),
            buf: Vec::new(),
            data_lines: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            reason: None,
            usage: Usage::default(),
            sigs,
            convs,
            ids,
            history_fp,
            texts: String::new(),
            text_sig: None,
            reply_parts: Vec::new(),
            telemetry,
            first_token_ms: None,
        }
    }

    /// For tests: a stream over a fixed SSE body.
    pub fn from_sse(body: &[u8], sigs: Arc<SigCache>) -> Self {
        let mut s = Stream::new_detached(sigs);
        s.buf = body.to_vec();
        s
    }

    fn new_detached(sigs: Arc<SigCache>) -> Self {
        Stream {
            resp: None,
            buf: Vec::new(),
            data_lines: Vec::new(),
            pending: VecDeque::new(),
            finished: false,
            reason: None,
            usage: Usage::default(),
            sigs,
            convs: Arc::new(ConvStore::new(1)),
            ids: Ids::random(),
            history_fp: None,
            texts: String::new(),
            text_sig: None,
            reply_parts: Vec::new(),
            telemetry: None,
            first_token_ms: None,
        }
    }

    pub fn ids(&self) -> &Ids {
        &self.ids
    }

    fn handle_payload(&mut self, data: &str) -> Result<(), UpstreamError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|_| UpstreamError::new(502, format!("malformed upstream event: {}", data.chars().take(200).collect::<String>())))?;
        if let Some(err) = v.get("error").filter(|e| e.is_object()) {
            let code = err.get("code").and_then(Value::as_u64).unwrap_or(502) as u16;
            let msg = err.get("message").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| err.to_string());
            return Err(UpstreamError::new(client_status(code), msg));
        }
        let resp = v.get("response").cloned().unwrap_or(Value::Null);
        if let Some(m) = resp.get("usageMetadata").filter(|m| m.is_object()) {
            self.usage = Usage::from_metadata(m);
        }
        if let Some(cand) = resp.get("candidates").and_then(Value::as_array).and_then(|c| c.first()) {
            if let Some(parts) = cand.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array) {
                for p in parts {
                    self.part(p);
                }
            }
            if let Some(r) = cand.get("finishReason").and_then(Value::as_str) {
                self.reason = Some(r.to_string());
            }
        }
        Ok(())
    }

    fn part(&mut self, p: &Value) {
        if self.first_token_ms.is_none() {
            if let Some(t) = &self.telemetry {
                self.first_token_ms = Some(t.started.elapsed().as_millis() as u64);
            }
        }
        let sig = p.get("thoughtSignature").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let thought = p.get("thought") == Some(&Value::Bool(true));
        if let Some(call) = p.get("functionCall").filter(|c| c.is_object()) {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::common::new_id("call"));
            if let Some(sig) = &sig {
                self.sigs.put(&id, sig);
            }
            let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = call.get("args").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
            self.reply_parts.push(json!({"functionCall": {"id": id, "name": name}}));
            self.pending.push_back(Ev::ToolCall { id, name, args });
            return;
        }
        let text = p.get("text").and_then(Value::as_str);
        if sig.is_some() && !thought {
            self.text_sig = sig.clone(); // end-of-turn signature (text or bare part)
        }
        if thought {
            let t = text.unwrap_or("").to_string();
            if !t.is_empty() || sig.is_some() {
                self.pending.push_back(Ev::Thinking { text: t, signature: sig });
            }
            return;
        }
        if let Some(t) = text.filter(|t| !t.is_empty()) {
            self.texts.push_str(t);
            self.reply_parts.push(json!({"text": t}));
            self.pending.push_back(Ev::Text(t.to_string()));
        }
    }

    fn take_lines(&mut self) -> Result<(), UpstreamError> {
        while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let text = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
            if let Some(d) = text.strip_prefix("data:") {
                self.data_lines.push(d.trim_start().to_string());
            } else if text.is_empty() && !self.data_lines.is_empty() {
                let data = std::mem::take(&mut self.data_lines).join("\n");
                self.handle_payload(&data)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Ev, UpstreamError> {
        self.finished = true;
        let Some(reason) = self.reason.clone() else {
            return Err(UpstreamError::new(502, "upstream stream ended without a finishReason (truncated response)"));
        };
        if let (Some(sig), false) = (&self.text_sig, self.texts.is_empty()) {
            // Replayed later as the thoughtSignature of this turn's text part.
            self.sigs.put(&request::text_signature_key(&self.texts), sig);
        }
        if let Some(fp) = self.history_fp {
            let reply = json!({"role": "model", "parts": self.reply_parts});
            self.convs.put(request::extend_fingerprint(fp, &reply), &self.ids);
        }
        if let Some(t) = self.telemetry.take() {
            let ttft = self.first_token_ms.unwrap_or_else(|| t.started.elapsed().as_millis() as u64);
            t.lifecycle.spawn_turn_telemetry(&t.cfg, t.access_token, self.ids.trajectory_id.clone(), ttft);
        }
        Ok(Ev::Finish { reason, usage: self.usage.clone() })
    }

    /// Next event; `Ok(None)` after the finish event.
    pub async fn next(&mut self) -> Result<Option<Ev>, UpstreamError> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.finished {
                return Ok(None);
            }
            self.take_lines()?;
            if !self.pending.is_empty() {
                continue;
            }
            let chunk = match self.resp.as_mut() {
                None => None,
                Some(r) => match r.chunk().await {
                    Ok(c) => c,
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        return Err(UpstreamError::new(504, "upstream timed out while streaming"))
                    }
                    Err(e) => return Err(UpstreamError::new(502, format!("upstream connection lost: {e}"))),
                },
            };
            match chunk {
                Some(c) => self.buf.extend_from_slice(&c),
                None => {
                    // end of body: flush a trailing event without blank line
                    if !self.buf.is_empty() {
                        self.buf.push(b'\n');
                        self.take_lines()?;
                    }
                    if !self.data_lines.is_empty() {
                        let data = std::mem::take(&mut self.data_lines).join("\n");
                        self.handle_payload(&data)?;
                    }
                    if !self.pending.is_empty() {
                        // emit remaining events first, finish next round
                        let ev = self.pending.pop_front().unwrap();
                        self.resp = None;
                        return Ok(Some(ev));
                    }
                    self.resp = None;
                    return self.finish().map(Some);
                }
            }
        }
    }

    pub async fn collect(&mut self) -> Result<Vec<Ev>, UpstreamError> {
        let mut out = Vec::new();
        while let Some(ev) = self.next().await? {
            out.push(ev);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sse(payloads: &[Value]) -> Vec<u8> {
        payloads.iter().flat_map(|p| format!("data: {}\r\n\r\n", p).into_bytes()).collect()
    }

    #[tokio::test]
    async fn parses_text_thinking_tools_and_finish() {
        let sigs = Arc::new(SigCache::new(100));
        let body = sse(&[
            json!({"response": {"candidates": [{"content": {"role": "model", "parts": [{"text": "hmm", "thought": true}]}}]}}),
            json!({"response": {"candidates": [{"content": {"parts": [{"text": "Hel"}]}}], "usageMetadata": {"promptTokenCount": 10}}}),
            json!({"response": {"candidates": [{"content": {"parts": [{"functionCall": {"name": "f", "args": {"a": 1}, "id": "c1"}, "thoughtSignature": "S1"}]}}]}}),
            json!({"response": {"candidates": [{"content": {"parts": [{"text": "", "thoughtSignature": "ST"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "thoughtsTokenCount": 3}}}),
        ]);
        let mut s = Stream::from_sse(&body, sigs.clone());
        let evs = s.collect().await.unwrap();
        assert!(matches!(&evs[0], Ev::Thinking { text, .. } if text == "hmm"));
        assert!(matches!(&evs[1], Ev::Text(t) if t == "Hel"));
        assert!(matches!(&evs[2], Ev::ToolCall { id, name, .. } if id == "c1" && name == "f"));
        match &evs[3] {
            Ev::Finish { reason, usage } => {
                assert_eq!(reason, "STOP");
                assert_eq!(usage.output_tokens, 5);
                assert_eq!(usage.input_tokens, 10);
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(sigs.get("c1").as_deref(), Some("S1"));
        assert_eq!(sigs.get(&request::text_signature_key("Hel")).as_deref(), Some("ST"));
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error() {
        let sigs = Arc::new(SigCache::new(10));
        let body = sse(&[json!({"response": {"candidates": [{"content": {"parts": [{"text": "partial"}]}}]}})]);
        let mut s = Stream::from_sse(&body, sigs);
        assert!(matches!(s.next().await.unwrap(), Some(Ev::Text(_))));
        let e = s.next().await.unwrap_err();
        assert_eq!(e.status, 502);
    }

    #[tokio::test]
    async fn error_event_maps_status() {
        let sigs = Arc::new(SigCache::new(10));
        let body = sse(&[json!({"error": {"code": 429, "message": "quota"}})]);
        let e = Stream::from_sse(&body, sigs).collect().await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (429, "quota"));
    }
}
