//! Model catalog and request-name -> agy slug resolution.
//!
//! The catalog in use starts as the built-in copy of agy's own
//! `fetchAvailableModels` answer (antigravity-cli 1.5.32). `catalog::check`
//! replaces it with the live answer, so a model Google adds shows up without a
//! rebuild; the built-in copy stays the fallback while no fetch has succeeded.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, RwLock};

pub const DEFAULT_MODEL: &str = "gemini-4-hydrogen-medium";

/// Level used when a family name arrives without any effort.
pub const DEFAULT_LEVEL: &str = "medium";

#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub slug: String,
    /// agy's internal enum, sent verbatim as the `model_enum` request label.
    pub enum_name: String,
    pub display: String,
    pub max_output_tokens: u32,
    /// Listed in /v1/models (agy's agent-selectable models).
    pub listed: bool,
}

/// One selectable model whose thinking level comes from the request's effort
/// (`reasoning_effort` / `reasoning.effort` / `output_config.effort`) instead of
/// the name. `levels` is ascending; each `<base>-<level>` is a catalog slug.
#[derive(Debug, Clone, PartialEq)]
pub struct Family {
    pub base: String,
    pub display: String,
    pub levels: Vec<String>,
}

impl Family {
    /// Level for a family name that arrives without a usable effort.
    fn default_level(&self) -> String {
        if self.levels.iter().any(|l| l == DEFAULT_LEVEL) {
            DEFAULT_LEVEL.to_string()
        } else {
            self.levels.get(self.levels.len() / 2).cloned().unwrap_or_else(|| DEFAULT_LEVEL.to_string())
        }
    }
}

struct Spec {
    slug: &'static str,
    enum_name: &'static str,
    display: &'static str,
    max_output_tokens: u32,
    listed: bool,
}

const fn spec(slug: &'static str, enum_name: &'static str, display: &'static str, max_output_tokens: u32, listed: bool) -> Spec {
    Spec { slug, enum_name, display, max_output_tokens, listed }
}

/// Captured from `v1internal:fetchAvailableModels` (antigravity-cli 1.5.32).
/// Listed order = agy's "Recommended" agent model sort.
const BUILTIN: &[Spec] = &[
    spec("gemini-4-neon-high", "MODEL_PLACEHOLDER_M532", "Gemini 4 Neon (High)", 262144, true),
    spec("gemini-4-neon-xhigh", "MODEL_PLACEHOLDER_M535", "Gemini 4 Neon (XHigh)", 262144, true),
    spec("gemini-4-neon-medium", "MODEL_PLACEHOLDER_M533", "Gemini 4 Neon (Medium)", 262144, true),
    spec("gemini-4-neon-low", "MODEL_PLACEHOLDER_M534", "Gemini 4 Neon (Low)", 262144, true),
    spec("gemini-4-carbon-medium", "MODEL_PLACEHOLDER_M437", "Gemini 4 Carbon (Medium)", 262144, true),
    spec("gemini-4-carbon-high", "MODEL_PLACEHOLDER_M427", "Gemini 4 Carbon (High)", 262144, true),
    spec("gemini-4-carbon-low", "MODEL_PLACEHOLDER_M438", "Gemini 4 Carbon (Low)", 262144, true),
    spec("gemini-4-hydrogen-high", "MODEL_PLACEHOLDER_M525", "Gemini 4 Hydrogen (High)", 262144, true),
    spec("gemini-4-hydrogen-xhigh", "MODEL_PLACEHOLDER_M528", "Gemini 4 Hydrogen (XHigh)", 262144, true),
    spec("gemini-4-hydrogen-medium", "MODEL_PLACEHOLDER_M526", "Gemini 4 Hydrogen (Medium)", 262144, true),
    spec("gemini-4-hydrogen-low", "MODEL_PLACEHOLDER_M527", "Gemini 4 Hydrogen (Low)", 262144, true),
    spec("gemini-pro-orchestrator-neon", "MODEL_PLACEHOLDER_M537", "Orchestrator (Neon)", 262144, true),
    spec("gemini-pro-orchestrator", "MODEL_PLACEHOLDER_M667", "Orchestrator (Carbon)", 262144, true),
    spec("gemini-pro-orchestrator-argon", "MODEL_PLACEHOLDER_M681", "Orchestrator (Argon)", 65536, true),
    spec("claude-opus-5-5-low", "MODEL_PLACEHOLDER_M400", "Claude Opus 5.5 (Low)", 128000, true),
    spec("claude-opus-5-5-medium", "MODEL_PLACEHOLDER_M401", "Claude Opus 5.5 (Medium)", 128000, true),
    spec("claude-opus-5-5-high", "MODEL_PLACEHOLDER_M402", "Claude Opus 5.5 (High)", 128000, true),
    spec("claude-sonnet-5-5-low", "MODEL_PLACEHOLDER_M403", "Claude Sonnet 5.5 (Low)", 128000, true),
    spec("claude-sonnet-5-5-medium", "MODEL_PLACEHOLDER_M404", "Claude Sonnet 5.5 (Medium)", 128000, true),
    spec("claude-sonnet-5-5-high", "MODEL_PLACEHOLDER_M405", "Claude Sonnet 5.5 (High)", 128000, true),
    // Not in agy's agent picker, but valid upstream slugs (reachable by exact name / agy:<slug>).
    spec("gemini-4-hydrogen-tiered-high", "MODEL_PLACEHOLDER_M530", "Gemini 4 Hydrogen (High, tiered)", 262144, false),
    spec("gemini-4-hydrogen-tiered-xhigh", "MODEL_PLACEHOLDER_M531", "Gemini 4 Hydrogen (XHigh, tiered)", 262144, false),
    spec("gemini-flash-worker-agy", "MODEL_PLACEHOLDER_M669", "Gemini 4 Hydrogen (Orchestrator)", 262144, false),
    spec("gemini-3-flash", "MODEL_PLACEHOLDER_M18", "Gemini 3 Flash", 65536, false),
    spec("gemini-3.5-flash-lite", "MODEL_PLACEHOLDER_M198", "Gemini 3.5 Flash Lite", 65535, false),
    spec("gemini-3.1-flash-lite", "MODEL_PLACEHOLDER_M50", "Gemini 3.1 Flash Lite", 65535, false),
    spec("gemini-3.8-flash-tiered", "MODEL_PLACEHOLDER_M322", "Gemini 3.8 Flash (tiered)", 65536, false),
];

const BUILTIN_FAMILIES: &[(&str, &str, &[&str])] = &[
    ("gemini-4-neon", "Gemini 4 Neon", &["low", "medium", "high", "xhigh"]),
    ("gemini-4-carbon", "Gemini 4 Carbon", &["low", "medium", "high"]),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen", &["low", "medium", "high", "xhigh"]),
    ("claude-opus-5-5", "Claude Opus 5.5", &["low", "medium", "high"]),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5", &["low", "medium", "high"]),
];

/// Ascending order of agy's thinking suffixes; unknown suffixes sort last.
const LEVEL_ORDER: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

fn level_rank(level: &str) -> usize {
    LEVEL_ORDER.iter().position(|l| *l == level).unwrap_or(LEVEL_ORDER.len())
}

/// Models (listed ones first, in agy's agent sort) and effort families.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    pub models: Vec<ModelInfo>,
    pub families: Vec<Family>,
    /// True once it came from a live `fetchAvailableModels` answer.
    pub live: bool,
}

impl Catalog {
    pub fn builtin() -> Catalog {
        Catalog {
            models: BUILTIN
                .iter()
                .map(|s| ModelInfo {
                    slug: s.slug.into(),
                    enum_name: s.enum_name.into(),
                    display: s.display.into(),
                    max_output_tokens: s.max_output_tokens,
                    listed: s.listed,
                })
                .collect(),
            families: BUILTIN_FAMILIES
                .iter()
                .map(|(base, display, levels)| Family {
                    base: base.to_string(),
                    display: display.to_string(),
                    levels: levels.iter().map(|l| l.to_string()).collect(),
                })
                .collect(),
            live: false,
        }
    }

    /// Parse agy's `fetchAvailableModels` answer. Entries without a `model`
    /// enum are skipped; None when no usable model remains.
    pub fn from_available_models(v: &Value) -> Option<Catalog> {
        let entries = v.get("models")?.as_object()?;
        let mut sorted: Vec<&str> = Vec::new();
        for sort in v.get("agentModelSorts").and_then(Value::as_array).into_iter().flatten() {
            for group in sort.get("groups").and_then(Value::as_array).into_iter().flatten() {
                for id in group.get("modelIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    if entries.contains_key(id) && !sorted.contains(&id) {
                        sorted.push(id);
                    }
                }
            }
        }
        let listed: HashSet<&str> = sorted.iter().copied().collect();
        let rest = entries.keys().map(String::as_str).filter(|k| !listed.contains(k));
        let models: Vec<ModelInfo> = sorted
            .iter()
            .copied()
            .chain(rest)
            .filter_map(|slug| {
                let e = &entries[slug];
                let enum_name = e.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                let fallback = if is_claude(slug) { 128000 } else { 262144 };
                Some(ModelInfo {
                    slug: slug.to_string(),
                    enum_name: enum_name.to_string(),
                    display: e.get("displayName").and_then(Value::as_str).unwrap_or(slug).to_string(),
                    max_output_tokens: e.get("maxOutputTokens").and_then(Value::as_u64).map(|n| n.min(u32::MAX as u64) as u32).unwrap_or(fallback),
                    listed: listed.contains(slug),
                })
            })
            .collect();
        if models.is_empty() {
            return None;
        }
        let known: HashSet<&str> = models.iter().map(|m| m.slug.as_str()).collect();
        let grouped = v.get("groupedModels").and_then(Value::as_object).cloned().unwrap_or_else(Map::new);
        let mut families: Vec<Family> = grouped
            .iter()
            .filter_map(|(base, g)| {
                let mut levels: Vec<String> = g
                    .get("supportedThinkingLevels")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l.get("thinkingSuffix").and_then(Value::as_str))
                    .filter(|s| known.contains(format!("{base}-{s}").as_str()))
                    .map(str::to_string)
                    .collect();
                levels.dedup();
                levels.sort_by_key(|l| level_rank(l));
                (!levels.is_empty()).then(|| Family {
                    base: base.clone(),
                    display: g.get("displayName").and_then(Value::as_str).unwrap_or(base).to_string(),
                    levels,
                })
            })
            .collect();
        // Families follow the agent sort, like the levelled slugs they stand for.
        let position = |f: &Family| models.iter().position(|m| m.slug.rsplit_once('-').map(|(b, _)| b) == Some(f.base.as_str()));
        families.sort_by_key(|f| position(f).unwrap_or(usize::MAX));
        Some(Catalog { models, families, live: true })
    }

    pub fn info(&self, slug: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.slug == slug)
    }

    pub fn family(&self, base: &str) -> Option<&Family> {
        self.families.iter().find(|f| f.base == base)
    }

    /// The family a catalog slug belongs to (`gemini-4-neon-high` -> neon).
    fn family_of_slug(&self, slug: &str) -> Option<&Family> {
        let (base, level) = slug.rsplit_once('-')?;
        self.family(base).filter(|f| f.levels.iter().any(|l| l == level))
    }

    fn max_output_tokens(&self, slug: &str) -> u32 {
        match self.info(slug) {
            Some(m) => m.max_output_tokens,
            None if is_claude(slug) => 128000,
            None => 262144,
        }
    }

    fn entry(&self, m: &ModelInfo) -> Value {
        json!({
            "id": m.slug,
            "object": "model",
            "type": "model",
            "created": 0,
            "created_at": "2026-01-01T00:00:00Z",
            "owned_by": "antigravity",
            "display_name": m.display,
            "max_output_tokens": m.max_output_tokens,
        })
    }

    fn family_entry(&self, f: &Family) -> Value {
        let top = format!("{}-{}", f.base, f.levels.last().map(String::as_str).unwrap_or(DEFAULT_LEVEL));
        json!({
            "id": f.base,
            "object": "model",
            "type": "model",
            "created": 0,
            "created_at": "2026-01-01T00:00:00Z",
            "owned_by": "antigravity",
            "display_name": f.display,
            "max_output_tokens": self.max_output_tokens(&top),
            "reasoning_efforts": f.levels,
        })
    }

    /// A family is listed when one of its levels is agent-selectable.
    fn family_listed(&self, f: &Family) -> bool {
        f.levels.iter().any(|l| self.info(&format!("{}-{l}", f.base)).map(|m| m.listed).unwrap_or(false))
    }

    /// /v1/models body that satisfies both OpenAI and Anthropic list shapes.
    /// One entry per family (effort picks the level); levelled slugs stay callable but unlisted.
    pub fn json(&self) -> Value {
        let mut data: Vec<Value> = self.families.iter().filter(|f| self.family_listed(f)).map(|f| self.family_entry(f)).collect();
        data.extend(self.models.iter().filter(|m| m.listed && self.family_of_slug(&m.slug).is_none()).map(|m| self.entry(m)));
        let first = data.first().map(|d| d["id"].clone()).unwrap_or(Value::Null);
        let last = data.last().map(|d| d["id"].clone()).unwrap_or(Value::Null);
        json!({"object": "list", "data": data, "has_more": false, "first_id": first, "last_id": last})
    }

    pub fn model_json(&self, id: &str) -> Option<Value> {
        self.family(id).map(|f| self.family_entry(f)).or_else(|| self.info(id).map(|m| self.entry(m)))
    }
}

static CURRENT: LazyLock<RwLock<Arc<Catalog>>> = LazyLock::new(|| RwLock::new(Arc::new(Catalog::builtin())));

/// The catalog in use.
pub fn current() -> Arc<Catalog> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Put `next` in use; returns the slugs it adds and the slugs it drops.
pub fn install(next: Catalog) -> (Vec<String>, Vec<String>) {
    let mut cur = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    let had: HashSet<&str> = cur.models.iter().map(|m| m.slug.as_str()).collect();
    let has: HashSet<&str> = next.models.iter().map(|m| m.slug.as_str()).collect();
    let added = next.models.iter().filter(|m| !had.contains(m.slug.as_str())).map(|m| m.slug.clone()).collect();
    let dropped = cur.models.iter().filter(|m| !has.contains(m.slug.as_str())).map(|m| m.slug.clone()).collect();
    *cur = Arc::new(next);
    (added, dropped)
}

pub fn info(slug: &str) -> Option<ModelInfo> {
    current().info(slug).cloned()
}

pub fn family(base: &str) -> Option<Family> {
    current().family(base).cloned()
}

/// Harness effort -> one of the family's levels. Unknown or absent -> None.
/// none/minimal/low -> low, medium -> medium, high -> high,
/// xhigh/max/ultra -> the family's top level.
pub fn level_for_effort(f: &Family, effort: &str) -> Option<String> {
    let want = match effort.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "minimal" | "low" => "low",
        "medium" | "default" | "auto" => "medium",
        "high" => "high",
        "xhigh" | "max" | "ultra" => return f.levels.last().cloned(),
        _ => return None,
    };
    f.levels.iter().find(|l| *l == want).or_else(|| f.levels.last()).cloned()
}

/// The effort a request carries, in any of the three wire shapes.
pub fn request_effort(payload: &Value) -> Option<String> {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    s(payload.get("reasoning_effort"))
        .or_else(|| s(payload.get("reasoning").and_then(|r| r.get("effort"))))
        .or_else(|| s(payload.get("output_config").and_then(|o| o.get("effort"))))
}

/// Upstream thinkingLevel implied by the slug suffix (None if no suffix).
pub fn thinking_level(slug: &str) -> Option<&'static str> {
    match slug.rsplit('-').next()? {
        "low" => Some("LOW"),
        "medium" => Some("MEDIUM"),
        "high" => Some("HIGH"),
        "xhigh" => Some("XHIGH"),
        _ => None,
    }
}

pub fn is_gemini(slug: &str) -> bool {
    slug.starts_with("gemini-")
}

pub fn is_claude(slug: &str) -> bool {
    slug.starts_with("claude-")
}

/// agy's per-model maxOutputTokens constant (catalog; family default otherwise).
pub fn max_output_tokens(slug: &str) -> u32 {
    current().max_output_tokens(slug)
}

pub fn model_enum(slug: &str) -> Option<String> {
    current().info(slug).map(|m| m.enum_name.clone())
}

pub fn catalog_json() -> Value {
    current().json()
}

pub fn model_json(id: &str) -> Option<Value> {
    current().model_json(id)
}

/// Maps whatever name a harness sends to an upstream agy slug.
/// Order: `agy:<slug>` (verbatim) -> catalog slug -> user map -> `[1m]`-stripped
/// variants -> default.
#[derive(Clone)]
pub struct Resolver {
    pub default: String,
    pub mapping: HashMap<String, String>,
}

impl Resolver {
    pub fn new(default: String, mapping: HashMap<String, String>) -> Self {
        Resolver { default, mapping }
    }

    pub fn from_arg(default: String, model_map: Option<&str>) -> Result<Self, String> {
        let mut mapping = HashMap::new();
        if let Some(text) = model_map {
            let text = if text.trim_start().starts_with('{') {
                text.to_string()
            } else {
                std::fs::read_to_string(text).map_err(|e| format!("cannot read {text}: {e}"))?
            };
            let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            let obj = v.as_object().ok_or("--model-map must be a JSON object")?;
            for (k, v) in obj {
                let t = v.as_str().ok_or("--model-map values must be strings")?;
                mapping.insert(k.clone(), t.to_string());
            }
        }
        Ok(Resolver { default, mapping })
    }

    fn target(&self, t: &str) -> String {
        t.strip_prefix("agy:").unwrap_or(t).to_string()
    }

    /// Like `resolve`, but a family name (`gemini-4-neon`, optionally `[1m]`-suffixed or
    /// reached through the user map) picks its level from `effort`; levelled slugs stay as sent.
    pub fn resolve_with_effort(&self, name: &str, effort: Option<&str>) -> String {
        let trimmed = name.trim();
        let base = trimmed.split('[').next().unwrap_or(trimmed);
        let mapped = self.mapping.get(trimmed).or_else(|| self.mapping.get(base)).map(|t| self.target(t));
        let candidate = mapped.as_deref().unwrap_or(base);
        let candidate = candidate.strip_prefix("agy:").unwrap_or(candidate);
        if let Some(f) = family(candidate) {
            let level = effort.and_then(|e| level_for_effort(&f, e)).unwrap_or_else(|| f.default_level());
            return format!("{}-{level}", f.base);
        }
        self.resolve(name)
    }

    pub fn resolve(&self, name: &str) -> String {
        let name = name.trim();
        if let Some(rest) = name.strip_prefix("agy:") {
            return if rest.is_empty() { self.default.clone() } else { rest.to_string() };
        }
        if info(name).is_some() {
            return name.to_string();
        }
        if let Some(t) = self.mapping.get(name) {
            return self.target(t);
        }
        // Claude Code appends suffixes like "[1m]" to model names.
        let base = name.split('[').next().unwrap_or(name);
        if base != name {
            if let Some(t) = self.mapping.get(base) {
                return self.target(t);
            }
            if info(base).is_some() {
                return base.to_string();
            }
        }
        self.default.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_names() {
        let mut map = HashMap::new();
        map.insert("claude-sonnet-4-5".to_string(), "claude-sonnet-5-5-medium".to_string());
        let r = Resolver::new(DEFAULT_MODEL.into(), map);
        assert_eq!(r.resolve("gemini-4-neon-low"), "gemini-4-neon-low");
        assert_eq!(r.resolve("agy:foo-bar"), "foo-bar");
        assert_eq!(r.resolve("claude-sonnet-4-5"), "claude-sonnet-5-5-medium");
        assert_eq!(r.resolve("claude-sonnet-4-5[1m]"), "claude-sonnet-5-5-medium");
        assert_eq!(r.resolve("claude-opus-5-5-high[1m]"), "claude-opus-5-5-high");
        assert_eq!(r.resolve("gpt-4o"), DEFAULT_MODEL);
    }

    #[test]
    fn enums_and_limits() {
        assert_eq!(model_enum("gemini-4-hydrogen-medium").as_deref(), Some("MODEL_PLACEHOLDER_M526"));
        assert_eq!(model_enum("claude-sonnet-5-5-high").as_deref(), Some("MODEL_PLACEHOLDER_M405"));
        assert_eq!(max_output_tokens("claude-opus-5-5-medium"), 128000);
        assert_eq!(max_output_tokens("gemini-4-neon-high"), 262144);
        assert_eq!(thinking_level("gemini-4-neon-xhigh"), Some("XHIGH"));
        assert_eq!(thinking_level("gemini-3-flash"), None);
        // 5 families + 3 orchestrators (levelled slugs are callable but unlisted).
        let ids: Vec<String> = catalog_json()["data"].as_array().unwrap().iter()
            .map(|d| d["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids.len(), 8);
        assert!(ids.contains(&"gemini-4-neon".to_string()));
        assert!(ids.contains(&"gemini-pro-orchestrator".to_string()));
        assert!(!ids.iter().any(|i| i.ends_with("-low") || i.ends_with("-high")));
        assert_eq!(model_json("gemini-4-neon").unwrap()["max_output_tokens"], 262144);
        assert!(model_json("gemini-4-neon-low").is_some());
    }

    #[test]
    fn family_effort_mapping() {
        let r = Resolver::new(DEFAULT_MODEL.into(), HashMap::new());
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("low")), "gemini-4-neon-low");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("minimal")), "gemini-4-neon-low");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("none")), "gemini-4-neon-low");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("medium")), "gemini-4-neon-medium");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("high")), "gemini-4-neon-high");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("xhigh")), "gemini-4-neon-xhigh");
        assert_eq!(r.resolve_with_effort("gemini-4-neon", Some("max")), "gemini-4-neon-xhigh");
        assert_eq!(r.resolve_with_effort("gemini-4-carbon", Some("max")), "gemini-4-carbon-high");
        assert_eq!(r.resolve_with_effort("gemini-4-carbon", Some("xhigh")), "gemini-4-carbon-high");
        assert_eq!(r.resolve_with_effort("claude-opus-5-5", Some("ultra")), "claude-opus-5-5-high");
        assert_eq!(r.resolve_with_effort("gemini-4-hydrogen", None), "gemini-4-hydrogen-medium");
        assert_eq!(r.resolve_with_effort("gemini-4-hydrogen", Some("weird")), "gemini-4-hydrogen-medium");
        assert_eq!(r.resolve_with_effort("gemini-4-hydrogen[1m]", Some("HIGH")), "gemini-4-hydrogen-high");
        assert_eq!(r.resolve_with_effort("agy:gemini-4-neon", Some("low")), "gemini-4-neon-low");
        // Levelled names keep their level whatever the effort says.
        assert_eq!(r.resolve_with_effort("gemini-4-neon-high", Some("low")), "gemini-4-neon-high");
        assert_eq!(r.resolve_with_effort("gemini-pro-orchestrator", Some("high")), "gemini-pro-orchestrator");
        assert_eq!(r.resolve_with_effort("gpt-4o", Some("high")), DEFAULT_MODEL);
        let mut map = HashMap::new();
        map.insert("neon".to_string(), "gemini-4-neon".to_string());
        let r = Resolver::new(DEFAULT_MODEL.into(), map);
        assert_eq!(r.resolve_with_effort("neon", Some("high")), "gemini-4-neon-high");
    }

    #[test]
    fn effort_shapes() {
        assert_eq!(request_effort(&json!({"reasoning_effort": "high"})).as_deref(), Some("high"));
        assert_eq!(request_effort(&json!({"reasoning": {"effort": "low"}})).as_deref(), Some("low"));
        assert_eq!(request_effort(&json!({"output_config": {"effort": "max"}})).as_deref(), Some("max"));
        assert_eq!(request_effort(&json!({"model": "x"})), None);
    }

    fn available(extra: Value) -> Value {
        let mut v = json!({
            "models": {
                "gemini-4-neon-high": {"displayName": "Gemini 4 Neon (High)", "model": "MODEL_PLACEHOLDER_M532", "maxOutputTokens": 262144},
                "gemini-4-neon-low": {"displayName": "Gemini 4 Neon (Low)", "model": "MODEL_PLACEHOLDER_M534", "maxOutputTokens": 262144},
                "gemini-pro-orchestrator-argon": {"displayName": "Orchestrator (Argon)", "model": "MODEL_PLACEHOLDER_M681", "maxOutputTokens": 65536},
                "gemini-5-xenon-high": {"displayName": "Gemini 5 Xenon (High)", "model": "MODEL_PLACEHOLDER_M900", "maxOutputTokens": 524288},
                "gemini-5-xenon-low": {"displayName": "Gemini 5 Xenon (Low)", "model": "MODEL_PLACEHOLDER_M901"},
                "tab_flash_lite_preview": {"displayName": "Tab", "model": "MODEL_PLACEHOLDER_M2"},
                "no-enum": {"displayName": "Broken"}
            },
            "agentModelSorts": [{"displayName": "Recommended", "groups": [{"modelIds": [
                "gemini-5-xenon-high", "gemini-5-xenon-low", "gemini-4-neon-high", "gemini-4-neon-low", "gemini-pro-orchestrator-argon", "missing"]}]}],
            "groupedModels": {
                "gemini-4-neon": {"displayName": "Gemini 4 Neon", "supportedThinkingLevels": [
                    {"thinkingSuffix": "high"}, {"thinkingSuffix": "low"}, {"thinkingSuffix": "xhigh"}]},
                "gemini-5-xenon": {"displayName": "Gemini 5 Xenon", "supportedThinkingLevels": [
                    {"thinkingSuffix": "low"}, {"thinkingSuffix": "high"}]}
            }
        });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        v
    }

    #[test]
    fn live_catalog_parse() {
        let c = Catalog::from_available_models(&available(json!({}))).unwrap();
        assert!(c.live);
        // listed ones first in sort order, unknown sort ids and entries without an enum dropped
        let slugs: Vec<&str> = c.models.iter().map(|m| m.slug.as_str()).collect();
        assert_eq!(&slugs[..5], ["gemini-5-xenon-high", "gemini-5-xenon-low", "gemini-4-neon-high", "gemini-4-neon-low", "gemini-pro-orchestrator-argon"]);
        assert!(slugs.contains(&"tab_flash_lite_preview") && !slugs.contains(&"no-enum") && !slugs.contains(&"missing"));
        assert!(!c.info("tab_flash_lite_preview").unwrap().listed);
        assert_eq!(c.info("gemini-5-xenon-low").unwrap().max_output_tokens, 262144);
        // families: only levels that exist, ascending, in agent-sort order
        assert_eq!(c.families.len(), 2);
        assert_eq!(c.families[0].base, "gemini-5-xenon");
        assert_eq!(c.family("gemini-4-neon").unwrap().levels, ["low", "high"]);
        let ids: Vec<String> = c.json()["data"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, ["gemini-5-xenon", "gemini-4-neon", "gemini-pro-orchestrator-argon"]);
        assert_eq!(c.model_json("gemini-5-xenon").unwrap()["max_output_tokens"], 524288);
        // a family without "medium" defaults to its middle level
        assert_eq!(c.family("gemini-5-xenon").unwrap().default_level(), "high");
        assert!(Catalog::from_available_models(&json!({"models": {}})).is_none());
        assert!(Catalog::from_available_models(&json!({"x": 1})).is_none());
    }

    /// The parse of agy's real answer lists what the built-in copy lists.
    #[test]
    fn live_parse_matches_builtin_on_capture() {
        let Ok(path) = std::env::var("AGY_MODELS_CAPTURE") else {
            eprintln!("skipped: AGY_MODELS_CAPTURE not set");
            return;
        };
        let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let live = Catalog::from_available_models(&v).unwrap();
        let builtin = Catalog::builtin();
        assert_eq!(live.json()["data"], builtin.json()["data"]);
        assert_eq!(live.families, builtin.families);
        // Unlisted built-in names were annotated by hand ("..., tiered"); the rest is agy's.
        for m in &builtin.models {
            let l = live.info(&m.slug).unwrap_or_else(|| panic!("{} missing", m.slug));
            assert_eq!((&l.enum_name, l.max_output_tokens, l.listed), (&m.enum_name, m.max_output_tokens, m.listed), "{}", m.slug);
            if m.listed {
                assert_eq!(l.display, m.display);
            }
        }
    }
}
