//! Webhooks management API (`/api/webhooks`). Shapes follow Bifrost's
//! `handlers/webhooks.go`.
//!
//! Endpoints are notified when an async inference job that named them
//! (`x-ogr-async-webhook`) completes or fails. The signing secret is
//! generated server-side and returned once (create, rotate-secret).

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use ogr_webhooks::{
    DeliveryFilter, Endpoint, EndpointFilter, EndpointRequest, WebhookError, endpoints,
};
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/webhooks", get(list).post(create))
        .route("/api/webhooks/deliveries", get(search_deliveries))
        .route("/api/webhooks/deliveries/{id}/redeliver", post(redeliver))
        .route(
            "/api/webhooks/{id}",
            get(get_one).put(update).delete(delete),
        )
        .route("/api/webhooks/{id}/rotate-secret", post(rotate_secret))
        .route("/api/webhooks/{id}/test", post(test))
        .route("/api/webhooks/{id}/deliveries", get(endpoint_deliveries))
}

/// Bootstrap slot 6: webhook tables, config.json endpoints, delivery worker.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    state
        .webhooks
        .bootstrap(state.config.as_ref().map(|c| &c.raw))
        .await
}

impl From<WebhookError> for ApiErr {
    fn from(e: WebhookError) -> Self {
        match e {
            WebhookError::NotFound => err(404, "Webhook endpoint not found"),
            WebhookError::Conflict(m) => err(409, m),
            WebhookError::Invalid(m) => err(400, m),
            WebhookError::Internal(e) => {
                tracing::error!(error = %e, "webhook store error");
                err(500, e.to_string())
            }
        }
    }
}

/// Dashboard auth is off or unconfigured: private-network endpoints cannot be
/// registered, re-pointed, test-fired or redelivered to (Bifrost `isAuthBypassed`).
fn auth_bypassed(state: &SharedState) -> bool {
    state.store.auth_config().filter(|a| a.is_enabled).is_none()
}

fn parse_request(body: &Bytes) -> Result<EndpointRequest, ApiErr> {
    let mut v: Value =
        serde_json::from_slice(body).map_err(|_| err(400, "Invalid request payload"))?;
    // The secret is never accepted through the API.
    if let Some(o) = v.as_object_mut() {
        o.remove("secret");
    }
    serde_json::from_value(v).map_err(|_| err(400, "Invalid request payload"))
}

fn pagination(q: &HashMap<String, String>) -> Result<(i64, i64), ApiErr> {
    let num = |k: &str, msg: &str| -> Result<i64, ApiErr> {
        match q.get(k).filter(|s| !s.is_empty()) {
            None => Ok(0),
            Some(s) => s
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| err(400, msg)),
        }
    };
    let limit = num(
        "limit",
        "Invalid limit parameter: must be a non-negative number",
    )?;
    let offset = num(
        "offset",
        "Invalid offset parameter: must be a non-negative number",
    )?;
    // Bifrost ClampPaginationParams.
    let limit = if limit <= 0 { 25 } else { limit.min(100) };
    Ok((limit, offset))
}

fn csv(q: &HashMap<String, String>, k: &str) -> Vec<String> {
    q.get(k)
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

async fn list(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiErr> {
    let events = csv(&q, "event");
    if let Some(bad) = events.iter().find(|e| !endpoints::is_valid_event(e)) {
        return Err(err(400, format!("Unknown webhook event {bad:?}")));
    }
    let disabled = match q.get("disabled").filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(
            s.parse::<bool>()
                .map_err(|_| err(400, "Invalid disabled parameter: must be true or false"))?,
        ),
    };
    let (limit, offset) = pagination(&q)?;
    let f = EndpointFilter {
        search: q
            .get("search")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        events,
        disabled,
        limit,
        offset,
    };
    let (eps, total) = state.webhooks.list(&f).await?;
    let out: Vec<Value> = eps.iter().map(Endpoint::to_api).collect();
    Ok(Json(json!({
        "endpoints": out, "count": out.len(), "total_count": total,
        "limit": limit, "offset": offset,
    })))
}

async fn get_one(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let ep = state
        .webhooks
        .get(&id)
        .await?
        .ok_or(WebhookError::NotFound)?;
    Ok(Json(ep.to_api()))
}

const PRIVATE_NETWORK_REGISTER: &str = "Registering a webhook endpoint that allows private-network delivery requires an authenticated admin session; dashboard auth is currently disabled or unconfigured. Enable dashboard authentication first.";

async fn create(State(state): State<SharedState>, body: Bytes) -> Result<Response, ApiErr> {
    let req = parse_request(&body)?;
    if req.allow_private_network && auth_bypassed(&state) {
        // Validate first so a malformed request still reads as 400.
        let mut probe = Endpoint::default();
        req.apply(&mut probe, None);
        probe.validate().map_err(|m| err(400, m))?;
        return Err(err(403, PRIVATE_NETWORK_REGISTER));
    }
    let (ep, secret) = state.webhooks.create(&req).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "endpoint": ep.to_api(), "secret": secret })),
    )
        .into_response())
}

async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiErr> {
    let req = parse_request(&body)?;
    let existing = state.webhooks.get(&id).await?;
    if req.allow_private_network && auth_bypassed(&state) {
        let keeps = existing
            .as_ref()
            .is_some_and(|e| e.allow_private_network && e.url == req.url.trim());
        if !keeps {
            let mut probe = existing.clone().unwrap_or_default();
            req.apply(&mut probe, existing.as_ref());
            probe.validate().map_err(|m| err(400, m))?;
            return Err(err(403, PRIVATE_NETWORK_REGISTER));
        }
    }
    let ep = state.webhooks.update(&id, &req).await?;
    Ok(Json(ep.to_api()))
}

async fn delete(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    state.webhooks.delete(&id).await?;
    Ok(Json(json!({ "status": "success" })))
}

async fn rotate_secret(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let (ep, secret) = state.webhooks.rotate_secret(&id).await?;
    Ok(Json(json!({ "endpoint": ep.to_api(), "secret": secret })))
}

fn refuse_private_delivery(state: &SharedState, ep: &Endpoint, action: &str) -> Result<(), ApiErr> {
    if ep.allow_private_network && auth_bypassed(state) {
        return Err(err(
            403,
            format!(
                "unauthenticated callers cannot {action} webhook endpoints that allow private-network delivery; set an admin password to allow this"
            ),
        ));
    }
    Ok(())
}

async fn test(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiErr> {
    let ep = state
        .webhooks
        .get(&id)
        .await?
        .ok_or(WebhookError::NotFound)?;
    if ep.disabled {
        return Err(err(400, "Webhook endpoint is disabled"));
    }
    refuse_private_delivery(&state, &ep, "test")?;
    let mut event = ep.events.first().cloned().unwrap_or_default();
    if !body.is_empty() {
        let v: Value =
            serde_json::from_slice(&body).map_err(|_| err(400, "Invalid request payload"))?;
        if let Some(e) = v
            .get("event")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
        {
            event = e.to_string();
        }
    }
    if !ep.subscribes_to(&event) {
        return Err(err(
            400,
            format!("Endpoint is not subscribed to event {event:?}"),
        ));
    }
    let r = state.webhooks.deliver_test(&ep, &event).await;
    if r.status_code == 0 {
        return Ok(Json(json!({ "delivered": false, "error": r.error })));
    }
    Ok(Json(json!({
        "delivered": (200..300).contains(&r.status_code),
        "receiver_status_code": r.status_code,
    })))
}

fn deliveries_body(
    deliveries: Vec<ogr_webhooks::Delivery>,
    limit: i64,
    offset: i64,
    total: i64,
) -> Json<Value> {
    Json(json!({
        "deliveries": deliveries,
        "pagination": { "limit": limit, "offset": offset, "total_count": total },
    }))
}

async fn endpoint_deliveries(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiErr> {
    let (limit, offset) = pagination(&q)?;
    let f = DeliveryFilter {
        endpoint_ids: vec![id],
        ..Default::default()
    };
    let (d, total) = state.webhooks.search_deliveries(&f, limit, offset).await?;
    Ok(deliveries_body(d, limit, offset, total))
}

fn parse_time(s: &str, field: &str) -> Result<DateTime<Utc>, ApiErr> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| err(400, format!("invalid {field} format: {e}")))
}

async fn search_deliveries(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiErr> {
    let status_class = csv(&q, "status_class");
    if let Some(bad) = status_class
        .iter()
        .find(|c| !matches!(c.as_str(), "2xx" | "4xx" | "5xx" | "none"))
    {
        return Err(err(
            400,
            format!("invalid status_class value {bad:?}: must be one of 2xx, 4xx, 5xx, none"),
        ));
    }
    let mut f = DeliveryFilter {
        endpoint_ids: csv(&q, "endpoint_ids"),
        events: csv(&q, "events"),
        outcomes: csv(&q, "outcomes"),
        status_class,
        request_id: q.get("request_id").filter(|s| !s.is_empty()).cloned(),
        delivery_id: q.get("delivery_id").filter(|s| !s.is_empty()).cloned(),
        ..Default::default()
    };
    // A named period wins over an absolute range (as in Bifrost).
    let period = q
        .get("period")
        .and_then(|p| ogr_framework::logstore::resolve_period(p, Utc::now()));
    if let Some((s, e)) = period {
        f.start_time = Some(s);
        f.end_time = Some(e);
    } else {
        if let Some(s) = q.get("start_time").filter(|s| !s.is_empty()) {
            f.start_time = Some(parse_time(s, "start_time")?);
        }
        if let Some(s) = q.get("end_time").filter(|s| !s.is_empty()) {
            f.end_time = Some(parse_time(s, "end_time")?);
        }
    }
    let (limit, offset) = pagination(&q)?;
    let (d, total) = state.webhooks.search_deliveries(&f, limit, offset).await?;
    Ok(deliveries_body(d, limit, offset, total))
}

async fn redeliver(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Response, ApiErr> {
    let d = state
        .webhooks
        .find_delivery(&id)
        .await?
        .ok_or_else(|| err(404, "Webhook delivery not found"))?;
    let Some(ep) = state.webhooks.get(&d.endpoint_id).await? else {
        return Err(err(
            400,
            "The endpoint this delivery belongs to no longer exists",
        ));
    };
    if ep.disabled {
        return Err(err(
            400,
            "The endpoint this delivery belongs to is disabled",
        ));
    }
    refuse_private_delivery(&state, &ep, "redeliver to")?;
    state.webhooks.redeliver(&d).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "status": "queued", "webhook_id": d.webhook_id })),
    )
        .into_response())
}

#[cfg(test)]
#[path = "webhooks_tests.rs"]
mod tests;
