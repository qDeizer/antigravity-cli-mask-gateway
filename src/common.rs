//! Small helpers shared by the protocol translators.

use bytes::Bytes;
use serde_json::Value;

pub const SAFETY_REASONS: &[&str] =
    &["SAFETY", "RECITATION", "PROHIBITED_CONTENT", "BLOCKLIST", "SPII", "IMAGE_SAFETY"];

pub fn is_safety(reason: Option<&str>) -> bool {
    reason.map(|r| SAFETY_REASONS.contains(&r)).unwrap_or(false)
}

pub fn new_id(prefix: &str) -> String {
    let u = uuid::Uuid::new_v4().simple().to_string();
    format!("{}_{}", prefix, &u[..24])
}

pub fn compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
}

pub fn sse(event: Option<&str>, data: &Value) -> Bytes {
    let body = compact(data);
    match event {
        Some(e) => Bytes::from(format!("event: {e}\ndata: {body}\n\n")),
        None => Bytes::from(format!("data: {body}\n\n")),
    }
}

/// Rough token estimate (~4 characters per token); no tokenizer upstream.
pub fn estimate_tokens(text: &str) -> u64 {
    let n = text.chars().count() as u64;
    if n == 0 {
        0
    } else {
        (n + 3) / 4
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Concatenate text from a list of content blocks (or return a string).
pub fn join_text(content: &Value, kinds: &[&str]) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out: Vec<String> = Vec::new();
            for it in items {
                match it {
                    Value::String(s) => out.push(s.clone()),
                    Value::Object(o) => {
                        let t = o.get("type").and_then(Value::as_str).unwrap_or("text");
                        if kinds.contains(&t) {
                            if let Some(x) = o.get("text").and_then(Value::as_str) {
                                out.push(x.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            out.into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

/// 'data:image/png;base64,XXX' -> (mime, data)
pub fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (head, data) = rest.split_once(";base64,")?;
    let mime = if head.is_empty() { "application/octet-stream" } else { head };
    Some((mime.to_string(), data.to_string()))
}

/// image_url may be a string or {"url": ...}
pub fn image_url(part: &Value) -> String {
    match part.get("image_url") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) => o.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
        _ => String::new(),
    }
}

/// Redact bearer tokens from log lines.
pub fn redact(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    loop {
        let b = rest.find("Bearer ");
        let y = rest.find("ya29.");
        let (idx, skip) = match (b, y) {
            (Some(b), Some(y)) if y < b => (y, 0),
            (Some(b), _) => (b, 7),
            (None, Some(y)) => (y, 0),
            (None, None) => break,
        };
        out.push_str(&rest[..idx + skip]);
        out.push_str("[REDACTED]");
        let tail = &rest[idx + skip..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redacts() {
        assert_eq!(redact("x Bearer abc.def y"), "x Bearer [REDACTED] y");
        assert_eq!(redact("tok ya29.A0b_c-d end"), "tok [REDACTED] end");
    }
    #[test]
    fn data_url() {
        assert_eq!(parse_data_url("data:image/png;base64,QUJD"), Some(("image/png".into(), "QUJD".into())));
        assert_eq!(parse_data_url("https://x"), None);
    }
}
