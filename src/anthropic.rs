//! Anthropic Messages API <-> Antigravity (Claude Code's wire protocol).

use crate::common::{compact, estimate_tokens, is_safety, join_text, new_id, s, sse};
use crate::request::{generation_config, Contents, SigCache};
use crate::schema;
use crate::upstream::{Ev, UpstreamError, Usage};
use bytes::Bytes;
use serde_json::{json, Map, Value};

pub fn error_body(status: u16, message: &str) -> Value {
    let t = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        503 | 529 => "overloaded_error",
        _ => "api_error",
    };
    json!({"type": "error", "error": {"type": t, "message": message}})
}

fn blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(t) => vec![json!({"type": "text", "text": t})],
        Value::Array(a) => a.iter().filter(|b| b.is_object()).cloned().collect(),
        _ => vec![],
    }
}

fn tool_result_parts(block: &Value) -> (String, Vec<(String, String)>) {
    let mut images = Vec::new();
    let text = match block.get("content") {
        Some(Value::Array(items)) => {
            let mut pieces = Vec::new();
            for it in items {
                match s(it, "type") {
                    "text" => pieces.push(s(it, "text").to_string()),
                    "image" => {
                        let src = it.get("source").cloned().unwrap_or(Value::Null);
                        if s(&src, "type") == "base64" && !s(&src, "data").is_empty() {
                            let mt = if s(&src, "media_type").is_empty() { "image/png" } else { s(&src, "media_type") };
                            images.push((mt.to_string(), s(&src, "data").to_string()));
                        } else {
                            pieces.push("[image omitted]".into());
                        }
                    }
                    "document" => pieces.push("[document omitted]".into()),
                    _ => {}
                }
            }
            pieces.join("\n")
        }
        Some(Value::String(t)) => t.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    };
    let text = if block.get("is_error") == Some(&Value::Bool(true)) { format!("[tool error] {text}") } else { text };
    (text, images)
}

pub fn system_text(system: &Value) -> String {
    join_text(&Value::Array(blocks(system)), &["text"])
}

/// Anthropic request body -> (upstream `request`, conversation seed).
pub fn prepare(payload: &Value, slug: &str, sigs: &SigCache) -> (Value, Option<String>) {
    let mut c = Contents::new(slug, sigs);
    for msg in payload.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let role = s(msg, "role");
        for b in blocks(msg.get("content").unwrap_or(&Value::Null)) {
            let kind = s(&b, "type");
            if role == "assistant" {
                match kind {
                    "text" => c.model_text(s(&b, "text")),
                    "thinking" => c.model_thought(s(&b, "thinking"), b.get("signature").and_then(Value::as_str)),
                    "tool_use" | "server_tool_use" => {
                        c.function_call(s(&b, "id"), s(&b, "name"), b.get("input").unwrap_or(&json!({})))
                    }
                    _ => {}
                }
            } else {
                match kind {
                    "text" => c.user_text(s(&b, "text")),
                    "tool_result" => {
                        let (text, images) = tool_result_parts(&b);
                        c.function_response(s(&b, "tool_use_id"), &text, None, &images);
                    }
                    "image" => {
                        let src = b.get("source").cloned().unwrap_or(Value::Null);
                        if s(&src, "type") == "base64" && !s(&src, "data").is_empty() {
                            let mt = if s(&src, "media_type").is_empty() { "image/png" } else { s(&src, "media_type") };
                            c.user_inline(mt, s(&src, "data"));
                        } else if !s(&src, "url").is_empty() {
                            c.user_text(&format!("[image: {}]", s(&src, "url")));
                        }
                    }
                    "document" => {
                        let src = b.get("source").cloned().unwrap_or(Value::Null);
                        match s(&src, "type") {
                            "text" => c.user_text(s(&src, "data")),
                            "base64" if !s(&src, "data").is_empty() => {
                                let mt = if s(&src, "media_type").is_empty() { "application/pdf" } else { s(&src, "media_type") };
                                c.user_inline(mt, s(&src, "data"));
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let mut req = Map::new();
    req.insert("contents".into(), Value::Array(c.build()));
    let sys = system_text(payload.get("system").unwrap_or(&Value::Null));
    if !sys.is_empty() {
        req.insert("systemInstruction".into(), json!({"role": "user", "parts": [{"text": sys}]}));
    }
    let mut decls = Vec::new();
    for t in payload.get("tools").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let name = s(t, "name");
        if name.is_empty() {
            continue;
        }
        let ttype = t.get("type").and_then(Value::as_str);
        if !matches!(ttype, None | Some("custom")) && t.get("input_schema").is_none() {
            continue; // server-side tools (web_search_..., bash_...) are not supported
        }
        decls.push(schema::declaration(name, t.get("description").and_then(Value::as_str), t.get("input_schema")));
    }
    if !decls.is_empty() {
        req.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    req.insert("generationConfig".into(), generation_config(slug));
    let seed = payload.get("metadata").and_then(|m| m.get("user_id")).and_then(Value::as_str).map(str::to_string);
    (Value::Object(req), seed)
}

pub fn count_tokens(payload: &Value) -> u64 {
    let mut total = estimate_tokens(&system_text(payload.get("system").unwrap_or(&Value::Null)));
    for msg in payload.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        for b in blocks(msg.get("content").unwrap_or(&Value::Null)) {
            total += match s(&b, "type") {
                "text" => estimate_tokens(s(&b, "text")),
                "tool_use" => estimate_tokens(&compact(b.get("input").unwrap_or(&json!({})))) + 8,
                "tool_result" => estimate_tokens(&tool_result_parts(&b).0) + 8,
                "image" => 1600,
                "thinking" => estimate_tokens(s(&b, "thinking")),
                _ => 0,
            };
        }
    }
    if let Some(t) = payload.get("tools").filter(|t| !t.is_null()) {
        total += estimate_tokens(&compact(t));
    }
    total.max(1)
}

pub fn stop_reason(reason: Option<&str>, had_tools: bool) -> &'static str {
    if had_tools {
        "tool_use"
    } else if reason == Some("MAX_TOKENS") {
        "max_tokens"
    } else if is_safety(reason) {
        "refusal"
    } else {
        "end_turn"
    }
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": u.cached_tokens,
    })
}

/// Non-streaming: fold events into one Messages API response.
pub fn collect(events: &[Ev], model: &str) -> Value {
    let mut content: Vec<Value> = Vec::new();
    let mut had_tools = false;
    let mut finish: Option<(&str, &Usage)> = None;
    for ev in events {
        match ev {
            Ev::Text(t) => match content.last_mut() {
                Some(last) if last["type"] == "text" => {
                    let cur = last["text"].as_str().unwrap_or("").to_string();
                    last["text"] = json!(cur + t);
                }
                _ => content.push(json!({"type": "text", "text": t})),
            },
            Ev::Thinking { text, signature } => match content.last_mut() {
                Some(last) if last["type"] == "thinking" => {
                    let cur = last["thinking"].as_str().unwrap_or("").to_string();
                    last["thinking"] = json!(cur + text);
                    if let Some(sig) = signature {
                        last["signature"] = json!(sig);
                    }
                }
                _ => content.push(json!({"type": "thinking", "thinking": text, "signature": signature.clone().unwrap_or_default()})),
            },
            Ev::ToolCall { id, name, args } => {
                had_tools = true;
                content.push(json!({"type": "tool_use", "id": id, "name": name, "input": args}));
            }
            Ev::Finish { reason, usage } => finish = Some((reason.as_str(), usage)),
        }
    }
    let default = Usage::default();
    json!({
        "id": new_id("msg"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(finish.map(|f| f.0), had_tools),
        "stop_sequence": null,
        "usage": usage_json(finish.map(|f| f.1).unwrap_or(&default)),
    })
}

#[derive(PartialEq, Clone, Copy)]
enum Open {
    None,
    Text,
    Thinking,
}

/// Upstream events -> Anthropic SSE events.
pub struct StreamWriter {
    model: String,
    id: String,
    index: i64,
    open: Open,
    signature: String,
    had_tools: bool,
}

impl StreamWriter {
    pub fn new(model: &str) -> Self {
        StreamWriter { model: model.into(), id: new_id("msg"), index: -1, open: Open::None, signature: String::new(), had_tools: false }
    }

    pub fn start(&mut self) -> Vec<Bytes> {
        let message = json!({
            "id": self.id, "type": "message", "role": "assistant", "model": self.model, "content": [],
            "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
        });
        vec![
            sse(Some("message_start"), &json!({"type": "message_start", "message": message})),
            sse(Some("ping"), &json!({"type": "ping"})),
        ]
    }

    fn close(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.open == Open::None {
            return out;
        }
        if self.open == Open::Thinking {
            out.push(sse(Some("content_block_delta"), &json!({"type": "content_block_delta", "index": self.index,
                "delta": {"type": "signature_delta", "signature": self.signature}})));
        }
        out.push(sse(Some("content_block_stop"), &json!({"type": "content_block_stop", "index": self.index})));
        self.open = Open::None;
        out
    }

    fn open_block(&mut self, kind: Open, block: Value) -> Vec<Bytes> {
        let mut out = self.close();
        self.index += 1;
        self.open = kind;
        out.push(sse(Some("content_block_start"), &json!({"type": "content_block_start", "index": self.index, "content_block": block})));
        out
    }

    pub fn feed(&mut self, ev: &Ev) -> Vec<Bytes> {
        let mut out = Vec::new();
        match ev {
            Ev::Text(t) => {
                if self.open != Open::Text {
                    out.extend(self.open_block(Open::Text, json!({"type": "text", "text": ""})));
                }
                out.push(sse(Some("content_block_delta"), &json!({"type": "content_block_delta", "index": self.index,
                    "delta": {"type": "text_delta", "text": t}})));
            }
            Ev::Thinking { text, signature } => {
                if self.open != Open::Thinking {
                    out.extend(self.open_block(Open::Thinking, json!({"type": "thinking", "thinking": "", "signature": ""})));
                    self.signature.clear();
                }
                if let Some(sig) = signature {
                    self.signature = sig.clone();
                }
                if !text.is_empty() {
                    out.push(sse(Some("content_block_delta"), &json!({"type": "content_block_delta", "index": self.index,
                        "delta": {"type": "thinking_delta", "thinking": text}})));
                }
            }
            Ev::ToolCall { id, name, args } => {
                self.had_tools = true;
                out.extend(self.open_block(Open::Text, json!({"type": "tool_use", "id": id, "name": name, "input": {}})));
                out.push(sse(Some("content_block_delta"), &json!({"type": "content_block_delta", "index": self.index,
                    "delta": {"type": "input_json_delta", "partial_json": compact(args)}})));
                out.extend(self.close());
            }
            Ev::Finish { reason, usage } => {
                out.extend(self.close());
                out.push(sse(Some("message_delta"), &json!({"type": "message_delta",
                    "delta": {"stop_reason": stop_reason(Some(reason), self.had_tools), "stop_sequence": null},
                    "usage": usage_json(usage)})));
                out.push(sse(Some("message_stop"), &json!({"type": "message_stop"})));
            }
        }
        out
    }

    /// No message_stop: the client must see the turn as failed, not complete.
    pub fn error(&mut self, err: &UpstreamError) -> Vec<Bytes> {
        vec![sse(Some("error"), &error_body(err.status, &err.message))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_full_conversation() {
        let sigs = SigCache::new(10);
        let p = json!({
            "model": "claude-sonnet-4-5", "max_tokens": 100,
            "system": [{"type": "text", "text": "You are X."}],
            "metadata": {"user_id": "u1"},
            "tools": [{"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
                      {"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "tool", "name": "read"},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}, {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "QUJD"}}]},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm", "signature": "s"}, {"type": "text", "text": "ok"}, {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "/x"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "data"}], "is_error": true}]}
            ]
        });
        let (r, seed) = prepare(&p, "claude-opus-5-5-medium", &sigs);
        assert_eq!(seed.as_deref(), Some("u1"));
        let c = r["contents"].as_array().unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0]["parts"][1]["inlineData"]["mimeType"], "image/jpeg");
        // claude: thought dropped from replay
        assert_eq!(c[1]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(c[2]["parts"][0]["functionResponse"]["name"], "read");
        assert_eq!(c[2]["parts"][0]["functionResponse"]["response"]["output"], "[tool error] data");
        assert_eq!(r["systemInstruction"]["parts"][0]["text"], "You are X.");
        assert_eq!(r["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 1);
        assert!(r.get("toolConfig").is_none());
        assert_eq!(r["generationConfig"]["maxOutputTokens"], 128000);
    }

    #[test]
    fn stream_events_sequence() {
        let mut w = StreamWriter::new("m");
        let mut all: Vec<Bytes> = w.start();
        all.extend(w.feed(&Ev::Thinking { text: "t".into(), signature: Some("SIG".into()) }));
        all.extend(w.feed(&Ev::Text("a".into())));
        all.extend(w.feed(&Ev::ToolCall { id: "c".into(), name: "f".into(), args: json!({"x": 1}) }));
        all.extend(w.feed(&Ev::Finish { reason: "STOP".into(), usage: Usage::default() }));
        let text: String = all.iter().map(|b| String::from_utf8_lossy(b).to_string()).collect();
        let events: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
        assert_eq!(events, ["message_start", "ping", "content_block_start", "content_block_delta", "content_block_delta",
            "content_block_stop", "content_block_start", "content_block_delta", "content_block_stop", "content_block_start",
            "content_block_delta", "content_block_stop", "message_delta", "message_stop"]);
        assert!(text.contains("\"signature\":\"SIG\""));
        assert!(text.contains("\"stop_reason\":\"tool_use\""));
        assert!(text.contains("\"partial_json\":\"{\\\"x\\\":1}\""));
    }

    #[test]
    fn collect_non_stream() {
        let evs = vec![Ev::Text("a".into()), Ev::Text("b".into()), Ev::Finish { reason: "MAX_TOKENS".into(), usage: Usage { input_tokens: 3, output_tokens: 4, ..Default::default() } }];
        let r = collect(&evs, "m");
        assert_eq!(r["content"][0]["text"], "ab");
        assert_eq!(r["stop_reason"], "max_tokens");
        assert_eq!(r["usage"]["input_tokens"], 3);
    }
}
