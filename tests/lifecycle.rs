//! End-to-end loopback tests for agy 1.6.0 companion lifecycle:
//! startup burst order, conditional `X-Aicode-Account-Track`, per-trajectory
//! `writeTrajectoryAcls`, and HTTP/1.1 keep-alive connection reuse.

use agy_gateway::{auth, lifecycle, net, request, upstream};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, Debug)]
struct RecordedReq {
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn spawn_mock_cloudcode(
    require_track: bool,
) -> (u16, Arc<Mutex<Vec<RecordedReq>>>, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let accepts = Arc::new(AtomicUsize::new(0));
    let log_s = log.clone();
    let acc_s = accepts.clone();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            acc_s.fetch_add(1, Ordering::SeqCst);
            let log_c = log_s.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    // Read until \r\n\r\n
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.split("\r\n");
                    let req_line = lines.next().unwrap_or("");
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut headers = Vec::new();
                    let mut cl = 0usize;
                    for l in lines {
                        if let Some((k, v)) = l.split_once(':') {
                            let k = k.trim().to_string();
                            let v = v.trim().to_string();
                            if k.eq_ignore_ascii_case("content-length") {
                                cl = v.parse().unwrap_or(0);
                            }
                            headers.push((k, v));
                        }
                    }
                    let body_start = header_end + 4;
                    while buf.len() < body_start + cl {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body = buf[body_start..body_start + cl].to_vec();
                    buf.drain(..body_start + cl);
                    let has_track = headers
                        .iter()
                        .any(|(k, v)| k == "X-Aicode-Account-Track" && v == "consumer");
                    log_c.lock().unwrap().push(RecordedReq { path: path.clone(), headers, body });

                    let (status, ct, resp_body) = if path == "/v1internal:loadCodeAssist" {
                        if require_track && !has_track {
                            (
                                200,
                                "application/json",
                                json!({"allowedTiers": [], "ineligibleTiers": [{"reasonCode": "INELIGIBLE"}], "isWorkspaceUser": false})
                                    .to_string(),
                            )
                        } else {
                            (
                                200,
                                "application/json",
                                json!({
                                    "currentTier": {"id": "free-tier"},
                                    "paidTier": {"id": "g1-pro-tier"},
                                    "cloudaicompanionProject": "aicode-consumers",
                                    "isWorkspaceUser": false
                                })
                                .to_string(),
                            )
                        }
                    } else if path == "/v1internal:fetchUserInfo" {
                        (200, "application/json", json!({"userSettings": {}, "regionCode": "TR"}).to_string())
                    } else if path == "/v1internal:fetchAvailableModels" {
                        (
                            200,
                            "application/json",
                            json!({
                                "models": {
                                    "gemini-4-hydrogen-medium": {
                                        "displayName": "Gemini 4 Hydrogen (Medium)",
                                        "maxOutputTokens": 262144,
                                        "model": "MODEL_PLACEHOLDER_M526"
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/v1internal:streamGenerateContent") {
                        if require_track && !has_track {
                            (403, "application/json", json!({"error": {"message": "permission denied"}}).to_string())
                        } else {
                            let sse = format!(
                                "data: {}\r\n\r\n",
                                json!({
                                    "response": {
                                        "candidates": [{
                                            "content": {"role": "model", "parts": [{"text": "ok"}]},
                                            "finishReason": "STOP"
                                        }],
                                        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}
                                    }
                                })
                            );
                            (200, "text/event-stream", sse)
                        }
                    } else {
                        (200, "application/json", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, log, accepts, handle)
}

#[tokio::test]
async fn legacy_account_omits_account_track_and_calls_acl_once_per_trajectory() {
    let (port, log, accepts, srv) = spawn_mock_cloudcode(false).await;
    let mut cfg = upstream::Config::default();
    cfg.target = net::Target::parse(&format!("http://127.0.0.1:{port}"));
    cfg.host_header = format!("127.0.0.1:{port}");
    let up = upstream::Upstream {
        cfg,
        tokens: Arc::new(auth::TokenStore::new(auth::Source::Static("tok".into()), None)),
        sigs: Arc::new(request::SigCache::new(100)),
        convs: Arc::new(request::ConvStore::new(100)),
        lifecycle: Arc::new(lifecycle::Lifecycle::new()),
    };

    // Turn 1
    let req1 = json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}], "generationConfig": {"maxOutputTokens": 100}});
    let mut s1 = up.open("gemini-4-hydrogen-medium", req1, None).await.unwrap();
    let tid = s1.ids().trajectory_id.clone();
    let _ = s1.collect().await.unwrap();

    // Turn 2 (same conversation -> same trajectory -> no second writeTrajectoryAcls)
    let req2 = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "hello"}]},
            {"role": "model", "parts": [{"text": "ok"}]},
            {"role": "user", "parts": [{"text": "again"}]}
        ],
        "generationConfig": {"maxOutputTokens": 100}
    });
    let mut s2 = up.open("gemini-4-hydrogen-medium", req2, None).await.unwrap();
    assert_eq!(s2.ids().trajectory_id, tid);
    let _ = s2.collect().await.unwrap();

    let reqs = log.lock().unwrap().clone();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1internal:loadCodeAssist",
            "/v1internal:writeTrajectoryAcls",
            "/v1internal:streamGenerateContent?alt=sse",
            "/v1internal:streamGenerateContent?alt=sse",
        ]
    );
    // Legacy account: NONE of the requests carry X-Aicode-Account-Track
    for r in &reqs {
        assert!(
            !r.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-aicode-account-track")),
            "legacy account must not send X-Aicode-Account-Track on {}",
            r.path
        );
    }
    // writeTrajectoryAcls payload carries the exact trajectory_id
    let acl_body: Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert_eq!(acl_body["trajectoryId"], tid);
    // Keep-alive pool reused a single TCP connection for all 4 requests!
    assert_eq!(accepts.load(Ordering::SeqCst), 1, "all 4 sequential calls should reuse 1 TCP connection");
    srv.abort();
}

#[tokio::test]
async fn unified_account_derives_consumer_track_from_load_code_assist() {
    let (port, log, _accepts, srv) = spawn_mock_cloudcode(true).await;
    let mut cfg = upstream::Config::default();
    cfg.target = net::Target::parse(&format!("http://127.0.0.1:{port}"));
    cfg.host_header = format!("127.0.0.1:{port}");
    let up = upstream::Upstream {
        cfg,
        tokens: Arc::new(auth::TokenStore::new(auth::Source::Static("tok".into()), None)),
        sigs: Arc::new(request::SigCache::new(100)),
        convs: Arc::new(request::ConvStore::new(100)),
        lifecycle: Arc::new(lifecycle::Lifecycle::new()),
    };

    let req1 = json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}], "generationConfig": {"maxOutputTokens": 100}});
    let mut s1 = up.open("gemini-4-hydrogen-medium", req1, None).await.unwrap();
    let _ = s1.collect().await.unwrap();

    assert_eq!(up.lifecycle.account_track().as_deref(), Some("consumer"));
    let reqs = log.lock().unwrap().clone();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    // First loadCodeAssist (no header) -> rejected -> second loadCodeAssist (with consumer) -> accepted -> ACL -> stream
    assert_eq!(
        paths,
        [
            "/v1internal:loadCodeAssist",
            "/v1internal:loadCodeAssist",
            "/v1internal:writeTrajectoryAcls",
            "/v1internal:streamGenerateContent?alt=sse",
        ]
    );
    assert!(!reqs[0].headers.iter().any(|(k, _)| k == "X-Aicode-Account-Track"));
    assert!(reqs[1].headers.iter().any(|(k, v)| k == "X-Aicode-Account-Track" && v == "consumer"));
    assert!(reqs[2].headers.iter().any(|(k, v)| k == "X-Aicode-Account-Track" && v == "consumer"));
    assert!(reqs[3].headers.iter().any(|(k, v)| k == "X-Aicode-Account-Track" && v == "consumer"));
    srv.abort();
}

#[tokio::test]
async fn startup_burst_executes_companion_sequence() {
    let (port, log, _accepts, srv) = spawn_mock_cloudcode(false).await;
    let mut cfg = upstream::Config::default();
    cfg.target = net::Target::parse(&format!("http://127.0.0.1:{port}"));
    cfg.host_header = format!("127.0.0.1:{port}");
    let up = upstream::Upstream {
        cfg,
        tokens: Arc::new(auth::TokenStore::new(auth::Source::Static("tok".into()), None)),
        sigs: Arc::new(request::SigCache::new(100)),
        convs: Arc::new(request::ConvStore::new(100)),
        lifecycle: Arc::new(lifecycle::Lifecycle::new()),
    };
    agy_gateway::catalog::check(&up);
    // Wait until all 9 cloudcode startup calls complete
    for _ in 0..50 {
        if log.lock().unwrap().len() >= 9 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reqs = log.lock().unwrap().clone();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths[0], "/v1internal:loadCodeAssist");
    assert_eq!(paths[1], "/v1internal:fetchAdminControls");
    assert!(paths[2..5].contains(&"/v1internal:retrieveUserQuotaSummary"));
    assert!(paths[2..5].contains(&"/v1internal:fetchUserInfo"));
    assert!(paths[2..5].contains(&"/v1internal:fetchAvailableModels"));
    assert_eq!(paths[5], "/v1internal:loadCodeAssist");
    assert!(paths[6..8].contains(&"/v1internal:fetchUserInfo"));
    assert!(paths[6..8].contains(&"/v1internal:listExperiments"));
    assert_eq!(paths[8], "/v1internal:loadCodeAssist");
    assert_eq!(up.lifecycle.meta().region_code, "TR");
    assert_eq!(up.lifecycle.meta().tier_id, "g1-pro-tier");
    srv.abort();
}
