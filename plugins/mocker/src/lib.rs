//! Mocker plugin (Bifrost `plugins/mocker`): answer chat / responses requests
//! from rules instead of calling the provider. For tests, demos and load tests.
//!
//! Config (same JSON as Bifrost's `MockerConfig`):
//! `{enabled, default_behavior: passthrough|success|error, global_latency, rules: [...]}`.
//! A rule matches on `conditions` (`providers`, `models`, `message_regex`,
//! `request_size {min,max}` in bytes), fires with `probability`, waits
//! `latency`, and answers with one of `responses` (weighted): `success`
//! (`content.message` / `message_template` with `{{provider}}`, `{{model}}`,
//! `{{faker.*}}`) or `error` (`error.message/type/code/status_code`).
//! With no rules a catch-all rule answers
//! "This is a mock response from the Mocker plugin".
//!
//! Per request, `x-ogr-skip-mocker: true` bypasses the plugin.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ogr_core::{Context, Plugin, PreHookOutcome};
use ogr_schemas::{
    ChatMessage, ChatRequest, ChatResponse, Choice, OgrError, RequestType, Role, Usage, split_model,
};
use rand::RngExt;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const PLUGIN_NAME: &str = "mocker";
pub const HEADER_SKIP: &str = "x-ogr-skip-mocker";
pub const DEFAULT_MESSAGE: &str = "This is a mock response from the Mocker plugin";

#[derive(Debug, Clone, Deserialize, Default)]
pub struct MockerConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub global_latency: Option<Latency>,
    #[serde(default)]
    pub rules: Vec<MockRule>,
    #[serde(default)]
    pub default_behavior: String,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct MockRule {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub conditions: Conditions,
    #[serde(default)]
    pub responses: Vec<MockResponse>,
    #[serde(default)]
    pub latency: Option<Latency>,
    #[serde(default)]
    pub probability: f64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Conditions {
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub message_regex: Option<String>,
    #[serde(default)]
    pub request_size: Option<SizeRange>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SizeRange {
    #[serde(default)]
    pub min: usize,
    #[serde(default)]
    pub max: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MockResponse {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub weight: f64,
    #[serde(default)]
    pub content: Option<SuccessContent>,
    #[serde(default)]
    pub error: Option<ErrorContent>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct SuccessContent {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub usage: Option<MockUsage>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub message_template: Option<String>,
    #[serde(default)]
    pub custom_fields: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct MockUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ErrorContent {
    #[serde(default)]
    pub message: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub status_code: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Latency {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default, deserialize_with = "de_duration")]
    pub min: Duration,
    #[serde(default, deserialize_with = "de_duration")]
    pub max: Duration,
}

/// Bifrost `schemas.Duration`: a Go duration string or integer nanoseconds.
fn de_duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let v = Value::deserialize(d)?;
    parse_duration(&v).map_err(serde::de::Error::custom)
}

pub fn parse_duration(v: &Value) -> Result<Duration, String> {
    match v {
        Value::Null => Ok(Duration::ZERO),
        Value::Number(n) => Ok(Duration::from_nanos(n.as_u64().unwrap_or(0))),
        Value::String(s) => {
            let s = s.trim();
            let split = s
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(s.len());
            let n: f64 = s[..split]
                .parse()
                .map_err(|_| format!("invalid duration {s:?}"))?;
            let mult = match &s[split..] {
                "ns" => 1e-9,
                "us" | "µs" => 1e-6,
                "ms" => 1e-3,
                "s" | "" => 1.0,
                "m" => 60.0,
                "h" => 3600.0,
                u => return Err(format!("unknown unit {u:?} in duration {s:?}")),
            };
            Ok(Duration::from_secs_f64(n * mult))
        }
        other => Err(format!("invalid duration {other}")),
    }
}

struct CompiledRule {
    rule: MockRule,
    regex: Option<regex::Regex>,
}

pub struct Mocker {
    cfg: MockerConfig,
    rules: Vec<CompiledRule>,
    pub total_requests: AtomicI64,
    pub mocked_requests: AtomicI64,
    rule_hits: Mutex<std::collections::HashMap<String, i64>>,
}

impl Mocker {
    /// Validate and compile. Rules are tried by descending priority.
    pub fn new(cfg: Value) -> Result<Arc<Self>, String> {
        let mut cfg: MockerConfig = if cfg.is_null() {
            MockerConfig {
                enabled: true,
                ..Default::default()
            }
        } else {
            serde_json::from_value(cfg).map_err(|e| format!("invalid mocker config: {e}"))?
        };
        if cfg.default_behavior.is_empty() {
            cfg.default_behavior = "passthrough".into();
        }
        if !matches!(
            cfg.default_behavior.as_str(),
            "passthrough" | "success" | "error"
        ) {
            return Err(format!(
                "invalid default_behavior '{}', must be one of: passthrough, error, success",
                cfg.default_behavior
            ));
        }
        if cfg.rules.is_empty() && cfg.enabled {
            cfg.rules.push(MockRule {
                name: "default-mock".into(),
                enabled: true,
                priority: 1,
                conditions: Conditions::default(),
                responses: vec![MockResponse {
                    kind: "success".into(),
                    weight: 1.0,
                    content: Some(SuccessContent {
                        message: DEFAULT_MESSAGE.into(),
                        ..Default::default()
                    }),
                    error: None,
                }],
                latency: None,
                probability: 1.0,
            });
        }
        let mut rules = Vec::new();
        for r in &cfg.rules {
            if r.name.is_empty() {
                return Err("rule name is required".into());
            }
            if !(0.0..=1.0).contains(&r.probability) {
                return Err(format!(
                    "rule {}: probability must be between 0 and 1",
                    r.name
                ));
            }
            for resp in &r.responses {
                match resp.kind.as_str() {
                    "success" if resp.content.is_none() => {
                        return Err(format!("rule {}: success response needs content", r.name));
                    }
                    "error" if resp.error.is_none() => {
                        return Err(format!("rule {}: error response needs error", r.name));
                    }
                    "success" | "error" => {}
                    other => {
                        return Err(format!(
                            "rule {}: invalid response type '{other}', must be success or error",
                            r.name
                        ));
                    }
                }
                if let Some(sc) = resp.error.as_ref().and_then(|e| e.status_code)
                    && !(100..=599).contains(&sc)
                {
                    return Err(format!(
                        "status code {sc} is out of valid HTTP range (100-599)"
                    ));
                }
            }
            let regex = match &r.conditions.message_regex {
                Some(re) if !re.is_empty() => Some(
                    regex::Regex::new(re)
                        .map_err(|e| format!("rule {}: invalid message_regex: {e}", r.name))?,
                ),
                _ => None,
            };
            rules.push(CompiledRule {
                rule: r.clone(),
                regex,
            });
        }
        rules.sort_by_key(|r| std::cmp::Reverse(r.rule.priority));
        Ok(Arc::new(Self {
            cfg,
            rules,
            total_requests: AtomicI64::new(0),
            mocked_requests: AtomicI64::new(0),
            rule_hits: Mutex::new(Default::default()),
        }))
    }

    /// Runtime statistics (Bifrost `GetStatistics`).
    pub fn statistics(&self) -> Value {
        json!({
            "enabled": self.cfg.enabled,
            "total_requests": self.total_requests.load(Ordering::Relaxed),
            "mocked_requests": self.mocked_requests.load(Ordering::Relaxed),
            "rule_hits": *self.rule_hits.lock().unwrap(),
        })
    }

    fn matches(&self, r: &CompiledRule, req: &ChatRequest, provider: &str, model: &str) -> bool {
        let c = &r.rule.conditions;
        if !c.providers.is_empty() && !c.providers.iter().any(|p| p == provider) {
            return false;
        }
        if !c.models.is_empty() && !c.models.iter().any(|m| m == model || *m == req.model) {
            return false;
        }
        if let Some(re) = &r.regex {
            let text = req
                .messages
                .iter()
                .map(|m| m.text_content())
                .collect::<Vec<_>>()
                .join("\n");
            if !re.is_match(&text) {
                return false;
            }
        }
        if let Some(sz) = &c.request_size {
            let size = serde_json::to_vec(req).map(|b| b.len()).unwrap_or(0);
            if size < sz.min || (sz.max > 0 && size > sz.max) {
                return false;
            }
        }
        true
    }
}

fn rand_f64() -> f64 {
    rand::rng().random::<f64>()
}

fn rand_between(min: i64, max: i64) -> i64 {
    if max <= min {
        return min;
    }
    min + (rand_f64() * (max - min + 1) as f64) as i64 % (max - min + 1)
}

fn pick<'a>(xs: &[&'a str]) -> &'a str {
    xs[(rand_f64() * xs.len() as f64) as usize % xs.len()]
}

const FIRST: &[&str] = &[
    "Alice", "Bob", "Carol", "David", "Eve", "Frank", "Grace", "Heidi",
];
const LAST: &[&str] = &[
    "Smith", "Johnson", "Lee", "Garcia", "Chen", "Patel", "Kim", "Brown",
];
const WORDS: &[&str] = &[
    "lorem",
    "ipsum",
    "dolor",
    "sit",
    "amet",
    "consectetur",
    "adipiscing",
    "elit",
    "sed",
    "do",
];
const CITIES: &[&str] = &[
    "Los Angeles",
    "Berlin",
    "Tokyo",
    "Lisbon",
    "Toronto",
    "Seoul",
];
const STATES: &[&str] = &["California", "Texas", "Oregon", "New York", "Nevada"];
const COMPANIES: &[&str] = &["Acme Corp", "Globex", "Initech", "Umbrella", "Hooli"];
const JOBS: &[&str] = &["Engineer", "Designer", "Manager", "Analyst", "Researcher"];

/// `{{faker.<method>}}` values (a subset of Bifrost's faker methods).
fn faker(method: &str) -> String {
    let sentence = |n: usize| {
        let mut s: Vec<&str> = (0..n).map(|_| pick(WORDS)).collect();
        let first = s[0].to_string();
        let cap = first[..1].to_uppercase() + &first[1..];
        s[0] = &cap;
        format!("{}.", s.join(" "))
    };
    match method {
        "name" => format!("{} {}", pick(FIRST), pick(LAST)),
        "first_name" => pick(FIRST).into(),
        "last_name" => pick(LAST).into(),
        "email" => format!(
            "{}.{}@example.com",
            pick(FIRST).to_lowercase(),
            pick(LAST).to_lowercase()
        ),
        "phone" => format!(
            "+1-555-{:03}-{:04}",
            rand_between(100, 999),
            rand_between(0, 9999)
        ),
        "address" => format!("{} {} Street", rand_between(1, 9999), pick(LAST)),
        "city" => pick(CITIES).into(),
        "state" => pick(STATES).into(),
        "zip_code" => format!("{:05}", rand_between(10000, 99999)),
        "company" => pick(COMPANIES).into(),
        "job_title" => pick(JOBS).into(),
        "lorem_ipsum" | "sentence" => sentence(8),
        "uuid" => uuid::Uuid::new_v4().to_string(),
        "hex_color" => format!("#{:06x}", rand_between(0, 0xffffff)),
        "integer" => rand_between(1, 100).to_string(),
        "float" => format!("{:.2}", rand_f64() * 100.0),
        "boolean" => (rand_f64() < 0.5).to_string(),
        "date" => chrono_like_date(),
        "word" => pick(WORDS).into(),
        _ => format!("{{{{faker.{method}}}}}"),
    }
}

fn chrono_like_date() -> String {
    format!(
        "20{:02}-{:02}-{:02}",
        rand_between(10, 29),
        rand_between(1, 12),
        rand_between(1, 28)
    )
}

/// Expand `{{provider}}`, `{{model}}` and `{{faker.*}}`.
pub fn render(template: &str, provider: &str, model: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var = after[..end].trim();
        match var {
            "provider" => out.push_str(provider),
            "model" => out.push_str(model),
            v if v.starts_with("faker.") => {
                let method = v.trim_start_matches("faker.");
                let method = method.split(':').next().unwrap_or(method);
                out.push_str(&faker(method));
            }
            other => {
                out.push_str("{{");
                out.push_str(other);
                out.push_str("}}");
            }
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn delay(l: &Latency) -> Duration {
    match l.kind.as_str() {
        "uniform" if l.max > l.min => l.min + (l.max - l.min).mul_f64(rand_f64()),
        _ => l.min,
    }
}

fn success(req: &ChatRequest, provider: &str, model: &str, c: &SuccessContent) -> ChatResponse {
    let text = match &c.message_template {
        Some(t) => render(t, provider, model),
        None => c.message.clone(),
    };
    let usage = match &c.usage {
        Some(u) => {
            let p = if u.prompt_tokens == 0 {
                10
            } else {
                u.prompt_tokens
            };
            let cpl = if u.completion_tokens == 0 {
                20
            } else {
                u.completion_tokens
            };
            Usage {
                prompt_tokens: p,
                completion_tokens: cpl,
                total_tokens: if u.total_tokens == 0 {
                    p + cpl
                } else {
                    u.total_tokens
                },
                ..Default::default()
            }
        }
        None => Usage {
            prompt_tokens: 10,
            completion_tokens: 20,
            total_tokens: 30,
            ..Default::default()
        },
    };
    let mut resp = ChatResponse {
        id: format!("mock-{}", uuid::Uuid::new_v4().simple()),
        object: "chat.completion".into(),
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        model: c.model.clone().unwrap_or_else(|| {
            if model.is_empty() {
                req.model.clone()
            } else {
                model.into()
            }
        }),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage::text(Role::Assistant, text),
            finish_reason: Some(c.finish_reason.clone().unwrap_or_else(|| "stop".into())),
            ..Default::default()
        }],
        usage: Some(usage),
        ..Default::default()
    };
    if let Some(cf) = &c.custom_fields {
        resp.extra
            .insert("extra_fields".into(), json!({ "mocker_custom_fields": cf }));
    }
    resp
}

fn error(e: &ErrorContent) -> OgrError {
    let mut err = OgrError::gateway(
        e.status_code.unwrap_or(500),
        e.kind.as_deref().unwrap_or("mock_error"),
        if e.message.is_empty() {
            "Mock plugin error".to_string()
        } else {
            e.message.clone()
        },
    );
    err.error.code = e.code.clone();
    err
}

#[async_trait]
impl Plugin for Mocker {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, _ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        ogr_core::StreamUse::None
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        if !self.cfg.enabled
            || ctx
                .header(HEADER_SKIP)
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            || !matches!(
                ctx.request_type,
                RequestType::ChatCompletion
                    | RequestType::ChatCompletionStream
                    | RequestType::Responses
                    | RequestType::ResponsesStream
                    | RequestType::TextCompletion
            )
        {
            return Ok(PreHookOutcome::Continue);
        }
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        let (p, m) = split_model(&req.model);
        let provider = p.unwrap_or_default().to_string();
        let model = m.to_string();
        let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.rule.enabled && self.matches(r, req, &provider, &model))
        else {
            return Ok(match self.cfg.default_behavior.as_str() {
                "success" => {
                    let mut r = success(
                        req,
                        &provider,
                        &model,
                        &SuccessContent {
                            message: "Mock plugin default response".into(),
                            usage: Some(MockUsage {
                                prompt_tokens: 5,
                                completion_tokens: 10,
                                total_tokens: 15,
                            }),
                            ..Default::default()
                        },
                    );
                    r.model = model.clone();
                    ctx.provider = Some(provider);
                    ctx.model = Some(model);
                    PreHookOutcome::ShortCircuit(r)
                }
                "error" => PreHookOutcome::Deny(OgrError::gateway(
                    500,
                    "mock_error",
                    "Mock plugin default error",
                )),
                _ => PreHookOutcome::Continue,
            });
        };
        if rule.rule.probability > 0.0 && rand_f64() > rule.rule.probability {
            return Ok(PreHookOutcome::Continue);
        }
        if let Some(l) = rule
            .rule
            .latency
            .as_ref()
            .or(self.cfg.global_latency.as_ref())
        {
            let d = delay(l);
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
        }
        let responses = &rule.rule.responses;
        if responses.is_empty() {
            return Ok(PreHookOutcome::Continue);
        }
        let weights: Vec<f64> = responses
            .iter()
            .map(|r| if r.weight <= 0.0 { 1.0 } else { r.weight })
            .collect();
        let total: f64 = weights.iter().sum();
        let mut x = rand_f64() * total;
        let mut chosen = &responses[responses.len() - 1];
        for (r, w) in responses.iter().zip(&weights) {
            if x < *w {
                chosen = r;
                break;
            }
            x -= w;
        }
        self.mocked_requests.fetch_add(1, Ordering::Relaxed);
        *self
            .rule_hits
            .lock()
            .unwrap()
            .entry(rule.rule.name.clone())
            .or_default() += 1;
        ctx.values
            .insert("mocker_rule".into(), json!(rule.rule.name.clone()));
        ctx.provider = Some(provider.clone());
        ctx.model = Some(model.clone());
        Ok(
            match (chosen.kind.as_str(), &chosen.content, &chosen.error) {
                ("success", Some(c), _) => {
                    PreHookOutcome::ShortCircuit(success(req, &provider, &model, c))
                }
                ("error", _, Some(e)) => PreHookOutcome::Deny(error(e)),
                _ => PreHookOutcome::Continue,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(model: &str, text: &str) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![ChatMessage::text(Role::User, text)],
            ..Default::default()
        }
    }

    async fn run(m: &Mocker, r: ChatRequest) -> PreHookOutcome {
        run_h(m, r, &[]).await
    }

    async fn run_h(m: &Mocker, r: ChatRequest, headers: &[(&str, &str)]) -> PreHookOutcome {
        let mut ctx = Context::new(RequestType::ChatCompletion);
        for (k, v) in headers {
            ctx.headers.insert(k.to_string(), v.to_string());
        }
        let mut r = r;
        m.pre_hook(&mut ctx, &mut r).await.unwrap()
    }

    #[tokio::test]
    async fn default_rule_mocks_everything() {
        let m = Mocker::new(json!({"enabled": true})).unwrap();
        match run(&m, req("openai/gpt-4o", "hi")).await {
            PreHookOutcome::ShortCircuit(r) => {
                assert_eq!(r.choices[0].message.text_content(), DEFAULT_MESSAGE);
                assert_eq!(r.model, "gpt-4o");
            }
            _ => panic!("expected mock"),
        }
        assert!(matches!(
            run_h(&m, req("openai/gpt-4o", "hi"), &[(HEADER_SKIP, "true")]).await,
            PreHookOutcome::Continue
        ));
        assert_eq!(m.statistics()["mocked_requests"], json!(1));
    }

    #[tokio::test]
    async fn rules_conditions_templates_and_errors() {
        let m = Mocker::new(json!({
            "enabled": true,
            "default_behavior": "passthrough",
            "rules": [
                {"name": "support", "priority": 10, "probability": 1.0,
                 "conditions": {"message_regex": "(?i)help", "providers": ["openai"]},
                 "responses": [{"type": "success", "content": {"message_template": "Hi from {{provider}}/{{model}} {{faker.uuid}}", "usage": {"prompt_tokens": 1, "completion_tokens": 2}}}]},
                {"name": "limits", "priority": 5, "probability": 1.0,
                 "conditions": {"models": ["claude-x"]},
                 "latency": {"type": "fixed", "min": "5ms"},
                 "responses": [{"type": "error", "error": {"message": "Rate limit exceeded", "type": "rate_limit", "code": "429", "status_code": 429}}]}
            ]
        }))
        .unwrap();
        match run(&m, req("openai/gpt-4o", "I need HELP")).await {
            PreHookOutcome::ShortCircuit(r) => {
                let t = r.choices[0].message.text_content();
                assert!(t.starts_with("Hi from openai/gpt-4o "), "{t}");
                assert!(!t.contains("{{"));
                assert_eq!(r.usage.unwrap().total_tokens, 3);
            }
            _ => panic!(),
        }
        assert!(matches!(
            run(&m, req("anthropic/gpt-4o", "help")).await,
            PreHookOutcome::Continue
        ));
        match run(&m, req("anthropic/claude-x", "anything")).await {
            PreHookOutcome::Deny(e) => {
                assert_eq!(e.status_code, Some(429));
                assert_eq!(e.error.kind.as_deref(), Some("rate_limit"));
                assert_eq!(e.error.code.as_deref(), Some("429"));
            }
            _ => panic!(),
        }
        let m = Mocker::new(json!({"rules": [{"name": "never", "conditions": {"models": ["x"]}, "responses": [{"type": "success", "content": {"message": "x"}}]}], "default_behavior": "error"})).unwrap();
        assert!(matches!(
            run(&m, req("a/b", "c")).await,
            PreHookOutcome::Deny(_)
        ));
    }

    #[test]
    fn validation() {
        assert!(Mocker::new(json!({"default_behavior": "nope"})).is_err());
        assert!(Mocker::new(json!({"rules": [{"name": "r", "conditions": {"message_regex": "("}, "responses": []}]})).is_err());
        assert!(Mocker::new(json!({"rules": [{"name": "r", "responses": [{"type": "error", "error": {"message": "x", "status_code": 99}}]}]})).is_err());
        assert!(
            Mocker::new(json!({"rules": [{"name": "r", "responses": [{"type": "weird"}]}]}))
                .is_err()
        );
        assert_eq!(
            parse_duration(&json!("250ms")).unwrap(),
            Duration::from_millis(250)
        );
        assert_eq!(
            parse_duration(&json!(1_000_000)).unwrap(),
            Duration::from_millis(1)
        );
        assert_eq!(render("{{model}} {{unknown}}", "p", "m"), "m {{unknown}}");
    }
}
