//! Minimal HTTP/1.1 client with exact-wire request writing (header order and
//! casing preserved, nothing auto-injected), keep-alive connection pooling,
//! and a pluggable TLS [`Connector`] (kapi installs its Go `crypto/tls`
//! OpenSSL profile; standalone agy-gateway falls back to rustls).

use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub type ConnectFuture<'a> = Pin<Box<dyn Future<Output = std::io::Result<Box<dyn Io>>> + Send + 'a>>;

/// Opens a TCP or TLS transport to `host:port`.
pub trait Connector: Send + Sync {
    fn connect<'a>(&'a self, host: &'a str, port: u16, tls: bool, timeout: Duration) -> ConnectFuture<'a>;
}

/// Built-in fallback connector (rustls + in-memory session resumption) used when
/// no external connector (such as kapi's Go-TLS OpenSSL connector) is installed.
pub struct RustlsConnector;

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        cfg.resumption = rustls::client::Resumption::in_memory_sessions(256);
        Arc::new(cfg)
    })
    .clone()
}

impl Connector for RustlsConnector {
    fn connect<'a>(&'a self, host: &'a str, port: u16, tls: bool, timeout: Duration) -> ConnectFuture<'a> {
        Box::pin(async move {
            let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"))??;
            tcp.set_nodelay(true).ok();
            if !tls {
                return Ok(Box::new(tcp) as Box<dyn Io>);
            }
            let name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
            let conn = tokio_rustls::TlsConnector::from(tls_config());
            let tls_stream = tokio::time::timeout(timeout, conn.connect(name, tcp))
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
            Ok(Box::new(tls_stream) as Box<dyn Io>)
        })
    }
}

static DEFAULT_CONNECTOR: LazyLock<RwLock<Arc<dyn Connector>>> =
    LazyLock::new(|| RwLock::new(Arc::new(RustlsConnector)));

/// Install a custom TLS/TCP connector (e.g. kapi's Go `crypto/tls` OpenSSL
/// profile) for all subsequent agy-gateway connections. Clears idle pooled
/// connections so future requests use the new connector.
pub fn set_default_connector(connector: Arc<dyn Connector>) {
    if let Ok(mut g) = DEFAULT_CONNECTOR.write() {
        *g = connector;
    }
    default_pool().clear();
}

fn active_connector() -> Arc<dyn Connector> {
    DEFAULT_CONNECTOR.read().map(|g| g.clone()).unwrap_or_else(|e| e.into_inner().clone())
}

/// Where to connect. `tls = false` is only used by tests (loopback capture).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

impl Target {
    pub fn https(host: &str) -> Self {
        Target { host: host.to_string(), port: 443, tls: true }
    }

    /// Accepts "host", "host:port", "http://host:port", "https://host".
    pub fn parse(s: &str) -> Self {
        let (tls, rest) = if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else {
            (true, s)
        };
        let rest = rest.trim_end_matches('/');
        let authority = rest.split('/').next().unwrap_or("");
        match authority.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => Target { host: h.into(), port: p.parse().unwrap(), tls },
            _ => Target { host: authority.into(), port: if tls { 443 } else { 80 }, tls },
        }
    }
}

pub async fn connect(t: &Target, timeout: Duration) -> std::io::Result<Box<dyn Io>> {
    active_connector().connect(&t.host, t.port, t.tls, timeout).await
}

struct Idle {
    io: Box<dyn Io>,
    since: Instant,
}

/// HTTP/1.1 keep-alive connection pool (Go `http.DefaultTransport` defaults:
/// 90s idle expiry, reuse per host, single retry on stale pooled socket).
pub struct Pool {
    idle: Mutex<HashMap<Target, Vec<Idle>>>,
    keepalive_expiry: Duration,
    max_idle_per_host: usize,
}

impl Pool {
    pub fn new(keepalive_expiry: Duration, max_idle_per_host: usize) -> Arc<Self> {
        Arc::new(Pool {
            idle: Mutex::new(HashMap::new()),
            keepalive_expiry,
            max_idle_per_host,
        })
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.idle.lock() {
            g.clear();
        }
    }

    pub fn idle_count(&self, t: &Target) -> usize {
        self.idle
            .lock()
            .ok()
            .and_then(|g| g.get(t).map(|v| v.iter().filter(|c| c.since.elapsed() < self.keepalive_expiry).count()))
            .unwrap_or(0)
    }

    fn take_idle(&self, t: &Target) -> Option<Box<dyn Io>> {
        let mut map = self.idle.lock().ok()?;
        let list = map.get_mut(t)?;
        while let Some(c) = list.pop() {
            if c.since.elapsed() < self.keepalive_expiry {
                return Some(c.io);
            }
        }
        None
    }

    fn put_idle(&self, t: Target, io: Box<dyn Io>) {
        if let Ok(mut map) = self.idle.lock() {
            let list = map.entry(t).or_default();
            list.retain(|c| c.since.elapsed() < self.keepalive_expiry);
            if list.len() < self.max_idle_per_host {
                list.push(Idle { io, since: Instant::now() });
            }
        }
    }

    pub async fn roundtrip(
        self: &Arc<Self>,
        t: &Target,
        raw: &[u8],
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> std::io::Result<Response> {
        if let Some(io) = self.take_idle(t) {
            if let Ok(resp) = self.exchange(t, io, raw, read_timeout).await {
                return Ok(resp);
            }
        }
        let io = connect(t, connect_timeout).await?;
        self.exchange(t, io, raw, read_timeout).await
    }

    async fn exchange(
        self: &Arc<Self>,
        t: &Target,
        mut io: Box<dyn Io>,
        raw: &[u8],
        read_timeout: Duration,
    ) -> std::io::Result<Response> {
        io.write_all(raw).await?;
        io.flush().await?;
        let mut resp = Response {
            status: 0,
            headers: Vec::new(),
            io: Some(io),
            buf: Vec::new(),
            mode: BodyMode::Close,
            eof: false,
            gzip: None,
            read_timeout,
            reuse: None,
        };
        resp.read_head().await?;
        let keep = !resp.header("connection").map(|v| v.eq_ignore_ascii_case("close")).unwrap_or(false)
            && !matches!(resp.mode, BodyMode::Close);
        if keep {
            resp.reuse = Some((self.clone(), t.clone()));
            if matches!(resp.mode, BodyMode::Length(0)) {
                resp.finished();
            }
        }
        Ok(resp)
    }
}

pub fn default_pool() -> &'static Arc<Pool> {
    static POOL: LazyLock<Arc<Pool>> = LazyLock::new(|| Pool::new(Duration::from_secs(90), 16));
    &POOL
}

/// Serialize request head + body exactly as given.
pub fn request_bytes(method: &str, path: &str, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 512);
    out.extend_from_slice(format!("{method} {path} HTTP/1.1\r\n").as_bytes());
    for (k, v) in headers {
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

enum BodyMode {
    Length(u64),
    Chunked { remaining: u64, done: bool },
    Close,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    io: Option<Box<dyn Io>>,
    buf: Vec<u8>,
    mode: BodyMode,
    eof: bool,
    gzip: Option<flate2::write::GzDecoder<Vec<u8>>>,
    read_timeout: Duration,
    reuse: Option<(Arc<Pool>, Target)>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    async fn fill(&mut self) -> std::io::Result<bool> {
        let Some(io) = self.io.as_mut() else { return Ok(false) };
        let mut tmp = [0u8; 16384];
        let n = tokio::time::timeout(self.read_timeout, io.read(&mut tmp))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream read timed out"))??;
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(true)
    }

    async fn line(&mut self) -> std::io::Result<Vec<u8>> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let l = self.buf[..i].to_vec();
                self.buf.drain(..i + 2);
                return Ok(l);
            }
            if !self.fill().await? {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "connection closed"));
            }
        }
    }

    async fn read_head(&mut self) -> std::io::Result<()> {
        loop {
            let status_line = self.line().await?;
            let sl = String::from_utf8_lossy(&status_line).to_string();
            let mut it = sl.split_whitespace();
            let _ver = it.next();
            self.status = it
                .next()
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad status line: {sl}")))?;
            self.headers.clear();
            loop {
                let l = self.line().await?;
                if l.is_empty() {
                    break;
                }
                let s = String::from_utf8_lossy(&l).to_string();
                if let Some((k, v)) = s.split_once(':') {
                    self.headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            if self.status != 100 {
                break;
            }
        }
        let chunked = self.header("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false);
        self.mode = if chunked {
            BodyMode::Chunked { remaining: 0, done: false }
        } else if let Some(n) = self.header("content-length").and_then(|v| v.parse::<u64>().ok()) {
            BodyMode::Length(n)
        } else if self.status == 204 || self.status == 304 {
            BodyMode::Length(0)
        } else {
            BodyMode::Close
        };
        if self.header("content-encoding").map(|v| v.to_ascii_lowercase().contains("gzip")).unwrap_or(false) {
            self.gzip = Some(flate2::write::GzDecoder::new(Vec::new()));
        }
        Ok(())
    }

    fn finished(&mut self) {
        self.eof = true;
        if let (Some((pool, t)), Some(io)) = (self.reuse.take(), self.io.take()) {
            if self.buf.is_empty() {
                pool.put_idle(t, io);
            }
        }
    }

    /// Next raw (still possibly gzip-compressed) body chunk; None at end.
    async fn raw_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if self.eof {
            return Ok(None);
        }
        match self.mode {
            BodyMode::Length(0) => {
                self.finished();
                Ok(None)
            }
            BodyMode::Length(left) => {
                if self.buf.is_empty() && !self.fill().await? {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "body truncated"));
                }
                let take = (left as usize).min(self.buf.len());
                let out: Vec<u8> = self.buf.drain(..take).collect();
                let next_left = left - take as u64;
                self.mode = BodyMode::Length(next_left);
                if next_left == 0 {
                    self.finished();
                }
                Ok(Some(out))
            }
            BodyMode::Close => {
                if self.buf.is_empty() && !self.fill().await? {
                    self.eof = true;
                    return Ok(None);
                }
                Ok(Some(std::mem::take(&mut self.buf)))
            }
            BodyMode::Chunked { remaining, done } => {
                if done {
                    self.finished();
                    return Ok(None);
                }
                if remaining == 0 {
                    let l = self.line().await?;
                    let s = String::from_utf8_lossy(&l);
                    let size_s = s.split(';').next().unwrap_or("").trim().to_string();
                    let size = u64::from_str_radix(&size_s, 16)
                        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
                    if size == 0 {
                        // trailers
                        loop {
                            let t = self.line().await?;
                            if t.is_empty() {
                                break;
                            }
                        }
                        self.mode = BodyMode::Chunked { remaining: 0, done: true };
                        self.finished();
                        return Ok(None);
                    }
                    self.mode = BodyMode::Chunked { remaining: size, done: false };
                    return Ok(Some(Vec::new()));
                }
                if self.buf.is_empty() && !self.fill().await? {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunk truncated"));
                }
                let take = (remaining as usize).min(self.buf.len());
                let out: Vec<u8> = self.buf.drain(..take).collect();
                let left = remaining - take as u64;
                if left == 0 {
                    // consume CRLF after chunk data
                    while self.buf.len() < 2 {
                        if !self.fill().await? {
                            break;
                        }
                    }
                    if self.buf.starts_with(b"\r\n") {
                        self.buf.drain(..2);
                    }
                }
                self.mode = BodyMode::Chunked { remaining: left, done: false };
                Ok(Some(out))
            }
        }
    }

    /// Next decoded body chunk; None at end of body.
    pub async fn chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            let Some(raw) = self.raw_chunk().await? else {
                if let Some(gz) = self.gzip.take() {
                    let rest = gz.finish()?;
                    if !rest.is_empty() {
                        return Ok(Some(rest));
                    }
                }
                return Ok(None);
            };
            if raw.is_empty() {
                continue;
            }
            match self.gzip.as_mut() {
                None => return Ok(Some(raw)),
                Some(gz) => {
                    gz.write_all(&raw)?;
                    gz.flush()?;
                    let out = std::mem::take(gz.get_mut());
                    if !out.is_empty() {
                        return Ok(Some(out));
                    }
                }
            }
        }
    }

    pub async fn read_all(&mut self, limit: usize) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(c) = self.chunk().await? {
            out.extend_from_slice(&c);
            if out.len() > limit {
                break;
            }
        }
        Ok(out)
    }
}

/// Send `raw` (a full request) using the keep-alive pool and parse the response head.
pub async fn roundtrip(
    t: &Target,
    raw: &[u8],
    connect_timeout: Duration,
    read_timeout: Duration,
) -> std::io::Result<Response> {
    default_pool().roundtrip(t, raw, connect_timeout, read_timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn pool_reuses_keepalive_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut s, _)) = listener.accept().await else { break };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                loop {
                    let mut buf = [0u8; 4096];
                    let n = match s.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                        if s.write_all(resp).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let pool = Pool::new(Duration::from_secs(30), 4);
        let t = Target::parse(&format!("http://127.0.0.1:{port}"));
        let req = request_bytes("GET", "/a", &[("Host".into(), "127.0.0.1".into())], b"");
        let mut r1 = pool.roundtrip(&t, &req, Duration::from_secs(5), Duration::from_secs(5)).await.unwrap();
        assert_eq!(r1.read_all(1024).await.unwrap(), b"ok");
        assert_eq!(pool.idle_count(&t), 1);
        let mut r2 = pool.roundtrip(&t, &req, Duration::from_secs(5), Duration::from_secs(5)).await.unwrap();
        assert_eq!(r2.read_all(1024).await.unwrap(), b"ok");
        assert_eq!(accepts.load(Ordering::SeqCst), 1, "second request must reuse TCP connection");
        srv.abort();
    }
}
