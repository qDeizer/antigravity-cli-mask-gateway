//! Linux path: expired token file + refresh_token -> OAuth refresh -> file rewritten.
use agy_gateway::{auth, net};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn refreshes_expired_file_token_and_writes_back() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = s.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let body = r#"{"access_token":"ya29.NEW","expires_in":3599,"token_type":"Bearer"}"#;
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
        s.write_all(resp.as_bytes()).await.unwrap();
        req
    });
    let dir = std::env::temp_dir().join(format!("agygw-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token.json");
    std::fs::write(&path, r#"{"token":{"access_token":"ya29.OLD","refresh_token":"1//R","expiry":"2001-01-01T00:00:00Z"},
        "id_token_email":"u@example.com","client_id":"CID","client_secret":"CSEC"}"#).unwrap();
    let store = auth::TokenStore::new(auth::Source::File(path.clone()), None)
        .with_endpoint(net::Target::parse(&format!("http://127.0.0.1:{port}")));
    let t = store.get(false).await.unwrap();
    assert_eq!(t.access_token, "ya29.NEW");
    assert!(t.seconds_left().unwrap() > 3000.0);
    let req = server.await.unwrap();
    assert!(req.starts_with("POST /token HTTP/1.1\r\n"));
    assert!(req.contains("grant_type=refresh_token") && req.contains("refresh_token=1%2F%2FR") && req.contains("client_id=CID"));
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["token"]["access_token"], "ya29.NEW");
    assert_eq!(saved["token"]["refresh_token"], "1//R");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // cached now: no second network call
    assert_eq!(store.get(false).await.unwrap().access_token, "ya29.NEW");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn expired_without_client_credentials_gives_clear_error() {
    let dir = std::env::temp_dir().join(format!("agygw-test2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token.json");
    std::fs::write(&path, r#"{"access_token":"a","expiry":"2001-01-01T00:00:00Z"}"#).unwrap();
    let store = auth::TokenStore::new(auth::Source::File(path), None);
    let e = store.get(false).await.unwrap_err();
    assert!(e.contains("expired"), "{e}");
    std::fs::remove_dir_all(&dir).ok();
}

/// One-shot fake OAuth server answering with `status` + `body`.
async fn fake_oauth(status: &'static str, body: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let _ = s.read(&mut buf).await.unwrap();
        let resp = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
        s.write_all(resp.as_bytes()).await.unwrap();
    });
    (port, h)
}

#[tokio::test]
async fn invalid_grant_sets_reauth_required_and_success_clears_it() {
    let dir = std::env::temp_dir().join(format!("agygw-test3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token.json");
    std::fs::write(&path, r#"{"access_token":"ya29.OLD","refresh_token":"1//R","expiry":"2001-01-01T00:00:00Z",
        "client_id":"CID","client_secret":"CSEC"}"#).unwrap();

    let (port, h) = fake_oauth("400 Bad Request", r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#).await;
    let store = auth::TokenStore::new(auth::Source::File(path.clone()), None)
        .with_endpoint(net::Target::parse(&format!("http://127.0.0.1:{port}")));
    assert!(!store.status().reauth_required && store.status().token_error.is_none());
    let e = store.get(false).await.unwrap_err();
    h.await.unwrap();
    assert!(e.contains("re-login required"), "{e}");
    assert!(e.contains("agy login") && e.contains("agy-gateway export-token") && e.contains("token.json"), "{e}");
    assert!(e.contains("invalid_grant"), "{e}");
    let st = store.status();
    assert!(st.reauth_required);
    let te = st.token_error.unwrap();
    assert!(te.contains("invalid_grant") && te.contains("HTTP 400"), "{te}");
    assert!(!te.contains("agy login"), "token_error should be the short reason: {te}");

    // user re-logs in and re-exports: a fresh token file appears -> state cleared
    std::fs::write(&path, r#"{"access_token":"ya29.NEW","refresh_token":"1//R2","expiry":"2999-01-01T00:00:00Z"}"#).unwrap();
    assert_eq!(store.get(false).await.unwrap().access_token, "ya29.NEW");
    let st = store.status();
    assert!(!st.reauth_required && st.token_error.is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn transient_refresh_failure_is_not_reauth() {
    let dir = std::env::temp_dir().join(format!("agygw-test4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token.json");
    std::fs::write(&path, r#"{"access_token":"a","refresh_token":"1//R","expiry":"2001-01-01T00:00:00Z",
        "client_id":"CID","client_secret":"CSEC"}"#).unwrap();
    let (port, h) = fake_oauth("503 Service Unavailable", r#"{"error":"backend_error"}"#).await;
    let store = auth::TokenStore::new(auth::Source::File(path), None)
        .with_endpoint(net::Target::parse(&format!("http://127.0.0.1:{port}")));
    let e = store.get(false).await.unwrap_err();
    h.await.unwrap();
    assert!(e.contains("retry shortly") && e.contains("agy login"), "{e}");
    let st = store.status();
    assert!(!st.reauth_required);
    assert!(st.token_error.unwrap().contains("HTTP 503"));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn missing_refresh_token_requires_reauth() {
    let dir = std::env::temp_dir().join(format!("agygw-test5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token.json");
    std::fs::write(&path, r#"{"access_token":"a","expiry":"2001-01-01T00:00:00Z"}"#).unwrap();
    let store = auth::TokenStore::new(auth::Source::File(path), None);
    let e = store.get(false).await.unwrap_err();
    assert!(e.contains("agy login") && e.contains("no refresh_token"), "{e}");
    assert!(store.status().reauth_required);
    std::fs::remove_dir_all(&dir).ok();
}
