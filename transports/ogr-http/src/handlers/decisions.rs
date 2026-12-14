//! `POST /v1/decisions` (Bifrost `handlers/inference.go` `evaluation`): the
//! neutral decision request, plus
//! - the deprecated **map form** (`{"model", "state", "questions": {name:
//!   {"kind"|"type", …}}}`), answered in the map form, and
//! - **multipart**: the JSON in the `request` part, image files in the other
//!   parts, each named by an `input_image` part's `name`.

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::post,
};
use ogr_providers::typesafe::{self, TypesafeQuestion};
use ogr_schemas::decision::{DecisionData, DecisionInput, DecisionRequest, DecisionResponse};
use ogr_schemas::{OgrError, RequestType};
use serde_json::{Map, Value, json};

use super::inference::context;
use super::util::ApiError;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new().route("/v1/decisions", post(decisions))
}

/// Top-level fields of the neutral body; anything else is a native extension.
/// `state` (the map form's input) next to `input` is dropped.
const KNOWN: &[&str] = &[
    "model",
    "input",
    "questions",
    "safety_identifier",
    "fallbacks",
    "state",
    "prompt_cache_key",
    "prompt_cache_options",
];
const MAP_FORM_KNOWN: &[&str] = &["model", "state", "questions", "fallbacks"];

/// The JSON `request` part and the file parts (name → bytes) of a multipart body.
pub type MultipartRequest = (Vec<u8>, HashMap<String, Vec<u8>>);

/// Split a multipart body into the JSON `request` part and the file parts.
/// `Ok(None)` for a non-multipart request.
pub fn read_multipart(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Option<MultipartRequest>, OgrError> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !ct.to_ascii_lowercase().starts_with("multipart/form-data") {
        return Ok(None);
    }
    let parts = super::skills::parse_multipart(ct, body)
        .ok_or_else(|| OgrError::bad_request("invalid multipart form data"))?;
    let mut request = None;
    let mut files = HashMap::new();
    for p in parts {
        if p.name == "request" {
            request = Some(p.data);
        } else if files.insert(p.name.clone(), p.data).is_some() {
            return Err(OgrError::bad_request(format!(
                "multipart part {:?} is sent more than once",
                p.name
            )));
        }
    }
    let request = request.ok_or_else(|| {
        OgrError::bad_request("a multipart decision request needs its JSON in a \"request\" part")
    })?;
    Ok(Some((request, files)))
}

/// Give each image part sent by reference the bytes of the file part its
/// `name` points at (Bifrost `attachDecisionFiles`).
fn attach_files(
    input: &mut DecisionInput,
    files: Option<&HashMap<String, Vec<u8>>>,
) -> Result<(), OgrError> {
    let mut used: HashMap<String, String> = HashMap::new();
    if let DecisionInput::Messages(ms) = input {
        for m in ms {
            if let ogr_schemas::DecisionInputContent::Parts(parts) = &mut m.content {
                for p in parts {
                    if !p.is_asset() {
                        continue;
                    }
                    let (Some(id), Some(name)) = (p.id.clone(), p.name.clone()) else {
                        continue;
                    };
                    let Some(files) = files else {
                        return Err(OgrError::bad_request(format!(
                            "input_image part {id:?} names file part {name:?}, which needs a multipart request"
                        )));
                    };
                    let data = files.get(&name).ok_or_else(|| {
                        OgrError::bad_request(format!(
                            "input_image part {id:?} names part {name:?}, which the request does not carry"
                        ))
                    })?;
                    if let Some(other) = used.insert(name.clone(), id.clone()) {
                        return Err(OgrError::bad_request(format!(
                            "input_image parts {other:?} and {id:?} both name part {name:?}"
                        )));
                    }
                    p.data = DecisionData::File(data.clone());
                }
            }
        }
    }
    for name in files.into_iter().flat_map(|f| f.keys()) {
        if !used.contains_key(name) {
            return Err(OgrError::bad_request(format!(
                "multipart part {name:?} is not named by any input_image part"
            )));
        }
    }
    Ok(())
}

fn fallbacks(o: &Map<String, Value>) -> Result<Option<Vec<String>>, OgrError> {
    match o.get("fallbacks") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|_| {
            OgrError::bad_request("fallbacks must be a list of provider/model strings")
        }),
    }
}

fn model(o: &Map<String, Value>) -> Result<String, OgrError> {
    match o
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    {
        Some(m) => Ok(m.to_string()),
        None => Err(OgrError::bad_request("model is required (provider/model)")),
    }
}

/// Parse a `/v1/decisions` body. Returns the request and whether it was the
/// deprecated map form.
pub fn prepare(headers: &HeaderMap, body: &[u8]) -> Result<(DecisionRequest, bool), OgrError> {
    let multipart = read_multipart(headers, body)?;
    let (json_body, files) = match &multipart {
        Some((r, f)) => (r.as_slice(), Some(f)),
        None => (body, None),
    };
    if json_body.is_empty() {
        return Err(OgrError::bad_request("request body is required"));
    }
    let v: Value = serde_json::from_slice(json_body)
        .map_err(|e| OgrError::bad_request(format!("invalid request body: {e}")))?;
    let Value::Object(o) = v else {
        return Err(OgrError::bad_request("request body must be a JSON object"));
    };
    if o.get("questions").is_some_and(Value::is_object) {
        if files.is_some() {
            return Err(OgrError::bad_request(
                "a multipart decision request needs the input form in its request part",
            ));
        }
        return prepare_map_form(o).map(|r| (r, true));
    }
    let model = model(&o)?;
    if !o.contains_key("input") {
        return Err(OgrError::bad_request("input is required for decision"));
    }
    let mut input: DecisionInput = serde_json::from_value(o["input"].clone())
        .map_err(|e| OgrError::bad_request(format!("invalid input: {e}")))?;
    let questions: Vec<ogr_schemas::DecisionQuestion> = match o.get("questions") {
        None | Some(Value::Null) => vec![],
        Some(q) => serde_json::from_value(q.clone())
            .map_err(|e| OgrError::bad_request(format!("invalid questions: {e}")))?,
    };
    if questions.is_empty() {
        return Err(OgrError::bad_request("questions are required for decision"));
    }
    attach_files(&mut input, files)?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
    Ok((
        DecisionRequest {
            model,
            input,
            questions,
            safety_identifier: s("safety_identifier"),
            fallbacks: fallbacks(&o)?,
            prompt_cache_key: s("prompt_cache_key"),
            prompt_cache_options: o
                .get("prompt_cache_options")
                .filter(|v| !v.is_null())
                .cloned(),
            extra_params: o
                .iter()
                .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        },
        false,
    ))
}

fn prepare_map_form(o: Map<String, Value>) -> Result<DecisionRequest, OgrError> {
    let model = model(&o)?;
    if !o.contains_key("state") {
        return Err(OgrError::bad_request("state is required for decision"));
    }
    let questions: std::collections::BTreeMap<String, TypesafeQuestion> =
        serde_json::from_value(o["questions"].clone())
            .map_err(|e| OgrError::bad_request(format!("invalid questions: {e}")))?;
    if questions.is_empty() {
        return Err(OgrError::bad_request("questions are required for decision"));
    }
    Ok(DecisionRequest {
        model,
        input: typesafe::input_from_state(o["state"].clone()),
        questions: typesafe::to_decision_questions(&questions)?,
        fallbacks: fallbacks(&o)?,
        extra_params: o
            .iter()
            .filter(|(k, _)| !MAP_FORM_KNOWN.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ..Default::default()
    })
}

/// A response in the deprecated map form: answers keyed by question name,
/// each `{kind, value, …}`.
pub fn to_map_form(resp: &DecisionResponse) -> Value {
    let answers: Map<String, Value> = typesafe::to_typesafe_answers(&resp.answers)
        .into_iter()
        .map(|(name, a)| {
            let value = a
                .noul
                .map(|n| json!(n))
                .or_else(|| a.choice.as_ref().map(|c| json!(c)))
                .or_else(|| a.score.map(|s| json!(s)))
                .or_else(|| a.bbox.map(|b| json!(b)))
                .or_else(|| a.spans.as_ref().map(|s| json!(s)))
                .unwrap_or(Value::Null);
            let mut m = json!({"kind": a.kind, "value": value});
            let o = m.as_object_mut().unwrap();
            let mut put = |k: &str, v: Option<Value>| {
                if let Some(v) = v {
                    o.insert(k.into(), v);
                }
            };
            put("confidence", a.confidence.map(|c| json!(c)));
            put("probabilities", a.probabilities.map(|p| json!(p)));
            put("legend", a.legend.map(Value::Object));
            put("answer_confidence", a.answer_confidence.map(|c| json!(c)));
            put("action", a.action);
            put("abstention", a.abstention.map(|c| json!(c)));
            put(
                "abstention_threshold",
                a.abstention_threshold.map(|c| json!(c)),
            );
            put("low_confidence", a.low_confidence.map(|c| json!(c)));
            (name, m)
        })
        .collect();
    let mut out =
        json!({"model": resp.model, "answers": answers, "extra_fields": resp.extra_fields});
    if !resp.id.is_empty() {
        out["id"] = json!(resp.id);
    }
    if let Some(u) = &resp.usage {
        out["usage"] = json!(u);
    }
    if let Some(r) = &resp.routing {
        out["routing"] = r.clone();
    }
    out
}

async fn decisions(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let (req, map_form) = match prepare(&headers, &body) {
        Ok(r) => r,
        Err(e) => return ApiError(e).into_response(),
    };
    let mut ctx = context(RequestType::Decision, &headers, None);
    match state.engine.decision(&mut ctx, req).await {
        Ok(resp) if map_form => Json(to_map_form(&resp)).into_response(),
        Ok(resp) => Json(resp).into_response(),
        Err(e) => ApiError(e).into_response(),
    }
}
