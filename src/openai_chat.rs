//! OpenAI Chat Completions <-> Antigravity (Hermes, opencode, aider, Cline...).

use crate::common::{compact, estimate_tokens, image_url, is_safety, join_text, new_id, now_secs, parse_data_url, s};
use crate::request::{generation_config, tool_config, Contents, SigCache};
use crate::schema;
use crate::upstream::{Ev, UpstreamError, Usage};
use bytes::Bytes;
use serde_json::{json, Map, Value};

const TEXT_KINDS: &[&str] = &["text", "input_text", "output_text"];

pub fn error_body(status: u16, message: &str) -> Value {
    let t = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_exceeded",
        _ => "server_error",
    };
    json!({"error": {"message": message, "type": t, "code": t, "param": null}})
}

fn content_text(c: &Value) -> String {
    join_text(c, TEXT_KINDS)
}

pub fn tool_output_parts(content: &Value) -> (String, Vec<(String, String)>) {
    match content {
        Value::Null => (String::new(), vec![]),
        Value::String(t) => (t.clone(), vec![]),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            for p in parts {
                match p {
                    Value::String(t) => texts.push(t.clone()),
                    Value::Object(_) => {
                        let k = s(p, "type");
                        if TEXT_KINDS.contains(&k) {
                            texts.push(s(p, "text").to_string());
                        } else if k == "image_url" || k == "input_image" {
                            if let Some(img) = parse_data_url(&image_url(p)) {
                                images.push(img);
                            }
                        }
                    }
                    _ => {}
                }
            }
            (texts.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"), images)
        }
        other => (compact(other), vec![]),
    }
}

fn user_parts(c: &mut Contents, content: &Value) {
    match content {
        Value::Array(parts) => {
            for p in parts {
                let k = s(p, "type");
                if k == "text" || k == "input_text" {
                    c.user_text(s(p, "text"));
                } else if k == "image_url" || k == "input_image" {
                    let url = image_url(p);
                    if let Some((m, d)) = parse_data_url(&url) {
                        c.user_inline(&m, &d);
                    } else if !url.is_empty() {
                        c.user_text(&format!("[image: {url}]"));
                    }
                }
            }
        }
        Value::String(t) => c.user_text(t),
        _ => {}
    }
}

pub fn tools_to_declarations(tools: Option<&Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for t in tools.and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        if t.get("type").and_then(Value::as_str).unwrap_or("function") != "function" {
            continue;
        }
        let f = t.get("function").cloned().unwrap_or(Value::Null);
        let name = s(&f, "name");
        if !name.is_empty() {
            out.push(schema::declaration(name, f.get("description").and_then(Value::as_str), f.get("parameters")));
        }
    }
    out
}

pub fn choice_config(choice: Option<&Value>) -> Option<Value> {
    match choice? {
        Value::String(c) if c == "none" => Some(tool_config("NONE", None)),
        Value::String(c) if c == "required" => Some(tool_config("ANY", None)),
        v @ Value::Object(_) => {
            let name = v.get("function").map(|f| s(f, "name")).filter(|n| !n.is_empty()).unwrap_or(s(v, "name"));
            if name.is_empty() {
                None
            } else {
                Some(tool_config("ANY", Some(vec![name.to_string()])))
            }
        }
        _ => None,
    }
}

pub fn prepare(payload: &Value, slug: &str, sigs: &SigCache) -> (Value, Option<String>) {
    let mut c = Contents::new(slug, sigs);
    let mut system: Vec<String> = Vec::new();
    for msg in payload.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let content = msg.get("content").unwrap_or(&Value::Null);
        match s(msg, "role") {
            "system" | "developer" => {
                let t = content_text(content);
                if !t.is_empty() {
                    system.push(t);
                }
            }
            "user" => user_parts(&mut c, content),
            "assistant" => {
                let rc = msg.get("reasoning_content").or_else(|| msg.get("reasoning")).and_then(Value::as_str).unwrap_or("");
                c.model_thought(rc, None);
                c.model_text(&content_text(content));
                for call in msg.get("tool_calls").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
                    let f = call.get("function").cloned().unwrap_or(Value::Null);
                    let args = f.get("arguments").cloned().unwrap_or(json!("{}"));
                    c.function_call(s(call, "id"), s(&f, "name"), &args);
                }
            }
            "tool" | "function" => {
                let (text, images) = tool_output_parts(content);
                let id = if s(msg, "tool_call_id").is_empty() { s(msg, "name") } else { s(msg, "tool_call_id") };
                c.function_response(id, &text, msg.get("name").and_then(Value::as_str), &images);
            }
            _ => {}
        }
    }
    let mut req = Map::new();
    req.insert("contents".into(), Value::Array(c.build()));
    if !system.is_empty() {
        req.insert("systemInstruction".into(), json!({"role": "user", "parts": [{"text": system.join("\n\n")}]}));
    }
    let decls = tools_to_declarations(payload.get("tools"));
    if !decls.is_empty() {
        req.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    req.insert("generationConfig".into(), generation_config(slug));
    let seed = payload
        .get("prompt_cache_key")
        .or_else(|| payload.get("user"))
        .and_then(Value::as_str)
        .map(str::to_string);
    (Value::Object(req), seed)
}

pub fn finish_reason(reason: Option<&str>, had_tools: bool) -> &'static str {
    if had_tools {
        "tool_calls"
    } else if reason == Some("MAX_TOKENS") {
        "length"
    } else if is_safety(reason) {
        "content_filter"
    } else {
        "stop"
    }
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "prompt_tokens": u.input_tokens,
        "completion_tokens": u.output_tokens,
        "total_tokens": u.input_tokens + u.output_tokens,
        "prompt_tokens_details": {"cached_tokens": u.cached_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.thoughts_tokens},
    })
}

pub fn collect(events: &[Ev], model: &str) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut finish: Option<(&str, &Usage)> = None;
    for ev in events {
        match ev {
            Ev::Text(t) => text.push_str(t),
            Ev::Thinking { text: t, .. } => reasoning.push_str(t),
            Ev::ToolCall { id, name, args } => {
                calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": compact(args)}}))
            }
            Ev::Finish { reason, usage } => finish = Some((reason, usage)),
        }
    }
    let mut message = json!({"role": "assistant", "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { json!(text) }});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls.clone());
    }
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    let default = Usage::default();
    json!({
        "id": new_id("chatcmpl"),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason(finish.map(|f| f.0), !calls.is_empty())}],
        "usage": usage_json(finish.map(|f| f.1).unwrap_or(&default)),
    })
}

fn data(v: &Value) -> Bytes {
    Bytes::from(format!("data: {}\n\n", compact(v)))
}

pub struct StreamWriter {
    model: String,
    id: String,
    created: u64,
    include_usage: bool,
    tool_index: usize,
}

impl StreamWriter {
    pub fn new(model: &str, include_usage: bool) -> Self {
        StreamWriter { model: model.into(), id: new_id("chatcmpl"), created: now_secs(), include_usage, tool_index: 0 }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Bytes {
        data(&json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}))
    }

    pub fn start(&mut self) -> Vec<Bytes> {
        vec![self.chunk(json!({"role": "assistant", "content": ""}), None)]
    }

    pub fn feed(&mut self, ev: &Ev) -> Vec<Bytes> {
        match ev {
            Ev::Text(t) => vec![self.chunk(json!({"content": t}), None)],
            Ev::Thinking { text, .. } if !text.is_empty() => vec![self.chunk(json!({"reasoning_content": text}), None)],
            Ev::Thinking { .. } => vec![],
            Ev::ToolCall { id, name, args } => {
                let idx = self.tool_index;
                self.tool_index += 1;
                vec![self.chunk(json!({"tool_calls": [{"index": idx, "id": id, "type": "function",
                    "function": {"name": name, "arguments": compact(args)}}]}), None)]
            }
            Ev::Finish { reason, usage } => {
                let mut out = vec![self.chunk(json!({}), Some(finish_reason(Some(reason), self.tool_index > 0)))];
                if self.include_usage {
                    out.push(data(&json!({"id": self.id, "object": "chat.completion.chunk", "created": self.created,
                        "model": self.model, "choices": [], "usage": usage_json(usage)})));
                }
                out.push(Bytes::from_static(b"data: [DONE]\n\n"));
                out
            }
        }
    }

    /// No [DONE]: the client must not take truncated output as complete.
    pub fn error(&mut self, err: &UpstreamError) -> Vec<Bytes> {
        vec![data(&error_body(err.status, &err.message))]
    }
}

pub fn count_tokens(payload: &Value) -> u64 {
    let mut total = 0;
    for m in payload.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        total += estimate_tokens(&content_text(m.get("content").unwrap_or(&Value::Null)));
        if let Some(tc) = m.get("tool_calls") {
            total += estimate_tokens(&compact(tc));
        }
    }
    if let Some(t) = payload.get("tools") {
        total += estimate_tokens(&compact(t));
    }
    total.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_chat() {
        let sigs = SigCache::new(10);
        let p = json!({
            "model": "x", "user": "seed",
            "messages": [
                {"role": "system", "content": "S1"},
                {"role": "developer", "content": [{"type": "text", "text": "S2"}]},
                {"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}]},
                {"role": "assistant", "content": null, "reasoning_content": "r", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "out"}
            ],
            "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object", "properties": {"a": {"type": "integer"}}}}}],
            "tool_choice": "required"
        });
        let (r, seed) = prepare(&p, "gemini-4-neon-medium", &sigs);
        assert_eq!(seed.as_deref(), Some("seed"));
        assert_eq!(r["systemInstruction"]["parts"][0]["text"], "S1\n\nS2");
        let c = r["contents"].as_array().unwrap();
        assert_eq!(c[0]["parts"][1]["inlineData"]["data"], "QUJD");
        assert_eq!(c[1]["parts"][0]["thought"], true);
        assert_eq!(c[1]["parts"][1]["functionCall"]["args"]["a"], 1);
        assert_eq!(c[2]["parts"][0]["functionResponse"]["name"], "f");
        assert!(r.get("toolConfig").is_none());
    }

    #[test]
    fn stream_chunks() {
        let mut w = StreamWriter::new("m", true);
        let mut out = w.start();
        out.extend(w.feed(&Ev::Thinking { text: "r".into(), signature: None }));
        out.extend(w.feed(&Ev::ToolCall { id: "c".into(), name: "f".into(), args: json!({}) }));
        out.extend(w.feed(&Ev::Finish { reason: "STOP".into(), usage: Usage::default() }));
        let s: String = out.iter().map(|b| String::from_utf8_lossy(b).to_string()).collect();
        assert!(s.contains("\"reasoning_content\":\"r\""));
        assert!(s.contains("\"finish_reason\":\"tool_calls\""));
        assert!(s.contains("\"usage\""));
        assert!(s.ends_with("data: [DONE]\n\n"));
    }
}
