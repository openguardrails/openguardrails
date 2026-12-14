//! `/typesafe` drop-in (Bifrost `integrations/typesafe.go`): TypeSafe SDKs
//! (and anything speaking System One) pointed at `<gateway>/typesafe`.
//!
//! - `POST /typesafe/v1/systemone`: JSON, or multipart (JSON in `request`, image
//!   files named by `assets.*.part`). Any gateway model can answer (native
//!   System-1 providers, OpenAI-compatible hosts, or LLMs through emulation when the compat setting or
//!   `x-ogr-compat` header enables it);
//!   a bare model goes to `typesafe` unless a key lists it. A TypeSafe-wire
//!   provider's body is relayed verbatim; others are converted.
//! - `GET /typesafe/v1/models`: the `typesafe` provider's catalog in the native
//!   `{"models": [{name, description, release_date}]}` shape.
//!
//! Errors use TypeSafe's shape (`{"detail": {error_type, message}}`, or the
//! provider's own error body when it came from a TypeSafe-wire provider).

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_core::PASSTHROUGH_EXTRA_PARAMS_KEY;
use ogr_providers::typesafe::{
    TypesafeDecisionRequest, native_error_body, to_decision_request, to_native_response,
};
use ogr_schemas::{OgrError, RequestType};
use serde_json::{Value, json};

use super::super::{context, resolve_model};
use crate::state::SharedState;

const INTEGRATION: &str = "typesafe";
const DEFAULT_PROVIDER: &str = "typesafe";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/typesafe/v1/systemone", post(systemone))
        .route("/typesafe/v1/models", get(models))
}

pub fn error_response(e: &OgrError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(native_error_body(e))).into_response()
}

/// Parse a systemone body (JSON or multipart), binding multipart file parts
/// to the assets that name them.
pub fn parse(headers: &HeaderMap, body: &[u8]) -> Result<TypesafeDecisionRequest, OgrError> {
    let multipart = crate::handlers::decisions::read_multipart(headers, body)?;
    let json_body = match &multipart {
        Some((r, _)) => r.as_slice(),
        None => body,
    };
    if json_body.is_empty() {
        return Err(OgrError::bad_request("request body is required"));
    }
    let v: Value = serde_json::from_slice(json_body)
        .map_err(|e| OgrError::bad_request(format!("invalid request body: {e}")))?;
    let mut req = TypesafeDecisionRequest::from_value(v).map_err(OgrError::bad_request)?;
    if let Some((_, files)) = multipart {
        bind_files(&mut req, &files)?;
    }
    Ok(req)
}

fn bind_files(
    req: &mut TypesafeDecisionRequest,
    files: &HashMap<String, Vec<u8>>,
) -> Result<(), OgrError> {
    let mut used: HashMap<String, String> = HashMap::new();
    for (id, asset) in req.assets.iter_mut() {
        if asset.part.is_empty() {
            continue;
        }
        let data = files.get(&asset.part).ok_or_else(|| {
            OgrError::bad_request(format!(
                "asset {id:?} names part {:?}, which the request does not carry",
                asset.part
            ))
        })?;
        if let Some(other) = used.insert(asset.part.clone(), id.clone()) {
            return Err(OgrError::bad_request(format!(
                "assets {other:?} and {id:?} both name part {:?}",
                asset.part
            )));
        }
        asset.data = Some(data.clone());
    }
    for name in files.keys() {
        if !used.contains_key(name) {
            return Err(OgrError::bad_request(format!(
                "multipart part {name:?} is not named by any asset"
            )));
        }
    }
    Ok(())
}

async fn systemone(State(s): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    match handle(&s, &headers, &body).await {
        Ok(r) => r,
        Err(e) => error_response(&e),
    }
}

async fn handle(s: &SharedState, headers: &HeaderMap, body: &[u8]) -> Result<Response, OgrError> {
    let native = parse(headers, body)?;
    let mut req = to_decision_request(native)?;
    req.model = resolve_model(&s.engine, headers, &req.model, DEFAULT_PROVIDER);
    let mut ctx = context(RequestType::Decision, headers, Some(INTEGRATION));
    if !req.extra_params.is_empty() {
        // Native extensions sent on the native route reach the wire.
        ctx.values
            .insert(PASSTHROUGH_EXTRA_PARAMS_KEY.into(), Value::Bool(true));
    }
    let resp = s.engine.decision(&mut ctx, req).await?;
    // A TypeSafe-wire provider's body is relayed as it came.
    if let Some(n) = &resp.native_response {
        return Ok(Json(n).into_response());
    }
    Ok(Json(to_native_response(&resp)).into_response())
}

async fn models(State(s): State<SharedState>, headers: HeaderMap) -> Response {
    let provider = headers
        .get("x-model-provider")
        .and_then(|v| v.to_str().ok())
        .filter(|p| !p.is_empty())
        .unwrap_or(DEFAULT_PROVIDER)
        .to_string();
    let ctx = context(RequestType::ListModels, &headers, Some(INTEGRATION));
    let list = s.engine.list_models(&ctx, Some(&provider)).await;
    let models: Vec<Value> = list
        .data
        .iter()
        .map(|m| {
            let name =
                m.id.split_once('/')
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_else(|| m.id.clone());
            let mut v = json!({"name": name});
            for k in ["description", "release_date"] {
                if let Some(x) = m.extra.get(k).filter(|x| !x.is_null()) {
                    v[k] = x.clone();
                }
            }
            v
        })
        .collect();
    Json(json!({"models": models})).into_response()
}
