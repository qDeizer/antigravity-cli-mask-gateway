//! OpenAI Responses API <-> Antigravity (Codex CLI `wire_api = "responses"`).

use crate::common::{compact, image_url, is_safety, join_text, new_id, now_secs, parse_data_url, s, sse};
use crate::request::{generation_config, Contents, SigCache};
use crate::schema;
use crate::upstream::{Ev, UpstreamError, Usage};
use bytes::Bytes;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub use crate::openai_chat::error_body;

fn custom_params() -> Value {
    json!({"type": "object", "properties": {"input": {"type": "string", "description": "Raw tool input"}}, "required": ["input"]})
}

fn content_parts(c: &mut Contents, role: &str, content: &Value) {
    let assistant = role == "assistant";
    match content {
        Value::String(t) => {
            if assistant {
                c.model_text(t)
            } else {
                c.user_text(t)
            }
        }
        Value::Array(parts) => {
            for p in parts {
                let k = s(p, "type");
                if k == "input_text" || k == "output_text" || k == "text" {
                    if assistant {
                        c.model_text(s(p, "text"))
                    } else {
                        c.user_text(s(p, "text"))
                    }
                } else if k == "input_image" && !assistant {
                    let url = image_url(p);
                    if let Some((m, d)) = parse_data_url(&url) {
                        c.user_inline(&m, &d);
                    } else if !url.is_empty() {
                        c.user_text(&format!("[image: {url}]"));
                    }
                } else if k == "input_file" && !assistant {
                    if let Some((m, d)) = parse_data_url(s(p, "file_data")) {
                        c.user_inline(&m, &d);
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn custom_tool_names(payload: &Value) -> HashSet<String> {
    payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|t| s(t, "type") == "custom" && !s(t, "name").is_empty())
                .map(|t| s(t, "name").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn output_to_text(output: &Value) -> (String, Vec<(String, String)>) {
    match output {
        Value::Array(parts) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            for p in parts {
                match p {
                    Value::String(t) => texts.push(t.clone()),
                    Value::Object(_) => {
                        let k = s(p, "type");
                        if k == "input_text" || k == "output_text" || k == "text" {
                            texts.push(s(p, "text").to_string());
                        } else if k == "input_image" || k == "image_url" {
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
        Value::Object(o) => match o.get("content") {
            Some(Value::String(t)) => (t.clone(), vec![]),
            _ => (compact(output), vec![]),
        },
        Value::String(t) => (t.clone(), vec![]),
        Value::Null => (String::new(), vec![]),
        other => (other.to_string(), vec![]),
    }
}

pub fn prepare(payload: &Value, slug: &str, sigs: &SigCache) -> (Value, Option<String>) {
    let mut c = Contents::new(slug, sigs);
    let mut system: Vec<String> = Vec::new();
    if let Some(i) = payload.get("instructions").and_then(Value::as_str).filter(|i| !i.is_empty()) {
        system.push(i.to_string());
    }
    let items: Vec<Value> = match payload.get("input") {
        Some(Value::String(t)) => vec![json!({"type": "message", "role": "user", "content": t})],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    for item in &items {
        if !item.is_object() {
            continue;
        }
        let kind = match item.get("type").and_then(Value::as_str) {
            Some(k) => k,
            None if item.get("role").is_some() => "message",
            None => continue,
        };
        let call_id = if s(item, "call_id").is_empty() { s(item, "id") } else { s(item, "call_id") };
        match kind {
            "message" => {
                let role = if s(item, "role").is_empty() { "user" } else { s(item, "role") };
                if role == "system" || role == "developer" {
                    let t = join_text(item.get("content").unwrap_or(&Value::Null), &["text", "input_text", "output_text"]);
                    if !t.is_empty() {
                        system.push(t);
                    }
                } else {
                    content_parts(&mut c, role, item.get("content").unwrap_or(&Value::Null));
                }
            }
            "function_call" => {
                let args = item.get("arguments").cloned().unwrap_or(json!("{}"));
                c.function_call(call_id, s(item, "name"), &args);
            }
            "custom_tool_call" => c.function_call(call_id, s(item, "name"), &json!({"input": s(item, "input")})),
            "function_call_output" | "custom_tool_call_output" => {
                let (text, images) = output_to_text(item.get("output").unwrap_or(&Value::Null));
                c.function_response(s(item, "call_id"), &text, None, &images);
            }
            "reasoning" => {
                let summary = join_text(item.get("summary").unwrap_or(&Value::Null), &["summary_text", "text"]);
                c.model_thought(&summary, None);
            }
            _ => {}
        }
    }
    let mut req = Map::new();
    req.insert("contents".into(), Value::Array(c.build()));
    if !system.is_empty() {
        req.insert("systemInstruction".into(), json!({"role": "user", "parts": [{"text": system.join("\n\n")}]}));
    }
    let mut decls = Vec::new();
    for t in payload.get("tools").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let name = s(t, "name");
        if name.is_empty() {
            // Chat-style nested {"type":"function","function":{...}} tolerated too.
            if let Some(f) = t.get("function").filter(|_| s(t, "type") == "function") {
                if !s(f, "name").is_empty() {
                    decls.push(schema::declaration(s(f, "name"), f.get("description").and_then(Value::as_str), f.get("parameters")));
                }
            }
            continue;
        }
        match s(t, "type") {
            "function" => decls.push(schema::declaration(name, t.get("description").and_then(Value::as_str), t.get("parameters"))),
            "custom" => {
                let mut desc = s(t, "description").to_string();
                if let Some(fmt) = t.get("format").filter(|f| !s(f, "definition").is_empty()) {
                    desc.push_str(&format!(
                        "\n\nThe `input` string must follow this {} grammar:\n{}",
                        s(fmt, "syntax"),
                        s(fmt, "definition")
                    ));
                }
                decls.push(schema::declaration(name, Some(&desc), Some(&custom_params())));
            }
            _ => {}
        }
    }
    if !decls.is_empty() {
        req.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    req.insert("generationConfig".into(), generation_config(slug));
    let seed = payload.get("prompt_cache_key").and_then(Value::as_str).map(str::to_string);
    (Value::Object(req), seed)
}

fn terminal(reason: Option<&str>) -> (&'static str, Value) {
    if reason == Some("MAX_TOKENS") {
        ("incomplete", json!({"reason": "max_output_tokens"}))
    } else if is_safety(reason) {
        ("incomplete", json!({"reason": "content_filter"}))
    } else {
        ("completed", Value::Null)
    }
}

fn usage_json(u: &Usage) -> Value {
    json!({
        "input_tokens": u.input_tokens,
        "input_tokens_details": {"cached_tokens": u.cached_tokens},
        "output_tokens": u.output_tokens,
        "output_tokens_details": {"reasoning_tokens": u.thoughts_tokens},
        "total_tokens": u.input_tokens + u.output_tokens,
    })
}

fn call_item(id: &str, name: &str, args: &Value, custom: &HashSet<String>) -> Value {
    if custom.contains(name) {
        let input = match args.get("input") {
            Some(Value::String(t)) => t.clone(),
            _ => compact(args),
        };
        json!({"type": "custom_tool_call", "id": new_id("ctc"), "call_id": id, "name": name, "input": input, "status": "completed"})
    } else {
        json!({"type": "function_call", "id": new_id("fc"), "call_id": id, "name": name, "arguments": compact(args), "status": "completed"})
    }
}

fn response(id: &str, model: &str, status: &str, output: Vec<Value>, usage: Value, incomplete: Value, error: Value) -> Value {
    json!({
        "id": id, "object": "response", "created_at": now_secs(), "status": status, "model": model,
        "output": output, "parallel_tool_calls": true, "tool_choice": "auto", "tools": [],
        "usage": usage, "incomplete_details": incomplete, "error": error, "metadata": {},
    })
}

pub fn collect(events: &[Ev], model: &str, custom: &HashSet<String>) -> Value {
    let mut output: Vec<Value> = Vec::new();
    let mut finish: Option<(&str, &Usage)> = None;
    for ev in events {
        match ev {
            Ev::Text(t) => match output.last_mut() {
                Some(last) if last["type"] == "message" => {
                    let cur = last["content"][0]["text"].as_str().unwrap_or("").to_string();
                    last["content"][0]["text"] = json!(cur + t);
                }
                _ => output.push(json!({"type": "message", "id": new_id("msg"), "status": "completed", "role": "assistant",
                    "content": [{"type": "output_text", "text": t, "annotations": []}]})),
            },
            Ev::Thinking { text, .. } => match output.last_mut() {
                Some(last) if last["type"] == "reasoning" => {
                    let cur = last["summary"][0]["text"].as_str().unwrap_or("").to_string();
                    last["summary"][0]["text"] = json!(cur + text);
                }
                _ if !text.is_empty() => output.push(json!({"type": "reasoning", "id": new_id("rs"),
                    "summary": [{"type": "summary_text", "text": text}]})),
                _ => {}
            },
            Ev::ToolCall { id, name, args } => output.push(call_item(id, name, args, custom)),
            Ev::Finish { reason, usage } => finish = Some((reason, usage)),
        }
    }
    let (status, incomplete) = terminal(finish.map(|f| f.0));
    let default = Usage::default();
    response(&new_id("resp"), model, status, output, usage_json(finish.map(|f| f.1).unwrap_or(&default)), incomplete, Value::Null)
}

struct OpenItem {
    item: Value,
    index: usize,
    text: String,
}

/// Upstream events -> Responses API SSE (the subset Codex consumes).
pub struct StreamWriter {
    model: String,
    custom: HashSet<String>,
    id: String,
    seq: u64,
    next_index: usize,
    open: Option<OpenItem>,
    done: Vec<Value>,
}

impl StreamWriter {
    pub fn new(model: &str, custom: HashSet<String>) -> Self {
        StreamWriter { model: model.into(), custom, id: new_id("resp"), seq: 0, next_index: 0, open: None, done: Vec::new() }
    }

    fn ev(&mut self, kind: &str, data: Value) -> Bytes {
        self.seq += 1;
        let mut obj = json!({"type": kind, "sequence_number": self.seq});
        if let (Some(o), Value::Object(d)) = (obj.as_object_mut(), data) {
            for (k, v) in d {
                o.insert(k, v);
            }
        }
        sse(Some(kind), &obj)
    }

    pub fn start(&mut self) -> Vec<Bytes> {
        let r = response(&self.id, &self.model, "in_progress", vec![], Value::Null, Value::Null, Value::Null);
        vec![self.ev("response.created", json!({"response": r.clone()})), self.ev("response.in_progress", json!({"response": r}))]
    }

    fn close(&mut self) -> Vec<Bytes> {
        let Some(OpenItem { mut item, index, text }) = self.open.take() else { return vec![] };
        let id = item["id"].clone();
        let mut out = Vec::new();
        if item["type"] == "message" {
            let part = json!({"type": "output_text", "text": text, "annotations": []});
            out.push(self.ev("response.output_text.done", json!({"item_id": id, "output_index": index, "content_index": 0, "text": text})));
            out.push(self.ev("response.content_part.done", json!({"item_id": id, "output_index": index, "content_index": 0, "part": part})));
            item["content"] = json!([part]);
        } else {
            let part = json!({"type": "summary_text", "text": text});
            out.push(self.ev("response.reasoning_summary_text.done", json!({"item_id": id, "output_index": index, "summary_index": 0, "text": text})));
            out.push(self.ev("response.reasoning_summary_part.done", json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part})));
            item["summary"] = json!([part]);
        }
        item["status"] = json!("completed");
        out.push(self.ev("response.output_item.done", json!({"output_index": index, "item": item.clone()})));
        self.done.push(item);
        out
    }

    fn open_item(&mut self, item: Value) -> Vec<Bytes> {
        let mut out = self.close();
        let index = self.next_index;
        self.next_index += 1;
        let id = item["id"].clone();
        out.push(self.ev("response.output_item.added", json!({"output_index": index, "item": item.clone()})));
        if item["type"] == "message" {
            out.push(self.ev("response.content_part.added", json!({"item_id": id, "output_index": index, "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []}})));
        } else {
            out.push(self.ev("response.reasoning_summary_part.added", json!({"item_id": id, "output_index": index, "summary_index": 0,
                "part": {"type": "summary_text", "text": ""}})));
        }
        self.open = Some(OpenItem { item, index, text: String::new() });
        out
    }

    fn open_type(&self) -> Option<String> {
        self.open.as_ref().map(|o| o.item["type"].as_str().unwrap_or("").to_string())
    }

    pub fn feed(&mut self, ev: &Ev) -> Vec<Bytes> {
        let mut out = Vec::new();
        match ev {
            Ev::Text(t) => {
                if self.open_type().as_deref() != Some("message") {
                    out.extend(self.open_item(json!({"type": "message", "id": new_id("msg"), "status": "in_progress", "role": "assistant", "content": []})));
                }
                let o = self.open.as_mut().unwrap();
                o.text.push_str(t);
                let (id, index) = (o.item["id"].clone(), o.index);
                out.push(self.ev("response.output_text.delta", json!({"item_id": id, "output_index": index, "content_index": 0, "delta": t})));
            }
            Ev::Thinking { text, .. } if !text.is_empty() => {
                if self.open_type().as_deref() != Some("reasoning") {
                    out.extend(self.open_item(json!({"type": "reasoning", "id": new_id("rs"), "summary": []})));
                }
                let o = self.open.as_mut().unwrap();
                o.text.push_str(text);
                let (id, index) = (o.item["id"].clone(), o.index);
                out.push(self.ev("response.reasoning_summary_text.delta", json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": text})));
            }
            Ev::Thinking { .. } => {}
            Ev::ToolCall { id, name, args } => {
                out.extend(self.close());
                let item = call_item(id, name, args, &self.custom);
                let index = self.next_index;
                self.next_index += 1;
                let iid = item["id"].clone();
                if item["type"] == "custom_tool_call" {
                    let mut added = item.clone();
                    added["input"] = json!("");
                    added["status"] = json!("in_progress");
                    out.push(self.ev("response.output_item.added", json!({"output_index": index, "item": added})));
                    out.push(self.ev("response.custom_tool_call_input.delta", json!({"item_id": iid, "output_index": index, "delta": item["input"]})));
                    out.push(self.ev("response.custom_tool_call_input.done", json!({"item_id": iid, "output_index": index, "input": item["input"]})));
                } else {
                    let mut added = item.clone();
                    added["arguments"] = json!("");
                    added["status"] = json!("in_progress");
                    out.push(self.ev("response.output_item.added", json!({"output_index": index, "item": added})));
                    out.push(self.ev("response.function_call_arguments.delta", json!({"item_id": iid, "output_index": index, "delta": item["arguments"]})));
                    out.push(self.ev("response.function_call_arguments.done", json!({"item_id": iid, "output_index": index, "arguments": item["arguments"]})));
                }
                out.push(self.ev("response.output_item.done", json!({"output_index": index, "item": item.clone()})));
                self.done.push(item);
            }
            Ev::Finish { reason, usage } => {
                out.extend(self.close());
                let (status, incomplete) = terminal(Some(reason));
                let r = response(&self.id, &self.model, status, self.done.clone(), usage_json(usage), incomplete, Value::Null);
                let kind = if status == "completed" { "response.completed" } else { "response.incomplete" };
                out.push(self.ev(kind, json!({"response": r})));
            }
        }
        out
    }

    pub fn error(&mut self, err: &UpstreamError) -> Vec<Bytes> {
        let code = error_body(err.status, &err.message)["error"]["code"].clone();
        let r = response(&self.id, &self.model, "failed", self.done.clone(), Value::Null, Value::Null,
            json!({"code": code, "message": err.message}));
        vec![self.ev("response.failed", json!({"response": r}))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_codex_style() {
        let sigs = SigCache::new(10);
        let p = json!({
            "model": "gemini-4-hydrogen-medium", "instructions": "You are a coding agent.", "prompt_cache_key": "pk",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "do it"},
                    {"type": "input_image", "image_url": "data:image/png;base64,QUJD"}]},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "plan"}]},
                {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{\"cmd\":[\"ls\"]}"},
                {"type": "function_call_output", "call_id": "c1", "output": "a.txt"},
                {"type": "custom_tool_call", "call_id": "c2", "name": "apply_patch", "input": "*** Begin Patch"},
                {"type": "custom_tool_call_output", "call_id": "c2", "output": "ok"}
            ],
            "tools": [
                {"type": "function", "name": "shell", "parameters": {"type": "object", "properties": {"cmd": {"type": "array", "items": {"type": "string"}}}}},
                {"type": "custom", "name": "apply_patch", "description": "patch", "format": {"type": "grammar", "syntax": "lark", "definition": "start: x"}}
            ]
        });
        let (r, seed) = prepare(&p, "gemini-4-hydrogen-medium", &sigs);
        assert_eq!(seed.as_deref(), Some("pk"));
        assert_eq!(r["systemInstruction"]["parts"][0]["text"], "You are a coding agent.\n\ndev");
        let c = r["contents"].as_array().unwrap();
        assert_eq!(c[0]["parts"][1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(c[1]["parts"][0]["thought"], true);
        assert_eq!(c[1]["parts"][1]["functionCall"]["args"]["cmd"][0], "ls");
        assert_eq!(c[3]["parts"][0]["functionCall"]["args"]["input"], "*** Begin Patch");
        assert_eq!(c[4]["parts"][0]["functionResponse"]["name"], "apply_patch");
        let decls = r["tools"][0]["functionDeclarations"].as_array().unwrap();
        assert!(decls[1]["description"].as_str().unwrap().contains("lark grammar"));
    }

    #[test]
    fn stream_custom_tool_and_reasoning() {
        let custom: HashSet<String> = ["apply_patch".to_string()].into();
        let mut w = StreamWriter::new("m", custom);
        let mut out = w.start();
        out.extend(w.feed(&Ev::Thinking { text: "plan".into(), signature: None }));
        out.extend(w.feed(&Ev::Text("hi".into())));
        out.extend(w.feed(&Ev::ToolCall { id: "c".into(), name: "apply_patch".into(), args: json!({"input": "P"}) }));
        out.extend(w.feed(&Ev::Finish { reason: "STOP".into(), usage: Usage::default() }));
        let s: String = out.iter().map(|b| String::from_utf8_lossy(b).to_string()).collect();
        for e in ["response.created", "response.reasoning_summary_text.delta", "response.output_text.delta",
                  "response.custom_tool_call_input.done", "response.completed"] {
            assert!(s.contains(&format!("event: {e}\n")), "{e}");
        }
        let last = s.trim_end().lines().last().unwrap();
        let v: Value = serde_json::from_str(last.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(v["response"]["output"].as_array().unwrap().len(), 3);
        assert_eq!(v["response"]["output"][2]["input"], "P");
    }
}
