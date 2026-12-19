//! Building the upstream request: `contents`, conversation identity
//! (cascade / trajectory / sessionId evolution), `labels` and the envelope.

use crate::{models, wire};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

pub const PROJECT: &str = "aicode-consumers";
/// Documented Gemini escape hatch for histories that lack signatures.
pub const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

// ------------------------------------------------------------ signature cache

/// tool-call-id / text-hash -> Gemini thoughtSignature (bounded, in memory).
pub struct SigCache {
    inner: Mutex<(HashMap<String, String>, VecDeque<String>)>,
    limit: usize,
}

impl SigCache {
    pub fn new(limit: usize) -> Self {
        SigCache { inner: Mutex::new((HashMap::new(), VecDeque::new())), limit }
    }
    pub fn put(&self, key: &str, sig: &str) {
        if key.is_empty() || sig.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        if g.0.insert(key.to_string(), sig.to_string()).is_none() {
            g.1.push_back(key.to_string());
        }
        while g.1.len() > self.limit {
            if let Some(old) = g.1.pop_front() {
                g.0.remove(&old);
            }
        }
    }
    pub fn get(&self, key: &str) -> Option<String> {
        if key.is_empty() {
            return None;
        }
        self.inner.lock().unwrap().0.get(key).cloned()
    }
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn text_signature_key(text: &str) -> String {
    format!("text:{}", hex(&Sha256::digest(text.as_bytes())))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

// ------------------------------------------------------------ contents builder

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    User,
    Model,
    FResp,
}

/// Builds the upstream `contents` list from any client history. Groups
/// consecutive parts of the same kind into one content (parallel calls and
/// responses stay together) and re-attaches cached thoughtSignatures.
pub struct Contents<'a> {
    slug: String,
    sigs: &'a SigCache,
    items: Vec<(Kind, Value)>,
    call_names: HashMap<String, String>,
}

impl<'a> Contents<'a> {
    pub fn new(slug: &str, sigs: &'a SigCache) -> Self {
        Contents { slug: slug.to_string(), sigs, items: Vec::new(), call_names: HashMap::new() }
    }

    fn append(&mut self, kind: Kind, role: &str, part: Value) {
        if let Some((k, c)) = self.items.last_mut() {
            if *k == kind {
                c["parts"].as_array_mut().unwrap().push(part);
                return;
            }
        }
        self.items.push((kind, json!({"role": role, "parts": [part]})));
    }

    pub fn user_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.append(Kind::User, "user", json!({"text": text}));
        }
    }

    pub fn user_inline(&mut self, mime: &str, data: &str) {
        self.append(Kind::User, "user", json!({"inlineData": {"mimeType": mime, "data": data}}));
    }

    pub fn model_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.append(Kind::Model, "model", json!({"text": text}));
        }
    }

    /// Replayed thinking (agy sends it back as a `thought` text part).
    pub fn model_thought(&mut self, text: &str, signature: Option<&str>) {
        if text.is_empty() {
            return;
        }
        let mut part = json!({"text": text, "thought": true});
        if let Some(sig) = signature.filter(|s| !s.is_empty() && *s != SKIP_SIGNATURE) {
            part["thoughtSignature"] = Value::String(sig.to_string());
        }
        self.append(Kind::Model, "model", part);
    }

    pub fn function_call(&mut self, call_id: &str, name: &str, args: &Value) {
        let args = match args {
            Value::String(s) => {
                if s.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({"input": s}))
                }
            }
            other => other.clone(),
        };
        let args = if args.is_object() { args } else { json!({"value": args}) };
        let id = if call_id.is_empty() { crate::common::new_id("call") } else { call_id.to_string() };
        self.call_names.insert(id.clone(), name.to_string());
        self.append(Kind::Model, "model", json!({"functionCall": {"id": id, "name": name, "args": args}}));
    }

    pub fn function_response(&mut self, call_id: &str, output: &str, name: Option<&str>, images: &[(String, String)]) {
        let name = name
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .or_else(|| self.call_names.get(call_id).cloned())
            .unwrap_or_else(|| "unknown_tool".into());
        let mut resp = json!({"id": call_id, "name": name, "response": {"output": output}});
        if !images.is_empty() {
            // agy attaches tool-produced media as functionResponse.parts.
            resp["parts"] = Value::Array(
                images.iter().map(|(m, d)| json!({"inlineData": {"mimeType": m, "data": d}})).collect(),
            );
        }
        // Role under which functionResponse parts are sent (as in captured agy traffic).
        self.append(Kind::FResp, "model", json!({"functionResponse": resp}));
    }

    pub fn build(mut self) -> Vec<Value> {
        let gemini = models::is_gemini(&self.slug);
        for (kind, content) in self.items.iter_mut() {
            if *kind != Kind::Model {
                continue;
            }
            let parts = content["parts"].as_array_mut().unwrap();
            if !gemini {
                // Thought parts without a Claude signature cannot be replayed.
                parts.retain(|p| p.get("thought") != Some(&Value::Bool(true)));
            }
            let text: String = parts
                .iter()
                .filter(|p| p.get("thought") != Some(&Value::Bool(true)))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            if parts.iter().any(|p| p.get("text").is_some() && p.get("thought") != Some(&Value::Bool(true))) {
                if let Some(sig) = self.sigs.get(&text_signature_key(&text)) {
                    if let Some(last) = parts
                        .iter_mut()
                        .rev()
                        .find(|p| p.get("text").is_some() && p.get("thought") != Some(&Value::Bool(true)))
                    {
                        last["thoughtSignature"] = Value::String(sig);
                    }
                }
            }
            for part in parts.iter_mut() {
                let Some(id) = part.get("functionCall").map(|c| c.get("id").and_then(Value::as_str).unwrap_or("").to_string())
                else {
                    continue;
                };
                if let Some(sig) = self.sigs.get(&id) {
                    part["thoughtSignature"] = Value::String(sig);
                }
            }
        }
        self.items
            .into_iter()
            .map(|(_, c)| c)
            .filter(|c| c["parts"].as_array().map(|a| !a.is_empty()).unwrap_or(false))
            .collect()
    }
}

// ------------------------------------------------------------ trajectory

/// (last_step_index, model responses so far) for an upstream history.
/// agy numbers steps: user input = 1 step, every model response = 1 step,
/// every tool result = 1 step (parallel results count individually).
pub fn step_counts(contents: &[Value]) -> (u64, u64) {
    let mut steps: u64 = 0;
    let mut model_turns: u64 = 0;
    for c in contents {
        let parts = c.get("parts").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]);
        let responses = parts.iter().filter(|p| p.get("functionResponse").is_some()).count() as u64;
        if responses > 0 {
            steps += responses;
            continue;
        }
        steps += 1;
        if c.get("role").and_then(Value::as_str) == Some("model") {
            model_turns += 1;
        }
    }
    (steps.saturating_sub(1), model_turns)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ids {
    pub cascade_id: String,
    pub trajectory_id: String,
    pub session_id: String,
    /// Baseline step/turn counts captured when a conversation starts mid-history
    /// (e.g. after a gateway restart or compaction), so the newly created cascade
    /// still begins at `last_step_index = 0` and `request_id = <traj>-0`.
    pub step_base: u64,
    pub turn_base: u64,
}

fn deterministic_v4(label: &str) -> String {
    let d = Sha256::digest(label.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // UUID version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    uuid::Uuid::from_bytes(b).to_string()
}

impl Ids {
    /// Deterministic UUIDv4-formatted ids from a conversation key (stable across restarts).
    pub fn derived(key: &str) -> Ids {
        let cascade = deterministic_v4(&format!("agybridge-cascade:{key}"));
        let traj = deterministic_v4(&format!("agybridge-trajectory:{key}"));
        let d = Sha256::digest(format!("agybridge-session:{key}").as_bytes());
        let sid = i64::from_be_bytes(d[..8].try_into().unwrap());
        Ids {
            cascade_id: cascade,
            trajectory_id: traj,
            session_id: sid.to_string(),
            step_base: 0,
            turn_base: 0,
        }
    }

    /// Fresh random ids, as agy does for every new conversation.
    pub fn random() -> Ids {
        use rand::Rng;
        let sid: i64 = rand::thread_rng().gen();
        Ids {
            cascade_id: uuid::Uuid::new_v4().to_string(),
            trajectory_id: uuid::Uuid::new_v4().to_string(),
            session_id: sid.to_string(),
            step_base: 0,
            turn_base: 0,
        }
    }
}

/// Stable fallback key: harness seed + hash of the first content.
pub fn conversation_key(seed: Option<&str>, contents: &[Value]) -> String {
    let first = contents.first().cloned().unwrap_or(json!({}));
    let digest = hex(&Sha256::digest(wire::encode_content(&first)));
    format!("{}\u{0}{}", seed.unwrap_or(""), digest)
}

/// Normalized view of one content used for conversation fingerprints:
/// thoughts and signatures ignored, text runs concatenated.
fn norm_content(c: &Value) -> String {
    let mut out = String::new();
    out.push_str(c.get("role").and_then(Value::as_str).unwrap_or(""));
    out.push('|');
    let mut text = String::new();
    let flush = |text: &mut String, out: &mut String| {
        let t = text.trim();
        if !t.is_empty() {
            out.push_str("T:");
            out.push_str(&hex(&Sha256::digest(t.as_bytes())));
            out.push('|');
        }
        text.clear();
    };
    for p in c.get("parts").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        if p.get("thought") == Some(&Value::Bool(true)) {
            continue;
        }
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            text.push_str(t);
            continue;
        }
        flush(&mut text, &mut out);
        if let Some(fc) = p.get("functionCall") {
            out.push_str("C:");
            out.push_str(fc.get("id").and_then(Value::as_str).unwrap_or(""));
            out.push('|');
        } else if let Some(fr) = p.get("functionResponse") {
            out.push_str("R:");
            out.push_str(fr.get("id").and_then(Value::as_str).unwrap_or(""));
            out.push('|');
        } else if let Some(d) = p.get("inlineData") {
            out.push_str("I:");
            out.push_str(&hex(&Sha256::digest(d.get("data").and_then(Value::as_str).unwrap_or("").as_bytes())));
            out.push('|');
        }
    }
    flush(&mut text, &mut out);
    out
}

/// Prefix fingerprints: fp[i] covers contents[0..=i].
pub fn prefix_fingerprints(contents: &[Value]) -> Vec<[u8; 32]> {
    let mut out = Vec::with_capacity(contents.len());
    let mut prev = [0u8; 32];
    for c in contents {
        let mut h = Sha256::new();
        h.update(prev);
        h.update(norm_content(c).as_bytes());
        prev = h.finalize().into();
        out.push(prev);
    }
    out
}

pub fn extend_fingerprint(prev: [u8; 32], content: &Value) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prev);
    h.update(norm_content(content).as_bytes());
    h.finalize().into()
}

/// Remembers which conversation (cascade/trajectory/session ids) a history
/// prefix belongs to, so ids stay constant across turns like agy's cascade
/// and new conversations get fresh random ids (no collisions between two
/// conversations that start with the same message).
pub struct ConvStore {
    inner: Mutex<(HashMap<[u8; 32], Ids>, VecDeque<[u8; 32]>)>,
    limit: usize,
}

impl ConvStore {
    pub fn new(limit: usize) -> Self {
        ConvStore { inner: Mutex::new((HashMap::new(), VecDeque::new())), limit }
    }

    pub fn put(&self, fp: [u8; 32], ids: &Ids) {
        let mut g = self.inner.lock().unwrap();
        if g.0.insert(fp, ids.clone()).is_none() {
            g.1.push_back(fp);
        }
        while g.1.len() > self.limit {
            if let Some(old) = g.1.pop_front() {
                g.0.remove(&old);
            }
        }
    }

    /// Identity for a client history (`contents` as translated, before the
    /// harness system prompt is folded in).
    pub fn identify(&self, seed: Option<&str>, contents: &[Value]) -> Ids {
        let fps = prefix_fingerprints(contents);
        let has_model = contents.iter().any(|c| c.get("role").and_then(Value::as_str) == Some("model"));
        if !has_model {
            // New conversation: fresh ids like agy's new cascade.
            let ids = Ids::random();
            if let Some(last) = fps.last() {
                self.put(*last, &ids);
            }
            return ids;
        }
        let found = {
            let g = self.inner.lock().unwrap();
            fps.iter().rev().take(fps.len().saturating_sub(1)).find_map(|fp| g.0.get(fp).cloned())
        };
        let ids = found.unwrap_or_else(|| {
            let (raw_last, raw_turns) = step_counts(contents);
            let mut ids = Ids::derived(&conversation_key(seed, contents));
            ids.step_base = raw_last;
            ids.turn_base = raw_turns;
            ids
        });
        if let Some(last) = fps.last() {
            self.put(*last, &ids);
        }
        ids
    }
}

// ------------------------------------------------------------ labels/envelope

pub fn labels(slug: &str, ids: &Ids, last_step_index: u64, model_turns: u64) -> Value {
    let claude = if models::is_claude(slug) { "true" } else { "false" };
    let non_gemini = if models::is_gemini(slug) { "false" } else { "true" };
    let mut m = Map::new();
    m.insert("cascade_id".into(), json!(ids.cascade_id));
    m.insert("last_step_index".into(), json!(last_step_index.to_string()));
    if let Some(e) = models::model_enum(slug) {
        m.insert("model_enum".into(), json!(e));
    }
    m.insert("request_id".into(), json!(format!("{}-{}", ids.trajectory_id, model_turns)));
    m.insert("root_cascade_id".into(), json!(ids.cascade_id));
    m.insert("trajectory_id".into(), json!(ids.trajectory_id));
    m.insert("trajectory_source".into(), json!("CORTEX_TRAJECTORY_SOURCE_CLI"));
    m.insert("used_claude".into(), json!(claude));
    m.insert("used_claude_conservative".into(), json!(claude));
    m.insert("used_non_gemini_model".into(), json!(non_gemini));
    Value::Object(m)
}

/// agy's generationConfig: per-model maxOutputTokens plus thinking config.
/// agy never forwards temperature/topP/stop or a caller-chosen output cap.
pub fn generation_config(slug: &str) -> Value {
    let mut cfg = json!({"maxOutputTokens": models::max_output_tokens(slug)});
    if let Some(level) = models::thinking_level(slug) {
        cfg["thinkingConfig"] = json!({"includeThoughts": true, "thinkingLevel": level});
    }
    cfg
}

pub fn tool_config(mode: &str, names: Option<Vec<String>>) -> Value {
    let mut c = json!({"mode": mode});
    if let Some(n) = names.filter(|n| !n.is_empty()) {
        c["allowedFunctionNames"] = json!(n);
    }
    json!({"functionCallingConfig": c})
}

/// Build the full upstream envelope (serialize with `wire::encode_body`).
pub fn envelope(slug: &str, mut request: Value, ids: &Ids, now_ms: u128) -> Value {
    let contents = request.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
    let (raw_last, raw_turns) = step_counts(&contents);
    let last = raw_last.saturating_sub(ids.step_base);
    let turns = raw_turns.saturating_sub(ids.turn_base);
    let rid = format!("agent/{}/{}/{}/{}", ids.cascade_id, now_ms, ids.trajectory_id, last + 1);
    let obj = request.as_object_mut().unwrap();
    obj.retain(|k, _| !k.starts_with('_'));
    obj.insert("labels".into(), labels(slug, ids, last, turns));
    obj.insert("sessionId".into(), json!(ids.session_id));
    wire::obj(vec![
        ("project", json!(PROJECT)),
        ("requestId", json!(rid)),
        ("request", request),
        ("model", json!(slug)),
        ("userAgent", json!("antigravity")),
        ("requestType", json!("agent")),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_counting() {
        let c: Vec<Value> = serde_json::from_value(json!([
            {"role": "user", "parts": [{"text": "a"}]},
            {"role": "model", "parts": [{"functionCall": {"name": "x"}}, {"functionCall": {"name": "y"}}]},
            {"role": "model", "parts": [{"functionResponse": {"name": "x"}}, {"functionResponse": {"name": "y"}}]},
            {"role": "model", "parts": [{"text": "done"}]},
            {"role": "user", "parts": [{"text": "b"}]}
        ]))
        .unwrap();
        assert_eq!(step_counts(&c), (5, 2));
        assert_eq!(step_counts(&c[..1]), (0, 0));
    }

    #[test]
    fn contents_grouping_and_signatures() {
        let sigs = SigCache::new(10);
        sigs.put("call_1", "SIG1");
        let mut c = Contents::new("gemini-4-hydrogen-medium", &sigs);
        c.user_text("hi");
        c.model_text("thinking out loud");
        c.function_call("call_1", "f", &json!({"a": 1}));
        c.function_call("call_2", "g", &json!("{\"b\":2}"));
        c.function_response("call_1", "r1", None, &[]);
        c.function_response("call_2", "r2", None, &[]);
        let out = c.build();
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["parts"][1]["thoughtSignature"], "SIG1");
        assert!(out[1]["parts"][2].get("thoughtSignature").is_none());
        assert_eq!(out[1]["parts"][2]["functionCall"]["args"]["b"], 2);
        assert_eq!(out[2]["role"], "model");
        assert_eq!(out[2]["parts"][1]["functionResponse"]["name"], "g");
    }

    #[test]
    fn no_skip_sentinel_or_synthetic_continue() {
        let sigs = SigCache::new(10);
        let mut c = Contents::new("gemini-4-neon-high", &sigs);
        c.user_text("hi");
        c.function_call("x", "f", &json!({}));
        let out = c.build();
        assert!(out[1]["parts"][0].get("thoughtSignature").is_none());
        let mut c = Contents::new("claude-opus-5-5-high", &sigs);
        c.user_text("hi");
        c.model_thought("t", None);
        c.function_call("x", "f", &json!({}));
        let out = c.build();
        assert_eq!(out[1]["parts"].as_array().unwrap().len(), 1);
        assert!(out[1]["parts"][0].get("thoughtSignature").is_none());
        // No synthetic "(continue)" user part injected when history has no leading user turn.
        let mut c = Contents::new("gemini-4-neon-high", &sigs);
        c.model_text("hello");
        let out = c.build();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], "model");
    }

    #[test]
    fn conversation_identity_evolves_like_agy() {
        let store = ConvStore::new(100);
        let u1 = json!({"role": "user", "parts": [{"text": "same start"}]});
        let a = store.identify(None, &[u1.clone()]);
        let b = store.identify(None, &[u1.clone()]);
        assert_ne!(a, b, "two new conversations must not share ids");
        // the gateway records turn-1 reply for conversation b
        let reply = json!({"role": "model", "parts": [{"text": "hello"}, {"functionCall": {"id": "c1", "name": "f"}}]});
        let fps = prefix_fingerprints(&[u1.clone()]);
        store.put(extend_fingerprint(fps[0], &reply), &b);
        // client replays it (thought parts / signatures differ, same visible content)
        let replay = json!({"role": "model", "parts": [{"text": "x", "thought": true}, {"text": "hello"}, {"functionCall": {"id": "c1", "name": "f"}, "thoughtSignature": "S"}]});
        let fr = json!({"role": "model", "parts": [{"functionResponse": {"id": "c1", "name": "f", "response": {}}}]});
        let t2 = store.identify(None, &[u1.clone(), replay.clone(), fr.clone()]);
        assert_eq!(t2, b);
        let u2 = json!({"role": "user", "parts": [{"text": "next"}]});
        let m2 = json!({"role": "model", "parts": [{"text": "ok"}]});
        let t3 = store.identify(None, &[u1.clone(), replay, fr, m2, u2]);
        assert_eq!(t3, b);
    }

    #[test]
    fn fallback_identity_is_deterministic_v4_and_starts_at_step_zero() {
        let store = ConvStore::new(100);
        let h = [
            json!({"role": "user", "parts": [{"text": "q"}]}),
            json!({"role": "model", "parts": [{"text": "a"}]}),
            json!({"role": "user", "parts": [{"text": "q2"}]}),
        ];
        let x = store.identify(Some("seed"), &h);
        let other = ConvStore::new(100);
        assert_eq!(x, other.identify(Some("seed"), &h));
        assert!(x.session_id.parse::<i64>().is_ok());
        // Must be valid UUIDv4 format (version nibble 4, RFC 4122 variant).
        assert_eq!(uuid::Uuid::parse_str(&x.cascade_id).unwrap().get_version_num(), 4);
        assert_eq!(uuid::Uuid::parse_str(&x.trajectory_id).unwrap().get_version_num(), 4);
        // First observed turn after restart starts at last_step_index = 0, request_id = <traj>-0.
        let env1 = envelope("gemini-4-hydrogen-medium", json!({"contents": h}), &x, 1000);
        assert_eq!(env1["request"]["labels"]["last_step_index"], "0");
        assert_eq!(env1["request"]["labels"]["request_id"], format!("{}-0", x.trajectory_id));
        assert!(env1["requestId"].as_str().unwrap().ends_with("/1"));
        // Next turn in the same recovered conversation advances monotonically from 0 -> 2.
        let h2 = [
            h[0].clone(),
            h[1].clone(),
            h[2].clone(),
            json!({"role": "model", "parts": [{"text": "a2"}]}),
            json!({"role": "user", "parts": [{"text": "q3"}]}),
        ];
        let x2 = store.identify(Some("seed"), &h2);
        assert_eq!(x2, x);
        let env2 = envelope("gemini-4-hydrogen-medium", json!({"contents": h2}), &x2, 2000);
        assert_eq!(env2["request"]["labels"]["last_step_index"], "2");
        assert_eq!(env2["request"]["labels"]["request_id"], format!("{}-1", x.trajectory_id));
        assert!(env2["requestId"].as_str().unwrap().ends_with("/3"));
    }
}
