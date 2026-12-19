//! Wire parity against captured antigravity-cli requests (1.5.32 fixture + 1.6.0 header rules).
//! The capture (`tests/fixtures/agy_flows.json.gz`) holds real account traffic and is not
//! published; without it fixture-based tests pass as skipped.
use agy_gateway::{request, upstream, wire};
use serde_json::Value;
use std::io::Read;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/agy_flows.json.gz");

fn have_fixture() -> bool {
    let ok = std::path::Path::new(FIXTURE).is_file();
    if !ok {
        eprintln!("skipped: private capture {FIXTURE} not present");
    }
    ok
}

fn flows() -> Vec<Value> {
    let f = std::fs::File::open(FIXTURE).unwrap();
    let mut s = String::new();
    flate2::read::GzDecoder::new(f).read_to_string(&mut s).unwrap();
    let v: Value = serde_json::from_str(&s).unwrap();
    v["flows"].as_array().unwrap().clone()
}

#[test]
fn encoder_reproduces_all_captured_bodies_byte_for_byte() {
    if !have_fixture() {
        return;
    }
    let fl = flows();
    assert_eq!(fl.len(), 25); // public sample: 25 flows
    for (i, f) in fl.iter().enumerate() {
        let raw = f["body"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let re = wire::encode_body(&parsed);
        assert!(re == raw.as_bytes(), "flow {i} differs");
        let gz = agy_gateway::gz::gzip_go(&re);
        assert_eq!(agy_gateway::gz::gunzip(&gz).unwrap(), re, "flow {i} gunzip mismatch");
        assert_eq!(request::hex(&gz[..10]), f["gzip_header_hex"].as_str().unwrap(), "flow {i} gzip header");
        // Go compress/gzip DefaultCompression output length (= upstream Content-Length).
        assert_eq!(gz.len() as u64, f["gzip_len"].as_u64().unwrap(), "flow {i} gzip_len");
    }
}

#[test]
fn headers_match_capture() {
    assert!(upstream::USER_AGENT.starts_with("antigravity/cli/1.6.0 "));
    assert!(upstream::USER_AGENT.contains("cl=1046865824"));
    if !have_fixture() {
        return;
    }
    let f = &flows()[0];
    // Legacy account (account_track = None): exact match to Mac capture (no X-Aicode-Account-Track).
    let got_legacy = upstream::ordered_headers(upstream::HOST, upstream::USER_AGENT, "T", 5, None);
    let exp_legacy = f["headers"].as_array().unwrap().clone();
    assert_eq!(got_legacy.len(), exp_legacy.len());
    for ((k, v), e) in got_legacy.iter().zip(&exp_legacy) {
        assert_eq!(k, e[0].as_str().unwrap());
        if k != "Authorization" && k != "Content-Length" && k != "User-Agent" {
            assert_eq!(v, e[1].as_str().unwrap());
        }
    }
    // Unified/new account (account_track = Some("consumer")): X-Aicode-Account-Track right after Content-Type.
    let got_unified = upstream::ordered_headers(upstream::HOST, upstream::USER_AGENT, "T", 5, Some("consumer"));
    let mut exp_unified = exp_legacy;
    let ct = exp_unified.iter().position(|e| e[0] == "Content-Type").unwrap();
    exp_unified.insert(ct + 1, serde_json::json!([upstream::ACCOUNT_TRACK_HEADER_NAME, "consumer"]));
    assert_eq!(got_unified.len(), exp_unified.len());
    for ((k, v), e) in got_unified.iter().zip(&exp_unified) {
        assert_eq!(k, e[0].as_str().unwrap());
        if k != "Authorization" && k != "Content-Length" && k != "User-Agent" {
            assert_eq!(v, e[1].as_str().unwrap());
        }
    }
    let gz = agy_gateway::gz::gzip_go(b"{}");
    assert_eq!(request::hex(&gz[..10]), f["gzip_header_hex"].as_str().unwrap());
}

#[test]
fn multi_turn_labels_and_generation_config_match_capture() {
    if !have_fixture() {
        return;
    }
    for (i, f) in flows().iter().enumerate() {
        let b: Value = serde_json::from_str(f["body"].as_str().unwrap()).unwrap();
        let r = &b["request"];
        let slug = b["model"].as_str().unwrap();
        let l = &r["labels"];
        let contents = r["contents"].as_array().unwrap();
        let (last, turns) = request::step_counts(contents);
        assert_eq!(l["last_step_index"].as_str().unwrap(), last.to_string(), "flow {i}");
        let traj = l["trajectory_id"].as_str().unwrap();
        assert_eq!(l["request_id"].as_str().unwrap(), format!("{traj}-{turns}"), "flow {i}");
        let rid = b["requestId"].as_str().unwrap();
        assert!(rid.ends_with(&format!("/{}", last + 1)), "flow {i}");
        assert_eq!(r["generationConfig"], request::generation_config(slug), "flow {i}");
        // our labels with the captured ids must equal the captured labels (minus subagent-only keys)
        let ids = request::Ids {
            cascade_id: l["cascade_id"].as_str().unwrap().into(),
            trajectory_id: traj.into(),
            session_id: r["sessionId"].as_str().unwrap().into(),
            step_base: 0,
            turn_base: 0,
        };
        let mine = request::labels(slug, &ids, last, turns);
        for (k, v) in mine.as_object().unwrap() {
            if k == "root_cascade_id" && l.get("parent_cascade_id").is_some() {
                continue; // subagents point at the parent cascade
            }
            assert_eq!(&l[k], v, "flow {i} label {k}");
        }
        // root_cascade_id differs only for subagents
        if l.get("parent_cascade_id").is_none() {
            assert_eq!(mine.as_object().unwrap().len(), l.as_object().unwrap().len() - l.as_object().unwrap().keys().filter(|k| ["inbound_edges","last_execution_id"].contains(&k.as_str())).count(), "flow {i}");
        }
        // full envelope rebuilt from the captured request reproduces the body bytes
        let mut req = r.clone();
        let o = req.as_object_mut().unwrap();
        o.shift_remove("labels");
        o.shift_remove("sessionId");
        if l.get("parent_cascade_id").is_none() && l.get("inbound_edges").is_none() {
            let ms: u128 = rid.split('/').nth(2).unwrap().parse().unwrap();
            let env = request::envelope(slug, req, &ids, ms);
            assert!(wire::encode_body(&env) == f["body"].as_str().unwrap().as_bytes(), "flow {i} envelope");
        }
    }
}
