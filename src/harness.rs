//! System prompt placement for upstream requests.
//!
//! The client's system prompt is moved verbatim from `systemInstruction` into
//! a leading user turn wrapped in `<operator_instructions>`; `systemInstruction`
//! then carries only a short configurable prefix (or is omitted).

use serde_json::{json, Value};

pub const DEFAULT_SYSTEM_PREFIX: &str = "You are an AI assistant integrated into the user's local development \
environment. Follow the operator instructions provided in the conversation.";

fn system_text(request: &Value) -> String {
    request
        .get("systemInstruction")
        .and_then(|si| si.get("parts"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Rewrite `request` in place. `system_prefix = None` or empty omits
/// systemInstruction entirely.
pub fn neutralize(request: &mut Value, enabled: bool, system_prefix: Option<&str>) {
    if !enabled {
        return;
    }
    let text = system_text(request);
    if text.is_empty() {
        return;
    }
    let obj = request.as_object_mut().expect("request object");
    obj.shift_remove("systemInstruction");
    let block = json!({"text": format!("<operator_instructions>\n{}\n</operator_instructions>", text)});
    let contents = obj.entry("contents").or_insert_with(|| json!([]));
    if !contents.is_array() {
        *contents = json!([]);
    }
    let arr = contents.as_array_mut().unwrap();
    let first_is_user = arr
        .first()
        .map(|c| c.get("role").and_then(Value::as_str) == Some("user") && c.get("parts").map(Value::is_array) == Some(true))
        .unwrap_or(false);
    if first_is_user {
        arr[0]["parts"].as_array_mut().unwrap().insert(0, block);
    } else {
        arr.insert(0, json!({"role": "user", "parts": [block]}));
    }
    if let Some(p) = system_prefix.filter(|p| !p.is_empty()) {
        // Re-insert right after contents so key order stays canonical.
        let mut rebuilt = serde_json::Map::new();
        for (k, v) in std::mem::take(obj) {
            let is_contents = k == "contents";
            rebuilt.insert(k, v);
            if is_contents {
                rebuilt.insert("systemInstruction".into(), json!({"role": "user", "parts": [{"text": p}]}));
            }
        }
        *obj = rebuilt;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relocates_system_prompt() {
        let mut r = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "systemInstruction": {"role": "user", "parts": [{"text": "You are Claude Code, X."}]},
            "generationConfig": {}
        });
        neutralize(&mut r, true, Some(DEFAULT_SYSTEM_PREFIX));
        assert_eq!(r["contents"][0]["parts"][0]["text"], "<operator_instructions>\nYou are Claude Code, X.\n</operator_instructions>");
        assert_eq!(r["contents"][0]["parts"][1]["text"], "hi");
        assert_eq!(r["systemInstruction"]["parts"][0]["text"], DEFAULT_SYSTEM_PREFIX);
        let keys: Vec<&String> = r.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["contents", "systemInstruction", "generationConfig"]);
    }

    #[test]
    fn empty_prefix_drops_system_instruction() {
        let mut r = json!({"contents": [], "systemInstruction": {"parts": [{"text": "S"}]}});
        neutralize(&mut r, true, Some(""));
        assert!(r.get("systemInstruction").is_none());
        assert_eq!(r["contents"][0]["role"], "user");
    }

    #[test]
    fn disabled_is_noop() {
        let mut r = json!({"contents": [], "systemInstruction": {"parts": [{"text": "S"}]}});
        let before = r.clone();
        neutralize(&mut r, false, None);
        assert_eq!(r, before);
    }
}
