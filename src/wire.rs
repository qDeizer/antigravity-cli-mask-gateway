//! Byte-exact serialization of the upstream body, as antigravity-cli emits it.
//!
//! agy marshals its request with Go `protojson`. Measured against captured
//! traffic (tests/fixtures/agy_flows.json.gz, 27 bodies reproduced byte for byte):
//!
//! * separators are `", "` between members and `":"` after keys;
//! * message fields are emitted in proto declaration order;
//! * map fields (`labels`, schema `properties`) and `google.protobuf.Struct`
//!   values (`functionCall.args`, `functionResponse.response`) have sorted keys
//!   (recursively for Structs);
//! * int64 fields are JSON strings; doubles use Go's shortest formatting;
//! * zero-valued scalars, empty repeated fields and empty maps are omitted;
//! * strings are raw UTF-8 (only `"`, `\` and control characters escaped).

use serde_json::{Map, Value};

/// Output token tree (keeps member order exactly as built).
#[derive(Debug, Clone)]
pub enum Out {
    Raw(String),
    Str(String),
    Bool(bool),
    Null,
    Obj(Vec<(String, Out)>),
    Arr(Vec<Out>),
}

#[derive(Clone, Copy)]
enum F {
    Str,
    Bool,
    Enum,
    I32,
    I64,
    Double,
    Struct,
    Msg(&'static str),
    List(&'static F),
    Map(&'static F),
}

const S: F = F::Str;
const MSG_CONTENT: F = F::Msg("Content");
const MSG_PART: F = F::Msg("Part");
const MSG_TOOL: F = F::Msg("Tool");
const MSG_FDECL: F = F::Msg("FunctionDeclaration");
const MSG_SCHEMA: F = F::Msg("Schema");
const MSG_FRPART: F = F::Msg("FunctionResponsePart");

fn fields(mtype: &str) -> &'static [(&'static str, F)] {
    match mtype {
        "Envelope" => &[
            ("project", S),
            ("requestId", S),
            ("request", F::Msg("Request")),
            ("model", S),
            ("userAgent", S),
            ("requestType", S),
        ],
        "Request" => &[
            ("contents", F::List(&MSG_CONTENT)),
            ("systemInstruction", F::Msg("Content")),
            ("tools", F::List(&MSG_TOOL)),
            ("toolConfig", F::Msg("ToolConfig")),
            ("labels", F::Map(&S)),
            ("generationConfig", F::Msg("GenerationConfig")),
            ("sessionId", S),
        ],
        "Content" => &[("role", S), ("parts", F::List(&MSG_PART))],
        "Part" => &[
            ("text", S),
            ("thought", F::Bool),
            ("inlineData", F::Msg("Blob")),
            ("fileData", F::Msg("FileData")),
            ("functionCall", F::Msg("FunctionCall")),
            ("functionResponse", F::Msg("FunctionResponse")),
            ("thoughtSignature", S),
        ],
        "Blob" => &[("mimeType", S), ("data", S)],
        "FileData" => &[("mimeType", S), ("fileUri", S)],
        "FunctionCall" => &[("id", S), ("name", S), ("args", F::Struct)],
        "FunctionResponse" => &[
            ("id", S),
            ("name", S),
            ("response", F::Struct),
            ("parts", F::List(&MSG_FRPART)),
        ],
        "FunctionResponsePart" => &[("inlineData", F::Msg("Blob"))],
        "Tool" => &[("functionDeclarations", F::List(&MSG_FDECL))],
        "FunctionDeclaration" => &[
            ("name", S),
            ("description", S),
            ("parameters", F::Msg("Schema")),
        ],
        "Schema" => &[
            ("type", F::Enum),
            ("format", S),
            ("title", S),
            ("description", S),
            ("nullable", F::Bool),
            ("default", F::Struct),
            ("items", F::Msg("Schema")),
            ("minItems", F::I64),
            ("maxItems", F::I64),
            ("enum", F::List(&S)),
            ("properties", F::Map(&MSG_SCHEMA)),
            ("propertyOrdering", F::List(&S)),
            ("required", F::List(&S)),
            ("minProperties", F::I64),
            ("maxProperties", F::I64),
            ("minLength", F::I64),
            ("maxLength", F::I64),
            ("pattern", S),
            ("example", F::Struct),
            ("anyOf", F::List(&MSG_SCHEMA)),
            ("minimum", F::Double),
            ("maximum", F::Double),
        ],
        "ToolConfig" => &[("functionCallingConfig", F::Msg("FunctionCallingConfig"))],
        "FunctionCallingConfig" => &[("mode", F::Enum), ("allowedFunctionNames", F::List(&S))],
        "GenerationConfig" => &[
            ("stopSequences", F::List(&S)),
            ("temperature", F::Double),
            ("topP", F::Double),
            ("topK", F::Double),
            ("candidateCount", F::I32),
            ("maxOutputTokens", F::I32),
            ("thinkingConfig", F::Msg("ThinkingConfig")),
        ],
        "ThinkingConfig" => &[
            ("includeThoughts", F::Bool),
            ("thinkingBudget", F::I32),
            ("thinkingLevel", F::Enum),
        ],
        _ => &[],
    }
}

/// Fields with explicit presence: emitted even when zero/empty.
fn has_presence(mtype: &str, name: &str) -> bool {
    matches!(
        (mtype, name),
        ("Schema", "minimum")
            | ("Schema", "maximum")
            | ("Schema", "default")
            | ("Schema", "example")
            | ("FunctionCall", "args")
            | ("FunctionResponse", "response")
            | ("GenerationConfig", "temperature")
            | ("GenerationConfig", "topP")
            | ("GenerationConfig", "topK")
            | ("GenerationConfig", "maxOutputTokens")
            | ("ThinkingConfig", "includeThoughts")
            | ("ThinkingConfig", "thinkingBudget")
    )
}

/// Format a float64 exactly like Go's encoding/json / protojson.
pub fn go_float(x: f64) -> String {
    if x.is_nan() {
        return "\"NaN\"".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "\"Infinity\"".into() } else { "\"-Infinity\"".into() };
    }
    let a = x.abs();
    if a != 0.0 && (a < 1e-6 || a >= 1e21) {
        let s = format!("{:e}", x); // shortest round-trip mantissa, e.g. "1e-7", "1.5e21"
        let (mant, exp) = s.split_once('e').unwrap();
        let (neg, digits) = match exp.strip_prefix('-') {
            Some(d) => (true, d),
            None => (false, exp),
        };
        if neg {
            // Go writes e-07 and encoding/json trims it to e-7.
            format!("{}e-{}", mant, digits.trim_start_matches('0'))
        } else {
            format!("{}e+{:0>2}", mant, digits)
        }
    } else {
        // Rust's Display is shortest round-trip without exponent ("5", "0.1").
        format!("{}", x)
    }
}

fn number_out(n: &serde_json::Number) -> Out {
    if let Some(f) = n.as_f64() {
        Out::Raw(go_float(f))
    } else {
        Out::Raw(n.to_string())
    }
}

/// google.protobuf.Value: maps sorted, numbers as doubles.
pub fn struct_value(v: &Value) -> Out {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Out::Obj(keys.into_iter().map(|k| (k.clone(), struct_value(&m[k]))).collect())
        }
        Value::Array(a) => Out::Arr(a.iter().map(struct_value).collect()),
        Value::Number(n) => number_out(n),
        Value::String(s) => Out::Str(s.clone()),
        Value::Bool(b) => Out::Bool(*b),
        Value::Null => Out::Null,
    }
}

/// Plain pass-through (keeps object order); used for scalar fields.
fn plain(v: &Value) -> Out {
    match v {
        Value::Object(m) => Out::Obj(m.iter().map(|(k, x)| (k.clone(), plain(x))).collect()),
        Value::Array(a) => Out::Arr(a.iter().map(plain).collect()),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                Out::Raw(n.to_string())
            } else {
                number_out(n)
            }
        }
        Value::String(s) => Out::Str(s.clone()),
        Value::Bool(b) => Out::Bool(*b),
        Value::Null => Out::Null,
    }
}

fn is_zero(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
    }
}

fn field(ft: F, v: &Value) -> Out {
    match ft {
        F::List(inner) => match v {
            Value::Array(a) => Out::Arr(a.iter().map(|x| field(*inner, x)).collect()),
            _ => plain(v),
        },
        F::Map(inner) => match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                Out::Obj(keys.into_iter().map(|k| (k.clone(), field(*inner, &m[k]))).collect())
            }
            _ => plain(v),
        },
        F::Struct => struct_value(v),
        F::I64 => match v {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Out::Str(i.to_string())
                } else if let Some(u) = n.as_u64() {
                    Out::Str(u.to_string())
                } else {
                    let f = n.as_f64().unwrap_or(0.0);
                    if f.fract() == 0.0 && f.abs() < 9.2e18 {
                        Out::Str((f as i64).to_string())
                    } else {
                        number_out(n)
                    }
                }
            }
            _ => plain(v),
        },
        F::I32 => match v {
            Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 {
                    Out::Raw((f as i64).to_string())
                } else {
                    number_out(n)
                }
            }
            _ => plain(v),
        },
        F::Double => match v {
            Value::String(s) => match s.trim().parse::<f64>() {
                Ok(f) => Out::Raw(go_float(f)),
                Err(_) => Out::Str(s.clone()),
            },
            Value::Number(n) => number_out(n),
            _ => plain(v),
        },
        F::Msg(name) => message(name, v),
        F::Str | F::Bool | F::Enum => plain(v),
    }
}

/// Return `obj` normalized as protojson would emit message type `mtype`.
/// Unknown keys are kept after the known ones; keys starting with `_` are dropped.
pub fn message(mtype: &str, obj: &Value) -> Out {
    let m = match obj {
        Value::Object(m) => m,
        other => return plain(other),
    };
    let fs = fields(mtype);
    let mut out = Vec::new();
    for (name, ft) in fs {
        let Some(v) = m.get(*name) else { continue };
        if v.is_null() {
            continue;
        }
        if is_zero(v) && !has_presence(mtype, name) {
            continue;
        }
        out.push((name.to_string(), field(*ft, v)));
    }
    for (k, v) in m {
        if k.starts_with('_') || fs.iter().any(|(n, _)| n == k) {
            continue;
        }
        out.push((k.clone(), struct_value(v)));
    }
    Out::Obj(out)
}

fn emit_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn emit(v: &Out, out: &mut String) {
    match v {
        Out::Raw(s) => out.push_str(s),
        Out::Str(s) => emit_str(s, out),
        Out::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Out::Null => out.push_str("null"),
        Out::Obj(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                emit_str(k, out);
                out.push(':');
                emit(x, out);
            }
            out.push('}');
        }
        Out::Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                emit(x, out);
            }
            out.push(']');
        }
    }
}

pub fn dumps(v: &Out) -> Vec<u8> {
    let mut s = String::new();
    emit(v, &mut s);
    s.into_bytes()
}

/// Envelope JSON value -> exact JSON bytes agy would send.
pub fn encode_body(body: &Value) -> Vec<u8> {
    dumps(&message("Envelope", body))
}

/// Serialize a single Content the way it appears inside the body.
pub fn encode_content(content: &Value) -> Vec<u8> {
    dumps(&message("Content", content))
}

/// Helper: build an object Value from (key, value) pairs preserving order.
pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_float_formats() {
        assert_eq!(go_float(5.0), "5");
        assert_eq!(go_float(0.1), "0.1");
        assert_eq!(go_float(1e-7), "1e-7");
        assert_eq!(go_float(1.5e-10), "1.5e-10");
        assert_eq!(go_float(1e21), "1e+21");
        assert_eq!(go_float(1.5e22), "1.5e+22");
        assert_eq!(go_float(-2.5), "-2.5");
        assert_eq!(go_float(123456789.0), "123456789");
        assert_eq!(go_float(1e20), "100000000000000000000");
        assert_eq!(go_float(0.000001), "0.000001");
    }

    #[test]
    fn separators_and_struct_sorting() {
        let v: Value = serde_json::from_str(
            r#"{"role":"model","parts":[{"functionCall":{"name":"f","id":"1","args":{"b":1,"a":[2.0,"x"]}}}]}"#,
        )
        .unwrap();
        let s = String::from_utf8(encode_content(&v)).unwrap();
        assert_eq!(
            s,
            r#"{"role":"model", "parts":[{"functionCall":{"id":"1", "name":"f", "args":{"a":[2, "x"], "b":1}}}]}"#
        );
    }

    #[test]
    fn zero_values_omitted_and_presence_kept() {
        let v: Value = serde_json::from_str(
            r#"{"role":"","parts":[{"text":"","thought":false,"functionCall":{"name":"f","args":{}}}]}"#,
        )
        .unwrap();
        let s = String::from_utf8(encode_content(&v)).unwrap();
        assert_eq!(s, r#"{"parts":[{"functionCall":{"name":"f", "args":{}}}]}"#);
    }

    #[test]
    fn string_escaping_is_raw_utf8() {
        let v = serde_json::json!({"role":"user","parts":[{"text":"ğü <&> \"q\"\n\u{1}"}]});
        let s = String::from_utf8(encode_content(&v)).unwrap();
        assert_eq!(s, "{\"role\":\"user\", \"parts\":[{\"text\":\"ğü <&> \\\"q\\\"\\n\\u0001\"}]}");
    }
}
