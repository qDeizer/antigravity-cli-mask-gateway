//! HTTP front end: Anthropic / OpenAI Chat / OpenAI Responses + models/health.

use crate::upstream::{Ev, Upstream, UpstreamError};
use crate::{anthropic, catalog, log, models, openai_chat, responses};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::sync::mpsc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_BODY: usize = 64 * 1024 * 1024;

pub struct App {
    pub upstream: Upstream,
    pub resolver: models::Resolver,
}

/// Response body: a full buffer or a channel fed by the streaming task.
pub enum GwBody {
    Full(Option<Bytes>),
    Chan(mpsc::Receiver<Bytes>),
}

impl Body for GwBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            GwBody::Full(b) => Poll::Ready(b.take().map(|b| Ok(Frame::data(b)))),
            GwBody::Chan(rx) => rx.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b)))),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Proto {
    Anthropic,
    Chat,
    Responses,
}

impl Proto {
    fn error_body(self, status: u16, msg: &str) -> Value {
        match self {
            Proto::Anthropic => anthropic::error_body(status, msg),
            _ => openai_chat::error_body(status, msg),
        }
    }
}

enum Writer {
    A(anthropic::StreamWriter),
    C(openai_chat::StreamWriter),
    R(responses::StreamWriter),
}

impl Writer {
    fn start(&mut self) -> Vec<Bytes> {
        match self {
            Writer::A(w) => w.start(),
            Writer::C(w) => w.start(),
            Writer::R(w) => w.start(),
        }
    }
    fn feed(&mut self, ev: &Ev) -> Vec<Bytes> {
        match self {
            Writer::A(w) => w.feed(ev),
            Writer::C(w) => w.feed(ev),
            Writer::R(w) => w.feed(ev),
        }
    }
    fn error(&mut self, e: &UpstreamError) -> Vec<Bytes> {
        match self {
            Writer::A(w) => w.error(e),
            Writer::C(w) => w.error(e),
            Writer::R(w) => w.error(e),
        }
    }
}

fn json_response(status: u16, body: &Value, head: bool) -> Response<GwBody> {
    let data = Bytes::from(serde_json::to_vec(body).unwrap_or_default());
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header("Content-Type", "application/json")
        .header("Content-Length", data.len().to_string())
        .body(GwBody::Full(if head { None } else { Some(data) }))
        .unwrap()
}

fn route_of(path: &str) -> String {
    let p = path.split('?').next().unwrap_or("/");
    let p = p.trim_end_matches('/');
    if p.is_empty() { "/".into() } else { p.into() }
}

fn post_proto(route: &str) -> Option<Proto> {
    match route {
        "/v1/messages" | "/messages" => Some(Proto::Anthropic),
        "/v1/chat/completions" | "/chat/completions" => Some(Proto::Chat),
        "/v1/responses" | "/responses" => Some(Proto::Responses),
        _ => None,
    }
}

async fn read_body(req: Request<Incoming>) -> Result<Vec<u8>, (u16, String)> {
    let enc = req
        .headers()
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let limited = http_body_util::Limited::new(req.into_body(), MAX_BODY);
    let raw = limited.collect().await.map_err(|e| (413u16, format!("cannot read request body: {e}")))?.to_bytes();
    use std::io::Read;
    match enc.as_str() {
        "" | "identity" => Ok(raw.to_vec()),
        "gzip" | "x-gzip" => crate::gz::gunzip(&raw).map_err(|e| (400, format!("bad gzip body: {e}"))),
        "deflate" => {
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(&raw[..])
                .read_to_end(&mut out)
                .or_else(|_| {
                    out.clear();
                    flate2::read::DeflateDecoder::new(&raw[..]).read_to_end(&mut out)
                })
                .map_err(|e| (400, format!("bad deflate body: {e}")))?;
            Ok(out)
        }
        other => Err((415, format!("unsupported Content-Encoding: {other}"))),
    }
}

fn parse_payload(raw: &[u8]) -> Result<Value, (u16, String)> {
    let raw = if raw.iter().all(|b| b.is_ascii_whitespace()) { b"{}".as_slice() } else { raw };
    let v: Value = serde_json::from_slice(raw).map_err(|e| (400u16, format!("invalid JSON body: {e}")))?;
    if !v.is_object() {
        return Err((400, "request body must be a JSON object".into()));
    }
    Ok(v)
}

pub async fn handle(app: Arc<App>, req: Request<Incoming>) -> Result<Response<GwBody>, Infallible> {
    let route = route_of(req.uri().path());
    let method = req.method().clone();
    let resp = match method {
        Method::GET | Method::HEAD => get(&app, &route, method == Method::HEAD).await,
        Method::POST => post(app, &route, req).await,
        Method::OPTIONS => Response::builder()
            .status(204)
            .header("Allow", "GET, HEAD, POST, OPTIONS")
            .body(GwBody::Full(None))
            .unwrap(),
        _ => json_response(405, &openai_chat::error_body(405, "method not allowed"), false),
    };
    Ok(resp)
}

async fn get(app: &App, route: &str, head: bool) -> Response<GwBody> {
    match route {
        "/health" => {
            let tok = app.upstream.tokens.peek().await; // may clear a stale reauth state
            let left = tok.as_ref().and_then(|t| t.seconds_left());
            let auth = app.upstream.tokens.status();
            json_response(
                200,
                &json!({
                    "status": "ok",
                    "token_ok": !auth.reauth_required
                        && tok.as_ref().map(|t| !t.access_token.is_empty() && left.map(|l| l > 0.0).unwrap_or(true)).unwrap_or(false),
                    "token_source": app.upstream.tokens.describe(),
                    "token_refreshable": app.upstream.tokens.can_refresh().await,
                    "email": tok.as_ref().and_then(|t| t.email.clone()),
                    "token_expires_in": left.map(|l| l as i64),
                    "reauth_required": auth.reauth_required,
                    "token_error": auth.token_error,
                    "default_model": app.resolver.default,
                    "account_track": app.upstream.lifecycle.account_track(),
                    "model_catalog": catalog::status(),
                    "version": VERSION,
                }),
                head,
            )
        }
        "/v1/models" | "/models" => json_response(200, &models::catalog_json(), head),
        r if r.starts_with("/v1/models/") || r.starts_with("/models/") => {
            let id = r.rsplit('/').next().unwrap_or("");
            match models::model_json(id) {
                Some(m) => json_response(200, &m, head),
                None => json_response(404, &openai_chat::error_body(404, &format!("model '{id}' not found")), head),
            }
        }
        "/" => json_response(
            200,
            &json!({"service": "agy-gateway", "version": VERSION, "endpoints": [
                "/v1/messages", "/v1/messages/count_tokens", "/v1/chat/completions", "/v1/responses", "/v1/models", "/health"]}),
            head,
        ),
        _ => json_response(404, &openai_chat::error_body(404, &format!("no route for GET {route}")), head),
    }
}

async fn post(app: Arc<App>, route: &str, req: Request<Incoming>) -> Response<GwBody> {
    let error_proto = post_proto(route).unwrap_or(Proto::Anthropic);
    if post_proto(route).is_none() && !is_count_tokens(route) {
        let _ = read_body(req).await;
        return json_response(404, &openai_chat::error_body(404, &format!("no route for POST {route}")), false);
    }
    let payload = match read_body(req).await.and_then(|r| parse_payload(&r)) {
        Ok(p) => p,
        Err((st, msg)) => {
            log::warn(&format!("POST {route} -> {st} {msg}"));
            return json_response(st, &error_proto.error_body(st, &msg), false);
        }
    };
    handle_post_payload(app, route, payload).await
}

fn is_count_tokens(route: &str) -> bool {
    route == "/v1/messages/count_tokens" || route == "/messages/count_tokens"
}

/// GET/HEAD for servers that embed the gateway.
pub async fn handle_get(app: &App, route: &str, head: bool) -> Response<GwBody> {
    get(app, route, head).await
}

/// POST with an already-parsed JSON body, for servers that embed the gateway.
pub async fn handle_post_payload(app: Arc<App>, route: &str, payload: Value) -> Response<GwBody> {
    let started = Instant::now();
    if is_count_tokens(route) {
        let n = anthropic::count_tokens(&payload);
        log::info(&format!("POST {route} -> 200 est_tokens={n}"));
        return json_response(200, &json!({"input_tokens": n}), false);
    }
    let Some(proto) = post_proto(route) else {
        return json_response(404, &openai_chat::error_body(404, &format!("no route for POST {route}")), false);
    };
    generate(app, route, proto, payload, started).await
}

async fn generate(app: Arc<App>, route: &str, proto: Proto, payload: Value, started: Instant) -> Response<GwBody> {
    let requested = payload.get("model").and_then(Value::as_str).unwrap_or("").to_string();
    let effort = models::request_effort(&payload);
    let slug = app.resolver.resolve_with_effort(&requested, effort.as_deref());
    let stream = payload.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let tag = format!(
        "POST {route} model={}{}->{slug} stream={stream}",
        if requested.is_empty() { "-" } else { &requested },
        effort.as_deref().map(|e| format!(" effort={e}")).unwrap_or_default()
    );
    let sigs = app.upstream.sigs.clone();
    let (request, seed) = match proto {
        Proto::Anthropic => anthropic::prepare(&payload, &slug, &sigs),
        Proto::Chat => openai_chat::prepare(&payload, &slug, &sigs),
        Proto::Responses => responses::prepare(&payload, &slug, &sigs),
    };
    let echo = if requested.is_empty() { slug.clone() } else { requested.clone() };
    let custom: HashSet<String> = if proto == Proto::Responses { responses::custom_tool_names(&payload) } else { HashSet::new() };

    let mut up = match app.upstream.open(&slug, request, seed.as_deref()).await {
        Ok(s) => s,
        Err(e) => {
            log::warn(&format!("{tag} -> {} {} ({:.2}s)", e.status, e.message.chars().take(300).collect::<String>(), started.elapsed().as_secs_f64()));
            return json_response(e.status, &proto.error_body(e.status, &e.message), false);
        }
    };

    if !stream {
        let events = match up.collect().await {
            Ok(e) => e,
            Err(e) => {
                log::warn(&format!("{tag} -> {} {} ({:.2}s)", e.status, e.message.chars().take(300).collect::<String>(), started.elapsed().as_secs_f64()));
                return json_response(e.status, &proto.error_body(e.status, &e.message), false);
            }
        };
        log_done(&tag, events.last(), started);
        let body = match proto {
            Proto::Anthropic => anthropic::collect(&events, &echo),
            Proto::Chat => openai_chat::collect(&events, &echo),
            Proto::Responses => responses::collect(&events, &echo, &custom),
        };
        return json_response(200, &body, false);
    }

    let mut writer = match proto {
        Proto::Anthropic => Writer::A(anthropic::StreamWriter::new(&echo)),
        Proto::Chat => {
            let usage = payload.get("stream_options").and_then(|o| o.get("include_usage")).and_then(Value::as_bool).unwrap_or(false);
            Writer::C(openai_chat::StreamWriter::new(&echo, usage))
        }
        Proto::Responses => Writer::R(responses::StreamWriter::new(&echo, custom)),
    };
    let (tx, rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let send = |chunks: Vec<Bytes>| {
            let tx = tx.clone();
            async move {
                for c in chunks {
                    if tx.send(c).await.is_err() {
                        return false;
                    }
                }
                true
            }
        };
        if !send(writer.start()).await {
            return;
        }
        let mut last: Option<Ev> = None;
        loop {
            match up.next().await {
                Ok(Some(ev)) => {
                    let ok = send(writer.feed(&ev)).await;
                    last = Some(ev);
                    if !ok {
                        log::info(&format!("{tag} -> client disconnected ({:.2}s)", started.elapsed().as_secs_f64()));
                        return; // dropping `up` closes the upstream connection
                    }
                }
                Ok(None) => {
                    log_done(&tag, last.as_ref(), started);
                    return;
                }
                Err(e) => {
                    log::warn(&format!("{tag} -> stream error {} {} ({:.2}s)", e.status, e.message.chars().take(300).collect::<String>(), started.elapsed().as_secs_f64()));
                    let _ = send(writer.error(&e)).await;
                    return;
                }
            }
        }
    });
    Response::builder()
        .status(200)
        .header("Content-Type", "text/event-stream; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(GwBody::Chan(rx))
        .unwrap()
}

fn log_done(tag: &str, last: Option<&Ev>, started: Instant) {
    if let Some(Ev::Finish { reason, usage }) = last {
        log::info(&format!(
            "{tag} -> 200 finish={reason} in={} out={} ({:.2}s)",
            usage.input_tokens,
            usage.output_tokens,
            started.elapsed().as_secs_f64()
        ));
    } else {
        log::info(&format!("{tag} -> 200 ({:.2}s)", started.elapsed().as_secs_f64()));
    }
}

/// Accept loop.
pub async fn serve(listener: tokio::net::TcpListener, app: Arc<App>) {
    loop {
        let (sock, _) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                log::warn(&format!("accept failed: {e}"));
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        sock.set_nodelay(true).ok();
        let app = app.clone();
        tokio::spawn(async move {
            let io = hyper_util::rt::TokioIo::new(sock);
            let svc = hyper::service::service_fn(move |req| handle(app.clone(), req));
            let _ = hyper::server::conn::http1::Builder::new().keep_alive(true).serve_connection(io, svc).await;
        });
    }
}
