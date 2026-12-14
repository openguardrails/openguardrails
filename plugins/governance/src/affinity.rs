//! Route finishing plugin, registered right after governance:
//!
//! 1. **Model catalog resolver** (Bifrost `plugins/modelcatalogresolver`): a
//!    bare model no configured key lists is resolved to the configured
//!    providers whose datasheet rows list it — the first as primary, the
//!    others as fallbacks.
//! 2. **Session affinity** (Bifrost `core/sessionaffinity.go`): requests that
//!    carry a session id (`x-ogr-session-id`, or a coding harness's own
//!    session header) keep landing on the route (provider + model) and key
//!    that served the session before. Routing still decides which routes are
//!    allowed; the session only reorders them. Bindings are written when a
//!    request is served, dropped when a followed binding fails, and expire
//!    after `x-ogr-session-ttl` (default 1h) without a served request.
//!    `x-ogr-session-affinity: off` opts a request out.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ogr_core::{Context, Engine, Plugin, PreHookOutcome, StreamDecision};
use ogr_modelcatalog::ModelCatalog;
use ogr_schemas::{ChatRequest, ChatResponse, OgrError, split_model};
use serde_json::{Value, json};

pub const PLUGIN_NAME: &str = "routing";
pub const ENGINE_SESSION: &str = "session-affinity";
pub const ENGINE_CATALOG: &str = "model-catalog";
/// `ctx.values` key: the `provider/model` the model catalog resolver picked
/// for a bare model. A default, not a pin: the adaptive load balancer may
/// still choose the provider while the request is dispatched with it.
pub const CATALOG_RESOLVED_KEY: &str = "catalog_resolved_model";
const DEFAULT_TTL: Duration = Duration::from_secs(3600);
const MAX_SESSION_ID: usize = 255;
const PRUNE_AT: usize = 50_000;

/// Coding-harness session headers adopted when `x-ogr-session-id` is absent.
const HARNESS_HEADERS: &[&str] = &[
    "x-claude-code-session-id",
    "x-session-affinity",
    "x-session-id",
    "session-id",
    "session_id",
];

/// The request's session id: `x-ogr-session-id` (an over-long explicit id
/// means no session), else a coding harness header, else Codex's
/// `x-codex-turn-metadata.session_id`, else `thread-id`.
pub fn session_id(ctx: &Context) -> Option<String> {
    let ok = |s: &str| {
        let s = s.trim();
        (!s.is_empty() && s.chars().count() <= MAX_SESSION_ID).then(|| s.to_string())
    };
    if let Some(explicit) = ctx
        .header("x-ogr-session-id")
        .filter(|s| !s.trim().is_empty())
    {
        return ok(explicit);
    }
    for h in HARNESS_HEADERS {
        if let Some(v) = ctx.header(h).and_then(ok) {
            return Some(v);
        }
    }
    if let Some(meta) = ctx.header("x-codex-turn-metadata")
        && let Ok(v) = serde_json::from_str::<Value>(meta)
        && let Some(s) = v.get("session_id").and_then(Value::as_str).and_then(ok)
    {
        return Some(s);
    }
    ctx.header("thread-id").and_then(ok)
}

fn affinity_enabled(ctx: &Context) -> bool {
    match ctx
        .header("x-ogr-session-affinity")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("off" | "false" | "0") => false,
        Some("on" | "true" | "1") | None => true,
        Some(other) => {
            tracing::warn!(
                value = other,
                "ignoring invalid x-ogr-session-affinity value"
            );
            true
        }
    }
}

pub(crate) fn session_ttl(ctx: &Context) -> Duration {
    ctx.header("x-ogr-session-ttl")
        .and_then(|s| {
            let s = s.trim();
            s.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
                crate::complexity::parse_duration(s)
                    .filter(|_| !s.chars().all(|c| c.is_ascii_digit()))
            })
        })
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_TTL)
}

pub fn push_engine_used(ctx: &mut Context, engine: &str) {
    let list = ctx
        .values
        .entry("routing_engines_used".to_string())
        .or_insert_with(|| json!([]));
    if !list.is_array() {
        *list = json!([]);
    }
    if let Value::Array(a) = list
        && !a.iter().any(|v| v == engine)
    {
        a.push(json!(engine));
    }
}

/// Append a line to the request's routing trail (`routing_engine_logs`).
pub fn push_log(ctx: &mut Context, engine: &str, msg: impl Into<String>) {
    let list = ctx
        .values
        .entry("routing_engine_logs".to_string())
        .or_insert_with(|| json!([]));
    if let Value::Array(a) = list {
        a.push(json!({
            "timestamp": chrono::Utc::now().timestamp_millis(),
            "engine": engine,
            "level": "info",
            "message": msg.into(),
        }));
    }
}

#[derive(Default)]
struct Bindings {
    map: HashMap<String, (String, Instant)>,
}

impl Bindings {
    fn get(&mut self, k: &str) -> Option<String> {
        match self.map.get(k) {
            Some((v, exp)) if *exp > Instant::now() => Some(v.clone()),
            Some(_) => {
                self.map.remove(k);
                None
            }
            None => None,
        }
    }

    fn set(&mut self, k: String, v: String, ttl: Duration) {
        if self.map.len() >= PRUNE_AT {
            let now = Instant::now();
            self.map.retain(|_, (_, exp)| *exp > now);
        }
        self.map.insert(k, (v, Instant::now() + ttl));
    }
}

/// What this request followed, for the post hook.
#[derive(Default, Clone)]
struct Followed {
    route: Option<String>,
    keys: Vec<(String, String)>,
}

pub struct RoutingPlugin {
    engine: Weak<Engine>,
    catalog: Arc<ModelCatalog>,
    bindings: Mutex<Bindings>,
}

impl RoutingPlugin {
    pub fn new(engine: Weak<Engine>, catalog: Arc<ModelCatalog>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            catalog,
            bindings: Mutex::new(Bindings::default()),
        })
    }

    fn scope(ctx: &Context, sid: &str) -> String {
        format!(
            "{}|{}|{sid}",
            ctx.virtual_key_id.as_deref().unwrap_or(""),
            ctx.user.as_deref().unwrap_or("")
        )
    }

    /// Model catalog resolver for bare models.
    fn resolve_bare(&self, ctx: &mut Context, req: &mut ChatRequest) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        let reg = engine.providers();
        let (prefix, _) = split_model(&req.model);
        if prefix.is_some_and(|p| reg.get(p).is_some())
            || reg.provider_for_bare_model(&req.model).is_some()
        {
            return;
        }
        let names = reg.names();
        let candidates: Vec<String> = self
            .catalog
            .providers_for_model(&req.model)
            .into_iter()
            .filter(|p| names.contains(p))
            .filter(|p| {
                ctx.allowed_providers
                    .as_ref()
                    .is_none_or(|a| a.iter().any(|x| x == p))
            })
            .collect();
        let Some(first) = candidates.first() else {
            return;
        };
        let model = req.model.clone();
        req.model = format!("{first}/{model}");
        ctx.values
            .insert(CATALOG_RESOLVED_KEY.into(), json!(req.model));
        if req.fallbacks.as_ref().is_none_or(Vec::is_empty) && candidates.len() > 1 {
            req.fallbacks = Some(
                candidates[1..]
                    .iter()
                    .map(|p| format!("{p}/{model}"))
                    .collect(),
            );
        }
        push_engine_used(ctx, ENGINE_CATALOG);
        push_log(
            ctx,
            ENGINE_CATALOG,
            format!(
                "Resolved {model} to {first} from the model catalog ({} candidates)",
                candidates.len()
            ),
        );
    }

    fn pre(&self, ctx: &mut Context, req: &mut ChatRequest) {
        ctx.values
            .entry("requested_model".to_string())
            .or_insert_with(|| json!(req.model));
        self.resolve_bare(ctx, req);
        let Some(sid) = session_id(ctx) else { return };
        ctx.values.insert("session_id".into(), json!(sid));
        let requested = ctx
            .values
            .get("requested_model")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| req.model.clone());
        if !affinity_enabled(ctx) {
            push_log(
                ctx,
                ENGINE_SESSION,
                format!(
                    "Request carries a session but asked not to follow it, so the routing decision stands for {requested}"
                ),
            );
            return;
        }
        let scope = Self::scope(ctx, &sid);
        let named_provider = ctx
            .values
            .get("requested_provider")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let mut followed = Followed::default();
        let mut b = self.bindings.lock().unwrap();
        let mut logs: Vec<String> = Vec::new();
        // Provider level: reorder the chain routing built.
        if !named_provider {
            let rkey = format!("route|{scope}|{requested}");
            if let Some(bound) = b.get(&rkey) {
                let mut chain = vec![req.model.clone()];
                chain.extend(req.fallbacks.clone().unwrap_or_default());
                match chain.iter().position(|r| r == &bound) {
                    Some(0) => logs.push(format!(
                        "Session stays on {bound} for {requested}, which routing also proposed"
                    )),
                    Some(i) => {
                        logs.push(format!(
                            "Session stays on {bound} for {requested}; routing proposed {}",
                            chain[0]
                        ));
                        let r = chain.remove(i);
                        chain.insert(0, r);
                        req.model = chain[0].clone();
                        req.fallbacks = Some(chain[1..].to_vec());
                    }
                    None => {
                        b.map.remove(&rkey);
                        logs.push(format!(
                            "Session was last served by {bound} for {requested}, which this request cannot use, so the routing decision stands and the session rebinds on its next served request"
                        ));
                    }
                }
                if b.map.contains_key(&rkey) {
                    followed.route = Some(rkey);
                }
            }
        }
        // Key level: prefer the key that last served each route of the chain.
        let mut chain = vec![req.model.clone()];
        chain.extend(req.fallbacks.clone().unwrap_or_default());
        let mut prefs = serde_json::Map::new();
        for route in chain {
            let kkey = format!("key|{scope}|{route}");
            if let Some(key) = b.get(&kkey) {
                logs.push(format!("Session reused key {key} for {route}"));
                prefs.insert(route.clone(), json!(key));
                followed.keys.push((kkey, route));
            }
        }
        drop(b);
        let consulted = followed.route.is_some() || !followed.keys.is_empty() || !logs.is_empty();
        if !prefs.is_empty() {
            ctx.values
                .insert("preferred_keys".into(), Value::Object(prefs));
        }
        for l in logs {
            push_log(ctx, ENGINE_SESSION, l);
        }
        if consulted {
            push_engine_used(ctx, ENGINE_SESSION);
        }
        ctx.values.insert(
            "session_followed".into(),
            json!({"route": followed.route, "keys": followed.keys.iter().map(|(k, _)| k).collect::<Vec<_>>()}),
        );
        ctx.values.insert("session_scope".into(), json!(scope));
    }

    fn observe(&self, ctx: &mut Context, ok: bool) {
        let Some(scope) = ctx
            .values
            .get("session_scope")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            return;
        };
        let followed = ctx
            .values
            .get("session_followed")
            .cloned()
            .unwrap_or(Value::Null);
        let f_route = followed
            .get("route")
            .and_then(Value::as_str)
            .map(String::from);
        let f_keys: Vec<String> = followed
            .get("keys")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let ttl = session_ttl(ctx);
        let mut b = self.bindings.lock().unwrap();
        if !ok {
            // A failed request forgets what it followed; it never binds.
            if let Some(r) = f_route {
                b.map.remove(&r);
            }
            for k in f_keys {
                b.map.remove(&k);
            }
            return;
        }
        let (Some(provider), Some(model)) = (ctx.provider.clone(), ctx.model.clone()) else {
            return;
        };
        let served = format!("{provider}/{model}");
        let requested = ctx
            .values
            .get("requested_model")
            .and_then(Value::as_str)
            .map(String::from);
        let named_provider = ctx
            .values
            .get("requested_provider")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !named_provider && let Some(req) = requested {
            b.set(format!("route|{scope}|{req}"), served.clone(), ttl);
        }
        // A key the session followed that did not serve is forgotten.
        let served_key_binding = format!("key|{scope}|{served}");
        for k in f_keys.iter().filter(|k| **k != served_key_binding) {
            b.map.remove(k);
        }
        if let Some(key) = ctx.values.get("selected_key_id").and_then(Value::as_str)
            && !key.is_empty()
        {
            b.set(served_key_binding, key.to_string(), ttl);
        }
    }
}

#[async_trait]
impl Plugin for RoutingPlugin {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, _ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Only success/failure.
        ogr_core::StreamUse::None
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        self.pre(ctx, req);
        Ok(PreHookOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        _req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        self.observe(ctx, result.is_ok());
        Ok(())
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        _req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        self.observe(ctx, result.is_ok());
        Ok(StreamDecision::Pass)
    }
}
