//! Ported from vLLM Semantic Router `pkg/extproc/req_filter_response_api.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: the gateway's own Responses converter and SQLite store, owner = caller credential, no Conversations objects.
//!
//! Local `previous_response_id` for the Responses API, backed by
//! [`ogr_framework::responsestore`] (`client_config.responses_store`):
//!
//! - `POST /v1/responses` with `previous_response_id`: the stored chain's
//!   input and output items are put before this request's input, and the
//!   request goes upstream as a full conversation, so any provider or model
//!   can continue it. An unknown, expired or foreign id is `404
//!   previous_response_not_found`; with the store off, `400`.
//! - A response (unless the request sent `store: false`) is stored with its
//!   input and output items, the model asked for and the route that answered.
//!   Writes never block the answer.
//! - `GET /v1/responses/{id}`, `GET /v1/responses/{id}/input_items`,
//!   `DELETE /v1/responses/{id}`: the caller's own stored responses.
//! - `GET /api/responses/store` (counts, settings), `DELETE /api/responses/store`
//!   (forget every stored response).
//!
//! Provider-bound state in the stored output (encrypted reasoning, thinking
//! signatures) travels with the history; the route that produced it is put
//! in `ctx.values[PREVIOUS_ROUTE_KEY]`, which the governance plugin's hard
//! lock reads to keep the request on that provider (`docs/design/signals.md`,
//! "Hard lock on provider-bound reasoning").

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use ogr_core::Context;
use ogr_framework::responsestore::{
    self as store, DEFAULT_TTL_SECS, ResponseStore, StoreError, StoredResponse,
};
use ogr_governance::signals_session::PREVIOUS_ROUTE_KEY;
use ogr_schemas::OgrError;
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use super::config::{ApiErr, err};
use super::util::ApiError;
use crate::state::SharedState;

/// The store, opened on the config database on first use.
#[derive(Default)]
pub struct ResponsesSlot(OnceCell<ResponseStore>);

impl ResponsesSlot {
    pub async fn get(&self, state: &crate::state::AppState) -> Result<&ResponseStore, StoreError> {
        self.0
            .get_or_try_init(|| ResponseStore::new(state.db.clone()))
            .await
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/v1/responses/{id}",
            get(get_response).delete(delete_response),
        )
        .route("/v1/responses/{id}/input_items", get(input_items_handler))
        .route(
            "/api/responses/store",
            get(store_status).delete(clear_store),
        )
}

/// `client_config.responses_store`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub ttl_secs: u64,
}

impl Settings {
    pub fn of(cc: &Value) -> Self {
        let v = &cc["responses_store"];
        Self {
            enabled: v["enabled"].as_bool().unwrap_or(false),
            ttl_secs: v["ttl_seconds"]
                .as_u64()
                .filter(|t| *t > 0)
                .unwrap_or(DEFAULT_TTL_SECS),
        }
    }
}

/// Check `client_config.responses_store` on `PUT /api/config`.
pub fn validate(v: &Value) -> Result<(), String> {
    if v.is_null() {
        return Ok(());
    }
    let o = v.as_object().ok_or("responses_store must be an object")?;
    for (k, x) in o {
        match k.as_str() {
            "enabled" if x.is_boolean() || x.is_null() => {}
            "enabled" => return Err("responses_store.enabled must be a boolean".into()),
            "ttl_seconds" => {
                if !x.is_null() && !x.as_u64().is_some_and(|t| (60..=31_536_000).contains(&t)) {
                    return Err(
                        "responses_store.ttl_seconds must be between 60 and 31536000 (one year)"
                            .into(),
                    );
                }
            }
            other => return Err(format!("responses_store: unknown field {other:?}")),
        }
    }
    Ok(())
}

/// The credential a caller presents (virtual key, else bearer / API key).
fn credential(headers: &HeaderMap) -> Option<String> {
    let h = |n: &str| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from)
    };
    h("x-ogr-vk")
        .or_else(|| h("authorization"))
        .or_else(|| h("x-api-key"))
}

pub fn owner(headers: &HeaderMap) -> String {
    store::owner_of(credential(headers).as_deref())
}

/// A Responses request's input as items.
pub fn input_items(v: &Value) -> Vec<Value> {
    match v.get("input") {
        Some(Value::String(s)) => vec![json!({"type": "message", "role": "user", "content": s})],
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// What the store does for one `POST /v1/responses`.
pub struct Prepared {
    /// The body to convert: the request, or the request on its rebuilt history.
    pub body: Option<Value>,
    /// Where to store the response, when it is stored.
    save: Option<Save>,
    /// `(route, model asked for)` of the response this one continues.
    pub previous: Option<(String, String)>,
}

struct Save {
    store: ResponseStore,
    owner: String,
    previous_id: Option<String>,
    input: Vec<Value>,
    ttl_secs: u64,
}

fn previous_id(v: &Value) -> Option<&str> {
    v.get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Read the chain a request continues and plan its storage. Costs one config
/// read when the store is off and the request names no previous response.
pub async fn prepare(
    state: &SharedState,
    headers: &HeaderMap,
    v: &Value,
) -> Result<Prepared, OgrError> {
    let settings = Settings::of(&state.store.client_config());
    let prev = previous_id(v);
    if !settings.enabled {
        if prev.is_some() {
            return Err(OgrError::bad_request(
                "previous_response_id needs the gateway's Responses store: enable client_config.responses_store, or send the full conversation in `input` (store=false)",
            )
            .with_code("unsupported_parameter"));
        }
        return Ok(Prepared {
            body: None,
            save: None,
            previous: None,
        });
    }
    let st = state
        .responses
        .get(state)
        .await
        .map_err(|e| OgrError::internal(format!("responses store unavailable: {e}")))?
        .clone();
    let owner = owner(headers);
    let mut out = Prepared {
        body: None,
        save: None,
        previous: None,
    };
    if let Some(id) = prev {
        let chain = st.chain(id, &owner).await.map_err(|e| match e {
            StoreError::NotFound(_) | StoreError::TooLong => {
                OgrError::gateway(404, "invalid_request_error", e.to_string())
                    .with_code("previous_response_not_found")
            }
            other => OgrError::internal(format!("responses store: {other}")),
        })?;
        let mut items = store::history(&chain);
        items.extend(input_items(v));
        let mut body = v.clone();
        if let Some(o) = body.as_object_mut() {
            o.remove("previous_response_id");
            o.insert("input".into(), Value::Array(items));
        }
        out.body = Some(body);
        out.previous = chain.last().map(|r| (r.route.clone(), r.model.clone()));
    }
    if v.get("store").and_then(Value::as_bool) != Some(false) {
        out.save = Some(Save {
            store: st,
            owner,
            previous_id: prev.map(String::from),
            input: input_items(v),
            ttl_secs: settings.ttl_secs,
        });
    }
    Ok(out)
}

impl Prepared {
    /// Tell the hard lock which route produced the continued history.
    pub fn mark(&self, ctx: &mut Context) {
        if let Some((route, model)) = &self.previous {
            ctx.values.insert(
                PREVIOUS_ROUTE_KEY.into(),
                json!({"route": route, "model": model}),
            );
        }
    }

    /// What [`Prepared::save_response`] needs after the context is gone.
    pub fn saver(self, ctx: &Context, model: &str) -> Option<Saver> {
        let save = self.save?;
        let route = match (&ctx.provider, &ctx.model) {
            (Some(p), Some(m)) => format!("{p}/{m}"),
            _ => model.to_string(),
        };
        Some(Saver {
            save,
            model: model.to_string(),
            route,
        })
    }
}

/// Stores a finished response in the background.
pub struct Saver {
    save: Save,
    model: String,
    route: String,
}

impl Saver {
    /// Store `response` (a Responses object) unless it failed.
    pub fn save(self, response: &Value) {
        let status = response["status"].as_str().unwrap_or_default();
        let id = response["id"].as_str().unwrap_or_default();
        if id.is_empty() || !matches!(status, "completed" | "incomplete") {
            return;
        }
        let now = store::now_unix();
        let rec = StoredResponse {
            id: id.to_string(),
            owner: self.save.owner,
            previous_id: self.save.previous_id,
            model: self.model,
            route: self.route,
            input: self.save.input,
            output: response["output"].as_array().cloned().unwrap_or_default(),
            response: response.clone(),
            created_at: now,
            expires_at: now + self.save.ttl_secs.min(i64::MAX as u64 / 2) as i64,
        };
        let st = self.save.store;
        tokio::spawn(async move {
            if let Err(e) = st.put(&rec).await {
                tracing::warn!(id = %rec.id, error = %e, "responses store write failed");
            }
        });
    }
}

/// Purge expired responses every hour (while the store is in use).
pub fn spawn_purge(state: SharedState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            if !Settings::of(&state.store.client_config()).enabled {
                continue;
            }
            if let Ok(st) = state.responses.get(&state).await {
                match st.purge_expired().await {
                    Ok(n) if n > 0 => {
                        tracing::info!(purged = n, "responses store: expired responses purged")
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "responses store purge failed"),
                }
            }
        }
    });
}

// ------------------------------------------------------------- read API

fn not_found(id: &str) -> ApiError {
    ApiError(
        OgrError::gateway(
            404,
            "invalid_request_error",
            format!("response {id} was not found"),
        )
        .with_code("response_not_found"),
    )
}

async fn open(state: &SharedState) -> Result<&ResponseStore, ApiError> {
    if !Settings::of(&state.store.client_config()).enabled {
        return Err(ApiError(
            OgrError::bad_request(
                "the gateway's Responses store is off: enable client_config.responses_store",
            )
            .with_code("unsupported_parameter"),
        ));
    }
    state.responses.get(state).await.map_err(|e| {
        ApiError(OgrError::internal(format!(
            "responses store unavailable: {e}"
        )))
    })
}

fn db_err(e: StoreError) -> ApiError {
    ApiError(OgrError::internal(format!("responses store: {e}")))
}

/// `GET /v1/responses/{id}`.
async fn get_response(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let st = open(&state).await?;
    let r = st
        .get(&id, &owner(&headers))
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(&id))?;
    Ok(Json(r.response).into_response())
}

/// `GET /v1/responses/{id}/input_items`: the response's own input items.
async fn input_items_handler(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let st = open(&state).await?;
    let r = st
        .get(&id, &owner(&headers))
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(&id))?;
    let page = ItemsPage::of(&q).map_err(|m| ApiError(OgrError::bad_request(m)))?;
    Ok(Json(list_input_items(&id, &r.input, &page)).into_response())
}

/// `input_items` paging (OpenAI's: `order` desc by default, `limit` 1-100,
/// default 20, `after` an item id).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemsPage {
    pub asc: bool,
    pub limit: usize,
    pub after: Option<String>,
}

impl ItemsPage {
    pub fn of(q: &std::collections::HashMap<String, String>) -> Result<Self, String> {
        let asc = match q.get("order").map(String::as_str) {
            None | Some("desc") => false,
            Some("asc") => true,
            Some(o) => return Err(format!("order must be asc or desc, not {o:?}")),
        };
        let limit = match q.get("limit") {
            None => 20,
            Some(l) => l
                .parse::<usize>()
                .ok()
                .filter(|l| (1..=100).contains(l))
                .ok_or("limit must be between 1 and 100")?,
        };
        Ok(Self {
            asc,
            limit,
            after: q.get("after").filter(|a| !a.is_empty()).cloned(),
        })
    }
}

/// One stored input item in OpenAI's `input_items` shape: an `id` (the
/// item's own, else `msg_<response>_<n>` / `item_<response>_<n>`), a message's
/// `type: message` and `status`, its content as `input_text` parts
/// (`output_text` for the assistant's turns).
pub fn openai_input_item(resp_id: &str, n: usize, item: &Value) -> Value {
    let mut o = match item {
        Value::Object(o) => o.clone(),
        other => return other.clone(),
    };
    let base = resp_id.strip_prefix("resp_").unwrap_or(resp_id);
    let is_message = match o.get("type").and_then(Value::as_str) {
        Some("message") => true,
        None if o.contains_key("role") => {
            o.insert("type".into(), json!("message"));
            true
        }
        _ => false,
    };
    if !o
        .get("id")
        .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        let prefix = if is_message { "msg" } else { "item" };
        o.insert("id".into(), json!(format!("{prefix}_{base}_{n}")));
    }
    if is_message {
        let assistant = o.get("role").and_then(Value::as_str) == Some("assistant");
        let part = |text: &str| {
            if assistant {
                json!({"type": "output_text", "text": text, "annotations": []})
            } else {
                json!({"type": "input_text", "text": text})
            }
        };
        let content = match o.get("content") {
            Some(Value::String(s)) => json!([part(s)]),
            Some(Value::Array(parts)) => Value::Array(
                parts
                    .iter()
                    .map(|p| match (p, p.get("type").and_then(Value::as_str)) {
                        (Value::String(s), _) => part(s),
                        (_, Some("text")) => {
                            part(p.get("text").and_then(Value::as_str).unwrap_or(""))
                        }
                        _ => p.clone(),
                    })
                    .collect(),
            ),
            Some(other) => other.clone(),
            None => json!([]),
        };
        o.insert("content".into(), content);
        o.entry("status").or_insert_with(|| json!("completed"));
    }
    Value::Object(o)
}

/// The `input_items` list body.
pub fn list_input_items(resp_id: &str, input: &[Value], page: &ItemsPage) -> Value {
    let mut items: Vec<Value> = input
        .iter()
        .enumerate()
        .map(|(n, it)| openai_input_item(resp_id, n, it))
        .collect();
    if !page.asc {
        items.reverse();
    }
    if let Some(after) = &page.after
        && let Some(i) = items
            .iter()
            .position(|it| it.get("id").and_then(Value::as_str) == Some(after.as_str()))
    {
        items.drain(..=i);
    }
    let has_more = items.len() > page.limit;
    items.truncate(page.limit);
    let id_of = |v: Option<&Value>| v.and_then(|i| i.get("id")).cloned().unwrap_or(Value::Null);
    json!({
        "object": "list",
        "first_id": id_of(items.first()),
        "last_id": id_of(items.last()),
        "has_more": has_more,
        "data": items,
    })
}

/// `DELETE /v1/responses/{id}`.
async fn delete_response(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let st = open(&state).await?;
    if !st.delete(&id, &owner(&headers)).await.map_err(db_err)? {
        return Err(not_found(&id));
    }
    Ok(Json(json!({"id": id, "object": "response.deleted", "deleted": true})).into_response())
}

/// `GET /api/responses/store`: settings and record counts.
async fn store_status(State(state): State<SharedState>) -> Result<Json<Value>, ApiErr> {
    let s = Settings::of(&state.store.client_config());
    let (live, expired) = match state.responses.get(&state).await {
        Ok(st) => st
            .counts()
            .await
            .map_err(|e| err(500, format!("responses store: {e}")))?,
        Err(e) => return Err(err(500, format!("responses store unavailable: {e}"))),
    };
    Ok(Json(json!({
        "enabled": s.enabled,
        "ttl_seconds": s.ttl_secs,
        "stored": live,
        "expired": expired,
    })))
}

/// `DELETE /api/responses/store`: forget every stored response.
async fn clear_store(State(state): State<SharedState>) -> Result<Json<Value>, ApiErr> {
    let st = state
        .responses
        .get(&state)
        .await
        .map_err(|e| err(500, format!("responses store unavailable: {e}")))?;
    let n = st
        .clear()
        .await
        .map_err(|e| err(500, format!("responses store: {e}")))?;
    Ok(Json(json!({"deleted": n})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_validation() {
        assert_eq!(
            Settings::of(&json!({})),
            Settings {
                enabled: false,
                ttl_secs: DEFAULT_TTL_SECS
            }
        );
        assert_eq!(
            Settings::of(&json!({"responses_store": {"enabled": true, "ttl_seconds": 3600}})),
            Settings {
                enabled: true,
                ttl_secs: 3600
            }
        );
        assert!(validate(&json!({"enabled": true, "ttl_seconds": 3600})).is_ok());
        assert!(validate(&Value::Null).is_ok());
        assert!(validate(&json!({"ttl_seconds": 5})).is_err());
        assert!(validate(&json!({"enabled": "yes"})).is_err());
        assert!(validate(&json!({"ttl": 5})).is_err());
        assert!(validate(&json!(true)).is_err());
    }

    #[test]
    fn input_as_items() {
        assert_eq!(
            input_items(&json!({"input": "hi"})),
            vec![json!({"type": "message", "role": "user", "content": "hi"})]
        );
        assert_eq!(
            input_items(&json!({"input": [{"a": 1}]})),
            vec![json!({"a": 1})]
        );
        assert!(input_items(&json!({})).is_empty());
    }

    #[test]
    fn input_items_in_openai_shape() {
        let input = vec![
            json!({"type": "message", "role": "user", "content": "one"}),
            json!({"role": "assistant", "content": "two"}),
            json!({"type": "message", "role": "user", "id": "msg_own",
                   "content": [{"type": "input_text", "text": "three"}, {"type": "input_image", "image_url": "u"}]}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "42"}),
        ];
        let q = |pairs: &[(&str, &str)]| {
            ItemsPage::of(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
            .unwrap()
        };
        let v = list_input_items("resp_abc", &input, &q(&[("order", "asc")]));
        assert_eq!(v["object"], "list");
        assert_eq!(
            v["data"][0],
            json!({"id": "msg_abc_0", "type": "message", "role": "user", "status": "completed",
                   "content": [{"type": "input_text", "text": "one"}]})
        );
        assert_eq!(
            v["data"][1]["content"],
            json!([{"type": "output_text", "text": "two", "annotations": []}])
        );
        assert_eq!(v["data"][1]["type"], "message");
        assert_eq!(v["data"][2]["id"], "msg_own");
        assert_eq!(v["data"][2]["content"][1]["type"], "input_image");
        assert_eq!(v["data"][3]["id"], "item_abc_3");
        assert_eq!(v["data"][3]["output"], "42");
        assert_eq!(
            (&v["first_id"], &v["last_id"]),
            (&json!("msg_abc_0"), &json!("item_abc_3"))
        );
        assert_eq!(v["has_more"], false);
        // OpenAI's default order is newest first; limit and after page it.
        let v = list_input_items("resp_abc", &input, &q(&[("limit", "2")]));
        assert_eq!(
            (&v["first_id"], &v["last_id"]),
            (&json!("item_abc_3"), &json!("msg_own"))
        );
        assert_eq!(v["has_more"], true);
        let v = list_input_items(
            "resp_abc",
            &input,
            &q(&[("limit", "2"), ("after", "msg_own")]),
        );
        assert_eq!(
            (&v["first_id"], &v["last_id"]),
            (&json!("msg_abc_1"), &json!("msg_abc_0"))
        );
        assert_eq!(v["has_more"], false);
        let empty = list_input_items("resp_abc", &[], &q(&[]));
        assert_eq!(
            (&empty["first_id"], &empty["data"]),
            (&Value::Null, &json!([]))
        );
        assert!(ItemsPage::of(&[("limit".to_string(), "0".to_string())].into()).is_err());
        assert!(ItemsPage::of(&[("order".to_string(), "up".to_string())].into()).is_err());
    }
}
