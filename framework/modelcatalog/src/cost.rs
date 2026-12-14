//! Cost calculation: usage × datasheet rates, with scoped pricing overrides
//! (Bifrost `datasheet/cost.go`, `datasheet/overrides.go`).
//!
//! Text pricing follows Bifrost: cached-read and cache-write prompt tokens are
//! billed at their cache rates and removed from the regular input count; the
//! long-context tier (`*_above_{100,128,200,272}k_tokens`) is selected by the
//! prompt size and applies to input, cache and output rates alike; the
//! `priority` / `flex` service tiers use their own rates when the datasheet
//! has them. Embeddings bill prompt tokens only.

use ogr_schemas::Usage;
use serde_json::{Map, Value};

use crate::{ModelCatalog, Row, merge_patch};

/// Runtime identifiers a scoped pricing override can match.
#[derive(Debug, Clone, Default)]
pub struct Scopes {
    pub virtual_key_id: Option<String>,
    pub user_id: Option<String>,
    pub provider: String,
    pub selected_key_id: Option<String>,
}

/// What to price.
#[derive(Debug, Clone, Default)]
pub struct CostQuery {
    pub provider: String,
    pub model: String,
    /// Pricing mode: `chat`, `responses`, `completion`, `embedding`, …
    pub mode: String,
    /// For custom providers: the built-in provider type they speak.
    pub base_provider: Option<String>,
    /// Response service tier (`priority`, `flex`, …) when the provider reported one.
    pub service_tier: Option<String>,
    pub scopes: Scopes,
}

/// A scoped pricing override (governance `pricing_override` document).
#[derive(Debug, Clone, PartialEq)]
pub struct PricingOverride {
    pub id: String,
    pub name: String,
    pub scope_kind: String,
    pub user_id: String,
    pub virtual_key_id: String,
    pub provider_id: String,
    pub provider_key_id: String,
    pub match_type: String,
    /// Lower-cased; for wildcards the trailing `*` is stripped (prefix match).
    pub pattern: String,
    pub raw_pattern: String,
    /// Pricing modes the override applies to; empty = every mode.
    pub modes: Vec<String>,
    pub request_types: Vec<String>,
    pub patch: Map<String, Value>,
}

/// Request type (Bifrost names) → pricing mode.
pub fn mode_for_request_type(rt: &str) -> &'static str {
    match rt.trim_end_matches("_stream") {
        "chat_completion" | "chat" => "chat",
        "text_completion" | "completion" => "completion",
        "responses" => "responses",
        "embedding" => "embedding",
        "rerank" => "rerank",
        "speech" | "audio_speech" => "audio_speech",
        "transcription" | "audio_transcription" => "audio_transcription",
        "image_generation" => "image_generation",
        "decisions" | "decision" => "decisions",
        _ => "unknown",
    }
}

impl PricingOverride {
    pub fn from_doc(d: &Value) -> Option<Self> {
        let s = |k: &str| {
            d.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let raw_pattern = s("pattern");
        if raw_pattern.is_empty() {
            return None;
        }
        let match_type = match s("match_type").as_str() {
            "wildcard" => "wildcard",
            _ => "exact",
        }
        .to_string();
        let lower = raw_pattern.to_lowercase();
        let pattern = if match_type == "wildcard" {
            lower.trim_end_matches('*').to_string()
        } else {
            lower
        };
        let patch = match d.get("pricing_patch").or_else(|| d.get("patch")) {
            Some(Value::String(s)) => serde_json::from_str(s).ok(),
            Some(Value::Object(m)) => Some(m.clone()),
            _ => None,
        }
        .unwrap_or_default();
        let request_types: Vec<String> = d
            .get("request_types")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let modes = request_types
            .iter()
            .map(|r| mode_for_request_type(r).to_string())
            .filter(|m| m != "unknown")
            .collect();
        Some(Self {
            id: s("id"),
            name: s("name"),
            scope_kind: match s("scope_kind").as_str() {
                "" => "global".into(),
                k => k.into(),
            },
            user_id: s("user_id"),
            virtual_key_id: s("virtual_key_id"),
            provider_id: s("provider_id"),
            provider_key_id: s("provider_key_id"),
            match_type,
            pattern,
            raw_pattern,
            modes,
            request_types,
            patch,
        })
    }

    fn wildcard(&self) -> bool {
        self.match_type == "wildcard"
    }

    pub fn matches_model(&self, model: &str) -> bool {
        let m = model.to_lowercase();
        if self.wildcard() {
            m.starts_with(&self.pattern)
        } else {
            m == self.pattern
        }
    }

    fn matches_mode(&self, mode: &str) -> bool {
        self.modes.is_empty() || self.modes.iter().any(|m| m == mode)
    }

    fn matches_scope(&self, s: &Scopes) -> bool {
        let vk = s.virtual_key_id.as_deref().unwrap_or("");
        let user = s.user_id.as_deref().unwrap_or("");
        let key = s.selected_key_id.as_deref().unwrap_or("");
        let p = s.provider.as_str();
        match self.scope_kind.as_str() {
            "global" => true,
            "provider" => self.provider_id == p,
            "provider_key" => !key.is_empty() && self.provider_key_id == key,
            "virtual_key" => !vk.is_empty() && self.virtual_key_id == vk,
            "virtual_key_provider" => {
                !vk.is_empty() && self.virtual_key_id == vk && self.provider_id == p
            }
            "virtual_key_provider_key" => {
                !vk.is_empty()
                    && self.virtual_key_id == vk
                    && self.provider_id == p
                    && self.provider_key_id == key
            }
            "user" => !user.is_empty() && self.user_id == user,
            "user_provider" => !user.is_empty() && self.user_id == user && self.provider_id == p,
            "user_provider_key" => {
                !user.is_empty()
                    && self.user_id == user
                    && self.provider_id == p
                    && self.provider_key_id == key
            }
            _ => false,
        }
    }

    /// Display order, most specific scope first.
    pub fn scope_rank(&self) -> u8 {
        match self.scope_kind.as_str() {
            "virtual_key_provider_key" => 0,
            "virtual_key_provider" => 1,
            "virtual_key" => 2,
            "user_provider_key" => 3,
            "user_provider" => 4,
            "user" => 5,
            "provider_key" => 6,
            "provider" => 7,
            "global" => 8,
            _ => 9,
        }
    }

    /// Summary shape used by `/api/models/details` (`patch` already parsed).
    pub fn summary(&self) -> Value {
        let mut v = serde_json::json!({
            "id": self.id,
            "name": self.name,
            "scope_kind": self.scope_kind,
            "match_type": self.match_type,
            "pattern": self.raw_pattern,
            "patch": self.patch,
        });
        for (k, val) in [
            ("user_id", &self.user_id),
            ("virtual_key_id", &self.virtual_key_id),
            ("provider_id", &self.provider_id),
            ("provider_key_id", &self.provider_key_id),
        ] {
            if !val.is_empty() {
                v[k] = Value::String(val.clone());
            }
        }
        if !self.request_types.is_empty() {
            v["request_types"] = serde_json::json!(self.request_types);
        }
        v
    }
}

/// Bifrost's scope precedence: virtual-key family, then user family, then
/// provider key, provider, global. Within a scope exact patterns beat
/// wildcards, longer wildcard prefixes beat shorter ones.
pub fn resolve_override<'a>(
    overrides: &'a [PricingOverride],
    model: &str,
    mode: &str,
    scopes: &Scopes,
) -> Option<&'a PricingOverride> {
    let has = |o: &Option<String>| o.as_deref().is_some_and(|s| !s.is_empty());
    let mut order: Vec<&str> = Vec::with_capacity(9);
    let (vk, user, key, prov) = (
        has(&scopes.virtual_key_id),
        has(&scopes.user_id),
        has(&scopes.selected_key_id),
        !scopes.provider.is_empty(),
    );
    if vk && prov && key {
        order.push("virtual_key_provider_key");
    }
    if vk && prov {
        order.push("virtual_key_provider");
    }
    if vk {
        order.push("virtual_key");
    }
    if user && prov && key {
        order.push("user_provider_key");
    }
    if user && prov {
        order.push("user_provider");
    }
    if user {
        order.push("user");
    }
    if key {
        order.push("provider_key");
    }
    if prov {
        order.push("provider");
    }
    order.push("global");
    for kind in order {
        let mut best: Option<&PricingOverride> = None;
        for o in overrides.iter().filter(|o| o.scope_kind == kind) {
            // Patterns name the model; `provider/model` is accepted too.
            let model_hit = o.matches_model(model)
                || (!scopes.provider.is_empty()
                    && o.matches_model(&format!("{}/{model}", scopes.provider)));
            if !(model_hit && o.matches_mode(mode) && o.matches_scope(scopes)) {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => match (b.wildcard(), o.wildcard()) {
                    (true, false) => true,
                    (true, true) => o.pattern.len() > b.pattern.len(),
                    _ => false,
                },
            };
            if better {
                best = Some(o);
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

#[derive(Clone, Copy, Default)]
struct Tier {
    priority: bool,
    flex: bool,
}

fn rate(row: &Map<String, Value>, k: &str) -> Option<f64> {
    row.get(k).and_then(Value::as_f64)
}

/// The tiered rate for `base` (`input_cost_per_token`, …): long-context tier
/// by prompt size, then service tier, then the base rate.
fn tiered(row: &Map<String, Value>, base: &str, prompt: u64, tier: Tier) -> f64 {
    if tier.flex
        && let Some(r) = rate(row, &format!("{base}_flex"))
    {
        return r;
    }
    for (limit, name) in [
        (272_000, "272k"),
        (200_000, "200k"),
        (128_000, "128k"),
        (100_000, "100k"),
    ] {
        if prompt > limit {
            if tier.priority
                && let Some(r) = rate(row, &format!("{base}_above_{name}_tokens_priority"))
            {
                return r;
            }
            if let Some(r) = rate(row, &format!("{base}_above_{name}_tokens")) {
                return r;
            }
        }
    }
    if tier.priority
        && let Some(r) = rate(row, &format!("{base}_priority"))
    {
        return r;
    }
    rate(row, base).unwrap_or(0.0)
}

fn detail(usage: &Usage, key: &str) -> u64 {
    usage
        .extra
        .get("prompt_tokens_details")
        .and_then(|d| d.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Cost in USD of `usage` against an effective pricing row.
pub fn compute(
    row: &Map<String, Value>,
    mode: &str,
    usage: &Usage,
    service_tier: Option<&str>,
) -> f64 {
    let tier = Tier {
        priority: matches!(service_tier, Some("priority" | "fast")),
        flex: matches!(service_tier, Some("flex")),
    };
    let prompt = usage.prompt_tokens;
    if mode == "embedding" {
        return prompt as f64 * tiered(row, "input_cost_per_token", prompt, tier);
    }
    let cached_read = detail(usage, "cached_tokens").min(prompt);
    let cached_write = detail(usage, "cache_creation_tokens").min(prompt - cached_read);
    let regular = prompt - cached_read - cached_write;
    // Decisions are priced on the model's chat row; a model served natively on
    // a decisions endpoint carries its own flat decision rates (Bifrost
    // `computeDecisionCost`); cached tokens keep the standard caching rates.
    let decision = |k: &str| (mode == "decisions").then(|| rate(row, k)).flatten();
    let input_rate = decision("input_cost_per_token_decisions")
        .unwrap_or_else(|| tiered(row, "input_cost_per_token", prompt, tier));
    let output_rate = decision("output_cost_per_token_decisions")
        .unwrap_or_else(|| tiered(row, "output_cost_per_token", prompt, tier));
    let read_rate = match rate(row, "cache_read_input_token_cost") {
        Some(_) => tiered(row, "cache_read_input_token_cost", prompt, tier),
        None => input_rate,
    };
    let write_rate = match rate(row, "cache_creation_input_token_cost") {
        Some(_) => tiered(row, "cache_creation_input_token_cost", prompt, tier),
        None => input_rate,
    };
    regular as f64 * input_rate
        + cached_read as f64 * read_rate
        + cached_write as f64 * write_rate
        + usage.completion_tokens as f64 * output_rate
}

/// Pricing modes to try for a request mode, in order.
pub fn mode_candidates(mode: &str) -> Vec<&str> {
    match mode {
        "chat" => vec!["chat", "responses", "completion"],
        "responses" => vec!["responses", "chat", "completion"],
        "completion" => vec!["completion", "chat", "responses"],
        "decisions" => vec!["decisions", "chat", "responses", "completion"],
        other => vec![other],
    }
}

impl ModelCatalog {
    /// Effective pricing for a request: the datasheet row (datasheet overrides
    /// applied) patched by the most specific matching pricing override. `None`
    /// when neither the datasheet nor an override prices the model.
    pub fn pricing_for(&self, q: &CostQuery) -> Option<(Map<String, Value>, Option<String>)> {
        let modes = mode_candidates(&q.mode);
        let row: Option<Row> =
            self.lookup(&q.provider, &q.model, &modes, q.base_provider.as_deref());
        let overrides = self.pricing_overrides();
        let applied = resolve_override(&overrides, &q.model, &q.mode, &q.scopes).or_else(|| {
            // Overrides written against the canonical row name still apply
            // when the request used a dated id or alias.
            row.as_ref()
                .filter(|r| !r.model.eq_ignore_ascii_case(&q.model))
                .and_then(|r| resolve_override(&overrides, &r.model, &q.mode, &q.scopes))
        });
        match (row, applied) {
            (None, None) => None,
            (row, applied) => {
                let mut data = row.map(|r| r.data).unwrap_or_default();
                if let Some(o) = applied {
                    merge_patch(&mut data, &o.patch);
                }
                Some((data, applied.map(|o| o.id.clone())))
            }
        }
    }

    /// Cost in USD of one response, or `None` when the model is unpriced.
    pub fn cost(&self, q: &CostQuery, usage: &Usage) -> Option<f64> {
        let (data, _) = self.pricing_for(q)?;
        let mode = if q.mode == "embedding" {
            "embedding"
        } else {
            "chat"
        };
        Some(compute(&data, mode, usage, q.service_tier.as_deref()))
    }

    /// Overrides relevant to one catalog row (`/api/models/details`): the one
    /// applied with only the provider known (`provider` / `global` scopes) and
    /// every override whose pattern covers the model, most specific first.
    pub fn catalog_overrides(
        &self,
        model: &str,
        provider: &str,
        mode: &str,
    ) -> (Option<PricingOverride>, Vec<PricingOverride>) {
        let overrides = self.pricing_overrides();
        let applied = resolve_override(
            &overrides,
            model,
            mode,
            &Scopes {
                provider: provider.to_string(),
                ..Default::default()
            },
        )
        .cloned();
        let mut matching: Vec<PricingOverride> = overrides
            .iter()
            .filter(|o| {
                o.matches_model(model) && (o.provider_id.is_empty() || o.provider_id == provider)
            })
            .cloned()
            .collect();
        matching.sort_by(|a, b| {
            a.scope_rank()
                .cmp(&b.scope_rank())
                .then(a.wildcard().cmp(&b.wildcard()))
                .then(b.pattern.len().cmp(&a.pattern.len()))
                .then(a.id.cmp(&b.id))
        });
        (applied, matching)
    }
}

#[cfg(test)]
mod decision_cost_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decisions_use_decision_rates_when_present() {
        let usage = Usage {
            prompt_tokens: 1000,
            completion_tokens: 10,
            ..Default::default()
        };
        let row = json!({"input_cost_per_token": 0.000002, "output_cost_per_token": 0.00001})
            .as_object()
            .unwrap()
            .clone();
        let chat = compute(&row, "chat", &usage, None);
        assert!((compute(&row, "decisions", &usage, None) - chat).abs() < 1e-12);
        let mut native = row.clone();
        native.insert("input_cost_per_token_decisions".into(), json!(0.0000001));
        let c = compute(&native, "decisions", &usage, None);
        assert!((c - (1000.0 * 0.0000001 + 10.0 * 0.00001)).abs() < 1e-12);
        assert_eq!(mode_for_request_type("decisions"), "decisions");
        assert_eq!(mode_candidates("decisions")[1], "chat");
    }
}
