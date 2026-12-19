//! JSON Schema (OpenAI/Anthropic tool parameters) -> Gemini function schema.

use serde_json::{json, Map, Value};

const MAX_DEPTH: usize = 24;
const SCALAR_KEYS: &[&str] = &[
    "description", "format", "nullable", "minItems", "maxItems", "minimum", "maximum", "minLength",
    "maxLength", "pattern", "title",
];

fn gtype_of(t: &str) -> String {
    match t.to_ascii_lowercase().as_str() {
        "object" => "OBJECT".into(),
        "string" => "STRING".into(),
        "boolean" => "BOOLEAN".into(),
        "array" => "ARRAY".into(),
        "number" => "NUMBER".into(),
        "integer" => "INTEGER".into(),
        "null" => "NULL".into(),
        _ => t.to_ascii_uppercase(),
    }
}

fn typed_ok(key: &str, gtype: &str) -> bool {
    match key {
        "pattern" | "minLength" | "maxLength" => gtype == "STRING",
        "minimum" | "maximum" => gtype == "NUMBER" || gtype == "INTEGER",
        "minItems" | "maxItems" => gtype == "ARRAY",
        _ => true,
    }
}

fn format_ok(fmt: &str, gtype: &str) -> bool {
    match gtype {
        "STRING" => fmt == "enum" || fmt == "date-time",
        "NUMBER" => fmt == "float" || fmt == "double",
        "INTEGER" => fmt == "int32" || fmt == "int64",
        _ => false,
    }
}

fn enum_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "true".into() } else { "false".into() },
        Value::Number(n) => {
            // Python str(): ints as ints, floats with a decimal point.
            if n.is_f64() {
                let f = n.as_f64().unwrap();
                if f.fract() == 0.0 && f.abs() < 1e16 { format!("{:.1}", f) } else { f.to_string() }
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

fn resolve_ref<'a>(root: &'a Value, r: &str) -> Option<&'a Value> {
    let path = r.strip_prefix("#/")?;
    let mut node = root;
    for piece in path.split('/') {
        let piece = piece.replace("~1", "/").replace("~0", "~");
        node = node.as_object()?.get(&piece)?;
    }
    if node.is_object() { Some(node) } else { None }
}

/// Convert a JSON Schema fragment to the Gemini `parameters` dialect.
pub fn to_gemini(schema: &Value, root: &Value, depth: usize) -> Value {
    let Some(sm) = schema.as_object() else { return json!({"type": "STRING"}) };
    if depth > MAX_DEPTH {
        return json!({"type": "OBJECT"});
    }

    if let Some(r) = sm.get("$ref").and_then(Value::as_str) {
        return match resolve_ref(root, r) {
            Some(target) => {
                let mut merged = target.as_object().cloned().unwrap_or_default();
                for (k, v) in sm {
                    if k != "$ref" {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                to_gemini(&Value::Object(merged), root, depth + 1)
            }
            None => json!({"type": "OBJECT"}),
        };
    }

    if let Some(Value::Array(all_of)) = sm.get("allOf") {
        if !all_of.is_empty() {
            let mut merged: Map<String, Value> =
                sm.iter().filter(|(k, _)| k.as_str() != "allOf").map(|(k, v)| (k.clone(), v.clone())).collect();
            for sub in all_of {
                let sub = match sub.get("$ref").and_then(Value::as_str) {
                    Some(r) => resolve_ref(root, r).cloned().unwrap_or(json!({})),
                    None => sub.clone(),
                };
                let Some(so) = sub.as_object() else { continue };
                for (k, v) in so {
                    if k == "properties" && v.is_object() {
                        let mut props = merged.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
                        for (pk, pv) in v.as_object().unwrap() {
                            props.insert(pk.clone(), pv.clone());
                        }
                        merged.insert("properties".into(), Value::Object(props));
                    } else if k == "required" && v.is_array() {
                        let mut req: Vec<Value> =
                            merged.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
                        for x in v.as_array().unwrap() {
                            if !req.contains(x) {
                                req.push(x.clone());
                            }
                        }
                        merged.insert("required".into(), Value::Array(req));
                    } else if !merged.contains_key(k) {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
            return to_gemini(&Value::Object(merged), root, depth + 1);
        }
    }

    let mut out = Map::new();
    let mut nullable = false;
    let mut gtype: Option<String> = match sm.get("type") {
        Some(Value::Array(kinds)) => {
            let non_null: Vec<&str> = kinds.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect();
            nullable = non_null.len() != kinds.len();
            Some(gtype_of(non_null.first().copied().unwrap_or("string")))
        }
        Some(Value::String(t)) => Some(gtype_of(t)),
        _ => None,
    };

    let variants = sm.get("anyOf").or_else(|| sm.get("oneOf")).and_then(Value::as_array);
    if let Some(variants) = variants {
        if !variants.is_empty() {
            let non_null: Vec<&Value> =
                variants.iter().filter(|v| v.get("type").and_then(Value::as_str) != Some("null")).collect();
            if non_null.len() != variants.len() {
                nullable = true;
            }
            if non_null.len() == 1 && gtype.is_none() {
                let mut inner = to_gemini(non_null[0], root, depth + 1);
                if let Some(io) = inner.as_object_mut() {
                    for key in ["description", "title"] {
                        if let Some(v) = sm.get(key) {
                            if !io.contains_key(key) {
                                io.insert(key.into(), v.clone());
                            }
                        }
                    }
                    if nullable {
                        io.insert("nullable".into(), Value::Bool(true));
                    }
                }
                return inner;
            }
            if !non_null.is_empty() {
                out.insert(
                    "anyOf".into(),
                    Value::Array(non_null.iter().map(|v| to_gemini(v, root, depth + 1)).collect()),
                );
            }
        }
    }

    if let Some(c) = sm.get("const") {
        out.insert("enum".into(), json!([enum_str(c)]));
        if gtype.is_none() {
            gtype = Some("STRING".into());
        }
    } else if let Some(Value::Array(values)) = sm.get("enum") {
        let kept: Vec<&Value> = values.iter().filter(|v| !v.is_null()).collect();
        if kept.len() != values.len() {
            nullable = true;
        }
        out.insert("enum".into(), Value::Array(kept.iter().map(|v| Value::String(enum_str(v))).collect()));
    }

    if gtype.is_none() && !out.contains_key("anyOf") {
        gtype = Some(
            if sm.contains_key("properties") {
                "OBJECT"
            } else if sm.contains_key("items") {
                "ARRAY"
            } else if out.contains_key("enum") {
                "STRING"
            } else if depth > 0 {
                "STRING"
            } else {
                "OBJECT"
            }
            .into(),
        );
    }
    if out.contains_key("enum") {
        gtype = Some("STRING".into());
        if out["enum"].as_array().map(|a| a.is_empty()).unwrap_or(false) {
            out.remove("enum");
        }
    }
    if gtype.as_deref() == Some("NULL") {
        gtype = Some("STRING".into());
        nullable = true;
    }
    if let Some(t) = &gtype {
        out.insert("type".into(), Value::String(t.clone()));
    }
    let gt = gtype.clone().unwrap_or_default();

    for key in SCALAR_KEYS {
        if let Some(v) = sm.get(*key) {
            if !out.contains_key(*key) {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    let typed: Vec<String> = out.keys().filter(|k| !typed_ok(k, &gt)).cloned().collect();
    for k in typed {
        out.remove(&k);
    }
    if let Some(f) = out.get("format").and_then(Value::as_str).map(str::to_string) {
        if !format_ok(&f, &gt) {
            out.remove("format");
        }
    } else if out.contains_key("format") {
        out.remove("format");
    }
    if nullable {
        out.insert("nullable".into(), Value::Bool(true));
    }

    if gt == "OBJECT" {
        if let Some(Value::Object(props)) = sm.get("properties") {
            let mut p = Map::new();
            for (name, sub) in props {
                p.insert(name.clone(), to_gemini(sub, root, depth + 1));
            }
            if let Some(Value::Array(req)) = sm.get("required") {
                let keep: Vec<Value> = req
                    .iter()
                    .filter(|r| r.as_str().map(|s| p.contains_key(s)).unwrap_or(false))
                    .cloned()
                    .collect();
                if !keep.is_empty() {
                    out.insert("required".into(), Value::Array(keep));
                }
            }
            // keep "properties" before "required" in insertion order (wire.rs reorders anyway)
            out.insert("properties".into(), Value::Object(p));
        }
    } else if gt == "ARRAY" {
        let items = match sm.get("items") {
            Some(Value::Array(a)) => a.first().cloned().unwrap_or(json!({})),
            Some(v @ Value::Object(_)) => v.clone(),
            _ => json!({}),
        };
        let mut it = to_gemini(&items, root, depth + 1);
        if let Some(io) = it.as_object_mut() {
            if !io.contains_key("type") && !io.contains_key("anyOf") {
                io.insert("type".into(), Value::String("STRING".into()));
            }
        }
        out.insert("items".into(), it);
    }
    Value::Object(out)
}

pub fn declaration(name: &str, description: Option<&str>, parameters: Option<&Value>) -> Value {
    let default = json!({"type": "object"});
    let p = match parameters {
        Some(v) if v.is_object() => v,
        _ => &default,
    };
    let mut params = to_gemini(p, p, 0);
    if params.get("type").and_then(Value::as_str) != Some("OBJECT") {
        params = json!({"type": "OBJECT", "properties": {"value": params}});
    }
    json!({"name": name, "description": description.unwrap_or(""), "parameters": params})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_basic_schema() {
        let s = json!({
            "type": "object", "additionalProperties": false, "$schema": "x",
            "properties": {
                "path": {"type": "string", "description": "p", "format": "uri"},
                "n": {"type": ["integer", "null"], "minimum": 1},
                "mode": {"enum": ["a", "b", null]},
                "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                "ref": {"$ref": "#/$defs/R"},
                "u": {"anyOf": [{"type": "string"}, {"type": "null"}]}
            },
            "required": ["path", "missing"],
            "$defs": {"R": {"type": "object", "properties": {"x": {"const": 3}}}}
        });
        let g = to_gemini(&s, &s, 0);
        assert_eq!(g["type"], "OBJECT");
        assert!(g.get("additionalProperties").is_none());
        assert_eq!(g["required"], json!(["path"]));
        let p = &g["properties"];
        assert_eq!(p["path"], json!({"type": "STRING", "description": "p"}));
        assert_eq!(p["n"], json!({"type": "INTEGER", "minimum": 1, "nullable": true}));
        assert_eq!(p["mode"], json!({"enum": ["a", "b"], "type": "STRING", "nullable": true}));
        assert_eq!(p["tags"]["items"], json!({"type": "STRING"}));
        assert_eq!(p["ref"]["properties"]["x"], json!({"enum": ["3"], "type": "STRING"}));
        assert_eq!(p["u"], json!({"type": "STRING", "nullable": true}));
    }

    #[test]
    fn non_object_params_are_wrapped() {
        let d = declaration("f", None, Some(&json!({"type": "string"})));
        assert_eq!(d["parameters"]["type"], "OBJECT");
        assert_eq!(d["parameters"]["properties"]["value"]["type"], "STRING");
    }
}
