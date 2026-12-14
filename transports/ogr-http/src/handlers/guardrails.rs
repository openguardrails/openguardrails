//! Guardrails API (Bifrost shapes, camelCase as in the Bifrost docs) plus
//! OpenGuardrails extensions for policies and agent hooks.
//!
//! Bifrost:
//! * `GET /api/guardrails` — profiles grouped by provider
//! * `GET|POST|PUT|DELETE /api/guardrails/{provider}` — profiles of one provider
//!   type (`PUT`/`DELETE` take `{"id": …}` in the body)
//! * `POST /api/guardrails/{provider}/verify` — check a profile config (live judge call
//!   for `prompt-guardrail`)
//! * `GET|POST /api/guardrails/rules`, `GET|PUT|DELETE /api/guardrails/rules/{id}`
//! * `POST /api/guardrails/rules/{id}/test` — evaluate sample content against a rule
//!
//! OpenGuardrails:
//! * `GET|POST /api/guardrails/providers`, `GET|PUT|DELETE /api/guardrails/providers/{id}`
//! * `POST /api/guardrails/evaluate` — agent hook / SDK entry point
//! * `POST /api/guardrails/hooks/{claude-code|codex}[?allow=matched|explicit|passthrough]`
//!   — native hook payload in, native hook output out (always 200)
//! * `GET /api/guardrails/templates/{pii|secrets-rules}`
//! * `GET /api/guardrails/agent-action/catalog`: the destructive-action catalog
//! * `GET /api/guardrails/policy-templates`: what policies can be made from
//!   (`[{id, group, policy}]`, group `personal_agent` | `customer_service`)
//! * `GET /api/guardrails/my-data/kinds`: the kinds of personal data a privacy
//!   vault takes, with their default stand-ins
//! * `GET /api/guardrails/findings[?reviewed&decision&policy&surface&handled_by&from&to&q&limit&offset]`,
//!   `GET /api/guardrails/findings/{id}`: what the guardrails flagged, with
//!   the original text, the local detectors' and Ngila's results
//! * `POST /api/guardrails/findings/review`: batch review (`{"ids": [..],
//!   "local": "correct"|"false_positive"|"false_negative"|null, "ngila": .., "note": ..}`)
//! * `GET /api/guardrails/findings/export`: the same filters, as JSON lines
//! * `GET|PUT /api/guardrails/findings/settings`:
//!   `{"retention_days": 30}`

// Handlers return ready-made error responses from small helpers.
#![allow(clippy::result_large_err)]

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_guardrails_gateway::api::{
    ProfileDto, RuleDto, bifrost_profile_item, grouped_profiles, profile_json,
};
use ogr_guardrails_gateway::config::PROVIDER_NAMES;
use ogr_guardrails_gateway::hooks::{self, HookAgent, HookOptions};
use ogr_guardrails_gateway::service::{Domain, ServiceError, TestSample};
use ogr_guardrails_gateway::{AgentEvalRequest, evaluate_agent};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::handlers::util::mgmt_error;
use crate::state::SharedState;

fn scoped_routes(domain: Domain, prefix: &str, records: &str) -> Router<SharedState> {
    let policies = format!("{prefix}/policies");
    let rows = format!("{prefix}/{records}");
    let mut router = Router::new()
        .route(&policies, get(list_policies).post(put_policy))
        .route(
            &format!("{policies}/{{name}}"),
            get(get_policy)
                .put(put_named_policy)
                .patch(rename_policy)
                .delete(delete_policy),
        )
        .route(&rows, get(list_findings))
        .route(&format!("{rows}/export"), get(export_findings))
        .route(&format!("{rows}/review"), post(review_findings))
        .route(&format!("{rows}/{{id}}"), get(get_finding));
    if domain != Domain::Content {
        router = router
            .route(&format!("{prefix}/approvals"), get(list_approvals))
            .route(
                &format!("{prefix}/approvals/{{id}}"),
                axum::routing::put(resolve_approval),
            );
    }
    router.layer(Extension(domain))
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .merge(scoped_routes(Domain::Legacy, "/api/guardrails", "findings"))
        .merge(scoped_routes(
            Domain::Permissions,
            "/api/permissions",
            "decisions",
        ))
        .merge(scoped_routes(
            Domain::Content,
            "/api/guardrails/content",
            "findings",
        ))
        .route("/api/guardrails", get(list_grouped))
        .route(
            "/api/guardrails/agent-action/catalog",
            get(agent_action_catalog),
        )
        .route("/api/guardrails/policy-templates", get(policy_templates))
        .route("/api/guardrails/my-data/kinds", get(my_data_kinds))
        .route(
            "/api/guardrails/findings/settings",
            get(findings_settings).put(put_findings_settings),
        )
        .route("/api/guardrails/rules", get(list_rules).post(create_rule))
        .route(
            "/api/guardrails/rules/{id}",
            get(get_rule).put(update_rule).delete(delete_rule),
        )
        .route("/api/guardrails/rules/{id}/test", post(test_rule))
        .route(
            "/api/guardrails/providers",
            get(list_profiles).post(create_profile),
        )
        .route(
            "/api/guardrails/providers/{id}",
            get(get_profile).put(update_profile).delete(delete_profile),
        )
        .route("/api/guardrails/evaluate", post(evaluate))
        .route("/api/guardrails/hooks/{agent}", post(native_hook))
        .route("/api/guardrails/templates/{name}", get(template))
        .route(
            "/api/guardrails/{provider}",
            get(list_provider)
                .post(create_provider_profile)
                .put(update_provider_profile)
                .delete(delete_provider_profile),
        )
        .route("/api/guardrails/{provider}/verify", post(verify_profile))
}

fn service_error(e: ServiceError) -> Response {
    match e {
        ServiceError::NotFound(m) => mgmt_error(StatusCode::NOT_FOUND, format!("{m} not found")),
        ServiceError::Invalid(m) => mgmt_error(StatusCode::BAD_REQUEST, m),
        ServiceError::Db(e) => mgmt_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn bad_json(e: impl std::fmt::Display) -> Response {
    mgmt_error(
        StatusCode::BAD_REQUEST,
        format!("invalid request body: {e}"),
    )
}

fn known_provider(p: &str) -> Result<(), Response> {
    if PROVIDER_NAMES.contains(&p) {
        Ok(())
    } else {
        Err(mgmt_error(
            StatusCode::NOT_FOUND,
            format!(
                "unknown guardrail provider '{p}' (supported: {})",
                PROVIDER_NAMES.join(", ")
            ),
        ))
    }
}

fn can_review(s: &SharedState, caller: &super::identity::Caller) -> bool {
    use super::identity::{Access, Who};
    s.guardrails.approvals.enabled()
        && caller.who != Who::Open
        && caller.actor.is_none()
        && Access::from_org(&s.governance.org(), caller).can("GuardrailsConfig", "Update")
}

async fn list_approvals(
    State(s): State<SharedState>,
    axum::Extension(caller): axum::Extension<super::identity::Caller>,
) -> Response {
    if !can_review(&s, &caller) {
        return Json(json!({"enabled":false,"pending":[]})).into_response();
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({"enabled":true,"pending":s.guardrails.approvals.list()})),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalReply {
    approve: bool,
}

async fn resolve_approval(
    State(s): State<SharedState>,
    axum::Extension(caller): axum::Extension<super::identity::Caller>,
    Path(id): Path<uuid::Uuid>,
    Json(reply): Json<ApprovalReply>,
) -> Response {
    if !can_review(&s, &caller) {
        return mgmt_error(StatusCode::FORBIDDEN, "Authenticated reviewer required");
    }
    if !s.guardrails.approvals.respond(id, reply.approve) {
        return mgmt_error(StatusCode::GONE, "This request is no longer pending");
    }
    tracing::info!(%id,actor=?caller.who,approved=reply.approve,"permission review completed");
    Json(json!({"id":id,"approved":reply.approve})).into_response()
}

// ---------------------------------------------------------------- findings

use ogr_guardrails_gateway::findings::{FindingFilter, ReviewRequest};

fn db_error(e: impl std::fmt::Display) -> Response {
    mgmt_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

async fn list_findings(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Query(f): Query<FindingFilter>,
) -> Response {
    match s.guardrails.findings().list_in(domain, &f).await {
        Ok((findings, count)) => {
            if domain == Domain::Permissions {
                Json(json!({"decisions":findings,"count":count})).into_response()
            } else {
                Json(json!({"findings": findings, "count": count})).into_response()
            }
        }
        Err(e) => db_error(e),
    }
}

async fn get_finding(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Path(id): Path<i64>,
) -> Response {
    match s.guardrails.findings().get_in(domain, id).await {
        Ok(Some(f)) => Json(f).into_response(),
        Ok(None) => mgmt_error(StatusCode::NOT_FOUND, format!("finding {id} not found")),
        Err(e) => db_error(e),
    }
}

async fn review_findings(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Json(body): Json<Value>,
) -> Response {
    let r: ReviewRequest = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => return bad_json(e),
    };
    if r.ids.is_empty() {
        return mgmt_error(StatusCode::BAD_REQUEST, "ids is empty");
    }
    if r.local.is_none() && r.ngila.is_none() && r.note.is_none() {
        return mgmt_error(
            StatusCode::BAD_REQUEST,
            "nothing to review: give local, ngila or note",
        );
    }
    match s.guardrails.findings().review_in(domain, &r).await {
        Ok(n) => Json(json!({"updated": n})).into_response(),
        Err(e) => db_error(e),
    }
}

/// JSON lines, newest first, in pages so a large export never sits in memory twice.
async fn export_findings(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Query(mut f): Query<FindingFilter>,
) -> Response {
    const PAGE: i64 = 1000;
    let cap = f.limit.unwrap_or(i64::MAX);
    let mut out = String::new();
    let mut offset = f.offset.unwrap_or(0);
    let mut n = 0i64;
    loop {
        f.limit = Some(PAGE.min(cap - n));
        f.offset = Some(offset);
        let (page, _) = match s.guardrails.findings().list_in(domain, &f).await {
            Ok(p) => p,
            Err(e) => return db_error(e),
        };
        for x in &page {
            out.push_str(&serde_json::to_string(x).unwrap_or_default());
            out.push('\n');
        }
        n += page.len() as i64;
        offset += page.len() as i64;
        if (page.len() as i64) < PAGE || n >= cap {
            break;
        }
    }
    (
        [
            (axum::http::header::CONTENT_TYPE, "application/x-ndjson"),
            (
                axum::http::header::CONTENT_DISPOSITION,
                if domain == Domain::Permissions {
                    "attachment; filename=\"permission-decisions.jsonl\""
                } else {
                    "attachment; filename=\"guardrail-findings.jsonl\""
                },
            ),
        ],
        out,
    )
        .into_response()
}

async fn findings_settings(State(s): State<SharedState>) -> Response {
    let days = s.guardrails.findings().retention_days().await;
    Json(json!({"retention_days": days})).into_response()
}

#[derive(Deserialize)]
struct FindingsSettings {
    #[serde(default, alias = "retentionDays")]
    retention_days: Option<i64>,
}

async fn put_findings_settings(State(s): State<SharedState>, Json(body): Json<Value>) -> Response {
    let b: FindingsSettings = match serde_json::from_value(body) {
        Ok(b) => b,
        Err(e) => return bad_json(e),
    };
    let store = s.guardrails.findings();
    if let Some(days) = b.retention_days {
        if !(0..=3650).contains(&days) {
            return mgmt_error(
                StatusCode::BAD_REQUEST,
                "retention_days must be 0 (keep forever) to 3650",
            );
        }
        if let Err(e) = store.set_retention_days(days).await {
            return db_error(e);
        }
    }
    findings_settings(State(s)).await
}

// ------------------------------------------------------------------- rules

#[derive(Deserialize)]
struct Page {
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list_rules(State(s): State<SharedState>, Query(p): Query<Page>) -> Response {
    let profiles = s.guardrails.profiles();
    let all: Vec<RuleDto> = s
        .guardrails
        .rules()
        .iter()
        .map(|r| RuleDto::from_config(r, &profiles))
        .collect();
    let count = all.len();
    let offset = p.offset.unwrap_or(0).min(count);
    let limit = p.limit.unwrap_or(count.max(1));
    let rules: Vec<RuleDto> = all.into_iter().skip(offset).take(limit).collect();
    Json(json!({"count": count, "limit": limit, "offset": offset, "rules": rules})).into_response()
}

async fn get_rule(State(s): State<SharedState>, Path(id): Path<i64>) -> Response {
    match s.guardrails.rule(id) {
        Ok(r) => Json(RuleDto::from_config(&r, &s.guardrails.profiles())).into_response(),
        Err(e) => service_error(e),
    }
}

fn parse_rule(
    s: &SharedState,
    body: Value,
) -> Result<ogr_guardrails_gateway::RuleConfig, Response> {
    let dto: RuleDto = serde_json::from_value(body).map_err(bad_json)?;
    dto.into_config(&s.guardrails.profiles())
        .map_err(|e| mgmt_error(StatusCode::BAD_REQUEST, e))
}

async fn create_rule(State(s): State<SharedState>, Json(body): Json<Value>) -> Response {
    let rule = match parse_rule(&s, body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match s.guardrails.create_rule(rule).await {
        Ok(r) => (
            StatusCode::CREATED,
            Json(json!({
                "message": "Guardrail rule created successfully",
                "rule": RuleDto::from_config(&r, &s.guardrails.profiles()),
            })),
        )
            .into_response(),
        Err(e) => service_error(e),
    }
}

async fn update_rule(
    State(s): State<SharedState>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    let rule = match parse_rule(&s, body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    match s.guardrails.update_rule(id, rule).await {
        Ok(r) => Json(json!({
            "message": "Guardrail rule updated successfully",
            "rule": RuleDto::from_config(&r, &s.guardrails.profiles()),
        }))
        .into_response(),
        Err(e) => service_error(e),
    }
}

async fn delete_rule(State(s): State<SharedState>, Path(id): Path<i64>) -> Response {
    match s.guardrails.delete_rule(id).await {
        Ok(()) => Json(json!({"message": "Guardrail rule deleted successfully"})).into_response(),
        Err(e) => service_error(e),
    }
}

async fn test_rule(
    State(s): State<SharedState>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    let sample: TestSample = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    match s.guardrails.test_rule(id, sample).await {
        Ok((outcome, segments)) => {
            let redacted: Vec<String> = segments.into_iter().map(|s| s.text).collect();
            Json(json!({
                "decision": outcome.decision,
                "reason": outcome.reason,
                "results": outcome.results,
                "judgeCalls": outcome.judge_calls,
                "redactedContent": redacted,
                "redactionMapping": outcome.redaction.mapping,
            }))
            .into_response()
        }
        Err(e) => service_error(e),
    }
}

// ---------------------------------------------------------------- profiles

async fn list_grouped(State(s): State<SharedState>) -> Response {
    Json(grouped_profiles(&s.guardrails.profiles())).into_response()
}

async fn list_profiles(State(s): State<SharedState>) -> Response {
    let list: Vec<Value> = s.guardrails.profiles().iter().map(profile_json).collect();
    Json(json!({"count": list.len(), "providers": list})).into_response()
}

async fn get_profile(State(s): State<SharedState>, Path(id): Path<i64>) -> Response {
    match s.guardrails.profile(id) {
        Ok(p) => Json(profile_json(&p)).into_response(),
        Err(e) => service_error(e),
    }
}

async fn create_profile(State(s): State<SharedState>, Json(body): Json<Value>) -> Response {
    let dto: ProfileDto = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    let Some(provider) = dto.provider_name.clone() else {
        return mgmt_error(StatusCode::BAD_REQUEST, "providerName is required");
    };
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    match s
        .guardrails
        .create_profile(dto.into_config(&provider))
        .await
    {
        Ok(p) => (StatusCode::CREATED, Json(profile_json(&p))).into_response(),
        Err(e) => service_error(e),
    }
}

async fn update_profile(
    State(s): State<SharedState>,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Response {
    // Console PUT sends the whole profile: replace the config.
    apply_profile_update(&s, id, body, None).await
}

async fn apply_profile_update(
    s: &SharedState,
    id: i64,
    body: Value,
    provider: Option<&str>,
) -> Response {
    let dto: ProfileDto = match serde_json::from_value(body.clone()) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    if let Some(p) = provider {
        match s.guardrails.profile(id) {
            Ok(existing) if existing.provider_name != p => {
                return mgmt_error(
                    StatusCode::BAD_REQUEST,
                    format!("profile {id} is a '{}' profile", existing.provider_name),
                );
            }
            Err(e) => return service_error(e),
            _ => {}
        }
    }
    let timeout = body.get("timeout").map(|t| t.as_u64());
    match s
        .guardrails
        .update_profile(
            id,
            dto.name,
            dto.enabled,
            timeout,
            dto.config,
            provider.is_none(),
        )
        .await
    {
        Ok(p) if provider.is_some() => Json(bifrost_profile_item(&p)).into_response(),
        Ok(p) => Json(profile_json(&p)).into_response(),
        Err(e) => service_error(e),
    }
}

async fn delete_profile(State(s): State<SharedState>, Path(id): Path<i64>) -> Response {
    match s.guardrails.delete_profile(id).await {
        Ok(()) => {
            Json(json!({"message": "Guardrail profile deleted successfully"})).into_response()
        }
        Err(e) => service_error(e),
    }
}

async fn list_provider(State(s): State<SharedState>, Path(provider): Path<String>) -> Response {
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    let configs: Vec<Value> = s
        .guardrails
        .profiles()
        .iter()
        .filter(|p| p.provider_name == provider)
        .map(bifrost_profile_item)
        .collect();
    Json(json!({"name": provider, "configs": configs})).into_response()
}

async fn create_provider_profile(
    State(s): State<SharedState>,
    Path(provider): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    let dto: ProfileDto = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    match s
        .guardrails
        .create_profile(dto.into_config(&provider))
        .await
    {
        Ok(p) => (StatusCode::CREATED, Json(bifrost_profile_item(&p))).into_response(),
        Err(e) => service_error(e),
    }
}

fn body_id(body: &Value) -> Result<i64, Response> {
    body.get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| mgmt_error(StatusCode::BAD_REQUEST, "id is required"))
}

async fn update_provider_profile(
    State(s): State<SharedState>,
    Path(provider): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    let id = match body_id(&body) {
        Ok(id) => id,
        Err(r) => return r,
    };
    apply_profile_update(&s, id, body, Some(&provider)).await
}

async fn delete_provider_profile(
    State(s): State<SharedState>,
    Path(provider): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    let id = match body_id(&body) {
        Ok(id) => id,
        Err(r) => return r,
    };
    match s.guardrails.profile(id) {
        Ok(p) if p.provider_name != provider => {
            return mgmt_error(
                StatusCode::NOT_FOUND,
                format!("{provider} profile {id} not found"),
            );
        }
        Err(e) => return service_error(e),
        _ => {}
    }
    match s.guardrails.delete_profile(id).await {
        Ok(()) => {
            Json(json!({"message": "Guardrail profile deleted successfully"})).into_response()
        }
        Err(e) => service_error(e),
    }
}

/// Check a profile config without saving. For `prompt-guardrail` this makes a
/// live judge call on the dummy text `"test"` (Bifrost semantics).
async fn verify_profile(
    State(s): State<SharedState>,
    Path(provider): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(r) = known_provider(&provider) {
        return r;
    }
    let dto: ProfileDto = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    let mut cfg = dto.into_config(&provider);
    // Merge with the stored profile when re-verifying an existing one.
    if cfg.id > 0
        && let Ok(existing) = s.guardrails.profile(cfg.id)
    {
        let mut merged = existing.config.clone();
        merged.extend(
            cfg.config
                .into_iter()
                .filter(|(_, v)| v.as_str() != Some("********")),
        );
        cfg.config = merged;
    }
    if let Err(e) = s.guardrails.engine().validate_profile(&cfg) {
        return mgmt_error(StatusCode::BAD_REQUEST, e);
    }
    if provider != "prompt-guardrail" {
        return Json(json!({"valid": true, "message": "configuration is valid"})).into_response();
    }
    match s.guardrails.verify_judge(&cfg).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => mgmt_error(StatusCode::BAD_REQUEST, e),
    }
}

// --------------------------------------------------------------- policies

async fn list_policies(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
) -> Response {
    let policies: Vec<_> = s
        .guardrails
        .policies()
        .into_iter()
        .filter(|p| domain.accepts(p))
        .collect();
    Json(json!({"policies": policies, "count": policies.len()})).into_response()
}

async fn get_policy(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Path(name): Path<String>,
) -> Response {
    match s.guardrails.policy(&name) {
        Ok(p) if !domain.accepts(&p) => mgmt_error(StatusCode::NOT_FOUND, "policy not found"),
        Ok(p) => Json(p).into_response(),
        Err(e) => service_error(e),
    }
}

async fn save_policy(
    domain: Domain,
    s: &SharedState,
    body: Value,
    name: Option<String>,
) -> Response {
    let mut body = body;
    // The name in the path is the policy's name.
    if let (Some(name), Some(o)) = (&name, body.as_object_mut()) {
        o.insert("name".into(), json!(name));
    }
    let policy: ogr_guardrails_gateway::policy::Policy = match serde_json::from_value(body) {
        Ok(p) => p,
        Err(e) => return bad_json(e),
    };
    match s.guardrails.put_policy_in(domain, policy.clone()).await {
        Ok(created) => (
            if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(policy),
        )
            .into_response(),
        Err(e) => service_error(e),
    }
}

async fn put_policy(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Json(body): Json<Value>,
) -> Response {
    save_policy(domain, &s, body, None).await
}

async fn put_named_policy(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    save_policy(domain, &s, body, Some(name)).await
}

async fn rename_policy(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let policy = match serde_json::from_value(body) {
        Ok(p) => p,
        Err(e) => return bad_json(e),
    };
    match s.guardrails.rename_policy_in(domain, &name, policy).await {
        Ok(p) => Json(p).into_response(),
        Err(e) => service_error(e),
    }
}

/// The destructive-action catalog of agent-action policies.
async fn agent_action_catalog() -> Response {
    Json(ogr_guardrails_gateway::providers::catalog::CATALOG).into_response()
}

async fn policy_templates() -> Response {
    Json(ogr_guardrails_gateway::policy::templates()).into_response()
}

async fn my_data_kinds() -> Response {
    Json(ogr_guardrails_gateway::providers::my_data::KINDS).into_response()
}

async fn delete_policy(
    Extension(domain): Extension<Domain>,
    State(s): State<SharedState>,
    Path(name): Path<String>,
) -> Response {
    match s.guardrails.delete_policy_in(domain, &name).await {
        Ok(()) => Json(json!({"message": "Guardrail policy deleted successfully"})).into_response(),
        Err(e) => service_error(e),
    }
}

// --------------------------------------------------------------- evaluate

/// An agent sends its virtual key's value. Policies are scoped by the key's
/// id and its owner, as on the gateway: the key's team, customer and user
/// replace what the request says.
pub(crate) fn with_key_owner(s: &SharedState, req: &mut AgentEvalRequest) {
    let Some(vk) = req
        .virtual_key
        .as_deref()
        .and_then(|v| s.governance.find_virtual_key(v))
    else {
        return;
    };
    req.virtual_key = Some(vk.id);
    if vk.team_id.is_some() {
        req.team = vk.team_id;
    }
    if vk.customer_id.is_some() {
        req.customer = vk.customer_id;
    }
    if vk.user_id.is_some() {
        req.user = vk.user_id;
    }
}

async fn evaluate(
    State(s): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut req: AgentEvalRequest = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(e) => return bad_json(e),
    };
    for (k, v) in &headers {
        if let Ok(v) = v.to_str() {
            req.headers
                .entry(k.as_str().to_ascii_lowercase())
                .or_insert_with(|| v.to_string());
        }
    }
    if req.virtual_key.is_none() {
        req.virtual_key = req.headers.get("x-ogr-vk").cloned();
    }
    with_key_owner(&s, &mut req);
    let surface = req.surface.clone();
    let tool = req.tool_name.clone().unwrap_or_default();
    let (resp, _outcome) = evaluate_agent(s.guardrails.engine(), req).await;
    if resp.decision != ogr_guardrails_gateway::Decision::Allow {
        tracing::info!(
            surface = %surface,
            tool = %tool,
            decision = resp.decision.as_str(),
            reason = resp.reason.as_deref().unwrap_or(""),
            "guardrail agent decision"
        );
    }
    Json(resp).into_response()
}

/// Native agent hook adapter. Always answers 200 with the agent's hook JSON
/// (`{}` = no opinion) so a hook never breaks the agent.
async fn native_hook(
    State(s): State<SharedState>,
    Path(agent): Path<String>,
    Query(opts): Query<HookOptions>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(agent) = HookAgent::parse(&agent) else {
        return mgmt_error(
            StatusCode::NOT_FOUND,
            format!("unknown hook agent '{agent}' (supported: claude-code, codex)"),
        );
    };
    let (out, resp) = hooks::handle(s.guardrails.engine(), agent, &payload, &opts).await;
    if let Some(r) = resp
        && r.decision != ogr_guardrails_gateway::Decision::Allow
    {
        tracing::info!(
            surface = agent.surface(),
            event = payload
                .get("hook_event_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            tool = payload
                .get("tool_name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            decision = r.decision.as_str(),
            reason = r.reason.as_deref().unwrap_or(""),
            "guardrail hook decision"
        );
    }
    Json(out).into_response()
}

// -------------------------------------------------------------- templates

async fn template(Path(name): Path<String>) -> Response {
    match name.as_str() {
        "pii" => {
            Json(ogr_guardrails_gateway::providers::regex::pii_template_config()).into_response()
        }
        "secrets-rules" => {
            Json(json!({"rules": ogr_guardrails_gateway::providers::secrets::rule_ids()}))
                .into_response()
        }
        _ => mgmt_error(StatusCode::NOT_FOUND, format!("unknown template '{name}'")),
    }
}

#[cfg(test)]
mod tests {

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    async fn app() -> Router {
        let state = crate::state::test_state(None).await;
        state
            .guardrails
            .bootstrap(None, &state.engine)
            .await
            .unwrap();
        routes().with_state(state)
    }

    async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn crud_evaluate_and_hooks() {
        let app = app().await;
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/agent-action",
            json!({"name": "actions", "enabled": true, "config": {"soft_block": ["Bash(rm -rf *)"]}}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        let pid = v["id"].as_i64().unwrap();
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/rules",
            json!({"name": "agent", "target": "agent_tool", "celExpression": "tool_name == \"Bash\"",
                   "applyTo": "input", "selectedGuardrailProfiles": [format!("agent-action:{pid}")]}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        let rid = v["rule"]["id"].as_i64().unwrap();
        let (_, v) = call(&app, "GET", "/api/guardrails/rules", Value::Null).await;
        assert_eq!(v["count"], json!(1));
        assert_eq!(
            v["rules"][0]["selectedGuardrailProfiles"][0],
            json!(format!("agent-action:{pid}"))
        );
        let (_, v) = call(&app, "GET", "/api/guardrails", Value::Null).await;
        assert!(v.as_array().unwrap().iter().any(|g| g["name"] == "agent-action" && g["configs"].as_array().unwrap().len() == 1));

        // evaluate
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            json!({"surface": "claude-code", "phase": "tool_call", "tool_name": "Bash",
                   "tool_input": {"command": "rm -rf build"}, "session": "s", "cwd": "/repo"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["decision"], json!("hard_block")); // the built-in agent-action asks, and no Ngila answers

        // a catalog-flagged command with no Ngila: hard block, pointing at auto mode
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            json!({"surface": "claude-code", "phase": "tool_call", "tool_name": "Bash",
                   "tool_input": {"command": "terraform apply"}, "session": "s", "cwd": "/repo"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["decision"], json!("hard_block"), "{v}");
        assert!(
            v["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("auto mode"),
            "{v}"
        );
        let (st, v) = call(
            &app,
            "GET",
            "/api/guardrails/agent-action/catalog",
            Value::Null,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(!v.as_array().unwrap().is_empty());
        let (_, v) = call(&app, "GET", "/api/guardrails/policy-templates", Value::Null).await;
        let groups: Vec<(&str, &str)> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["id"].as_str().unwrap(), t["group"].as_str().unwrap()))
            .collect();
        assert_eq!(
            groups,
            [
                ("agent_action", "personal_agent"),
                ("secrets_vault", "personal_agent"),
                ("privacy_vault", "personal_agent"),
                ("topic_restriction", "customer_service"),
                ("customer_service_injection", "customer_service"),
            ]
        );
        let (_, v) = call(&app, "GET", "/api/guardrails/my-data/kinds", Value::Null).await;
        assert!(
            v.as_array()
                .unwrap()
                .iter()
                .any(|k| k["id"] == "ssn" && k["default_fake"] == "078-05-1120")
        );

        // native Claude Code hook payload
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/hooks/claude-code",
            json!({"session_id": "s", "cwd": "/repo", "hook_event_name": "PreToolUse",
                   "tool_name": "Bash", "tool_input": {"command": "rm -rf build"}}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));

        // test endpoint
        let (st, v) = call(
            &app,
            "POST",
            &format!("/api/guardrails/rules/{rid}/test"),
            json!({"toolName": "Bash", "toolInput": {"command": "rm -rf /"}}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["decision"], json!("soft_block"));

        // validation errors use the SendError shape
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/rules",
            json!({"name": "x", "celExpression": "(("}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(v["error"]["message"].as_str().unwrap().contains("CEL"));
        let (st, _) = call(&app, "GET", "/api/guardrails/bedrock", Value::Null).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Bifrost-style profile update / delete by body id
        let (st, v) = call(
            &app,
            "PUT",
            "/api/guardrails/agent-action",
            json!({"id": pid, "enabled": false}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["enabled"], json!(false));
        let (st, _) = call(
            &app,
            "DELETE",
            "/api/guardrails/agent-action",
            json!({"id": pid}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/guardrails/rules/{rid}"),
            Value::Null,
        )
        .await;
        assert_eq!(v["selectedGuardrailProfiles"], json!([]));
        let (st, _) = call(
            &app,
            "DELETE",
            &format!("/api/guardrails/rules/{rid}"),
            Value::Null,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (_, v) = call(&app, "GET", "/api/guardrails/templates/pii", Value::Null).await;
        assert_eq!(v["patterns"].as_array().unwrap().len(), 5);
    }

    /// Shapes the Console (ui/lib/store/apis/guardrailsApi.ts) reads.
    #[tokio::test]
    async fn console_shapes() {
        let app = app().await;
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/providers",
            json!({"provider_name": "openguardrails", "policy_name": "s1", "enabled": true,
                   "config": {"api_key": "sk-literal", "guardrails": [{"type": "prompt_injection"}]}}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{v}");
        assert_eq!(v["provider_name"], json!("openguardrails"));
        assert_eq!(v["policy_name"], json!("s1"));
        assert_eq!(v["config"]["api_key"], json!("********"));
        let id = v["id"].as_i64().unwrap();
        // Console PUT echoes the masked key and replaces the config.
        let (st, v) = call(
            &app,
            "PUT",
            &format!("/api/guardrails/providers/{id}"),
            json!({"id": id, "provider_name": "openguardrails", "policy_name": "s1-2", "enabled": true,
                   "config": {"api_key": "********", "guardrails": []}}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["policy_name"], json!("s1-2"));
        assert_eq!(v["config"]["guardrails"], json!([]));
        let (_, v) = call(&app, "GET", "/api/guardrails/providers", Value::Null).await;
        assert_eq!(v["providers"][0]["config"]["api_key"], json!("********"));
    }

    #[tokio::test]
    async fn renaming_default_policy_keeps_one_policy_and_rejects_duplicates() {
        let app = app().await;
        let original = "/api/guardrails/policies/privacy-vault";
        let (status, mut vault) = call(&app, "GET", original, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        vault["name"] = json!("secrets-vault");
        let (status, _) = call(&app, "PATCH", original, vault.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&app, "GET", original, Value::Null).await;
        assert_eq!(status, StatusCode::OK);

        vault["name"] = json!("personal-info");
        let (status, renamed) = call(&app, "PATCH", original, vault.clone()).await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed, vault);
        let (status, _) = call(&app, "GET", original, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, persisted) = call(
            &app,
            "GET",
            "/api/guardrails/policies/personal-info",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(persisted, vault);
    }

    #[tokio::test]
    async fn privacy_vault_swaps_the_users_own_values() {
        let app = app().await;
        let (_, mut vault) = call(
            &app,
            "GET",
            "/api/guardrails/policies/privacy-vault",
            Value::Null,
        )
        .await;
        assert_eq!(vault["template"], json!("privacy_vault"), "{vault}");
        assert_eq!(vault["enabled"], json!(true));
        vault["detect"]["entries"] = json!([
            {"kind": "phone", "value": "415-555-2671"},
            {"kind": "custom", "value": "Project Falcon", "fake": "Project Heron"}]);
        let (st, v) = call(&app, "PUT", "/api/guardrails/policies/privacy-vault", vault).await;
        assert!(st.is_success(), "{v}");
        let (_, v) = call(&app, "POST", "/api/guardrails/evaluate",
            json!({"surface": "sdk", "phase": "input", "content": "Call me at (415) 555-2671 about Project Falcon."})).await;
        assert_eq!(v["decision"], json!("redact"), "{v}");
        assert_eq!(
            v["updated_content"],
            json!("Call me at (202) 555-0143 about Project Heron."),
            "{v}"
        );
        let back: std::collections::BTreeMap<String, String> =
            serde_json::from_value(v["restore"].clone()).unwrap();
        assert_eq!(
            ogr_guardrails_gateway::redact::restore(
                "Calling 202-555-0143 re Project Heron.",
                &back
            ),
            "Calling 415-555-2671 re Project Falcon."
        );
        // The finding keeps the stand-ins, never the user's values.
        let (_, v) = call(
            &app,
            "GET",
            "/api/guardrails/findings?policy=privacy-vault",
            Value::Null,
        )
        .await;
        let f = &v["findings"][0];
        assert_eq!(
            f["content"],
            json!("Call me at (202) 555-0143 about Project Heron."),
            "{v}"
        );
        assert!(
            !v.to_string().contains("2671") && !v.to_string().contains("Falcon"),
            "{v}"
        );
        // A stand-in is required for your own strings.
        let (_, mut vault) = call(
            &app,
            "GET",
            "/api/guardrails/policies/privacy-vault",
            Value::Null,
        )
        .await;
        vault["detect"]["entries"] = json!([{"kind": "custom", "value": "Falcon"}]);
        let (st, _) = call(&app, "PUT", "/api/guardrails/policies/privacy-vault", vault).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn exceptions_are_findings() {
        let app = app().await;
        let (st, v) = call(
            &app,
            "PUT",
            "/api/guardrails/policies/agent-action",
            json!({"name":"agent-action", "apply_to": ["tool_call"],
                   "detect": {"type": "agent_action", "deny":["Bash(make deploy*)"],
                              "allow": ["Bash(git reset --hard)"], "catalog": true}}),
        )
        .await;
        assert!(st.is_success(), "{v}");
        let (_, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            json!({"surface": "sdk", "phase": "tool_call", "tool_name": "Bash",
                   "tool_input": {"command": "git reset --hard"}}),
        )
        .await;
        assert_eq!(v["decision"], json!("allow"), "{v}");
        let (_, v) = call(
            &app,
            "GET",
            "/api/guardrails/findings?handled_by=user_allow",
            Value::Null,
        )
        .await;
        assert_eq!(v["count"], json!(1), "{v}");
        let f = &v["findings"][0];
        assert_eq!(f["decision"], json!("allow"));
        let d = &f["local"][0]["detections"][0];
        assert_eq!(d["category"], json!("allow:Bash(git reset --hard)"), "{f}");
        assert!(
            d["description"]
                .as_str()
                .unwrap()
                .contains("git.discard-local-work"),
            "{f}"
        );
    }

    #[tokio::test]
    async fn findings_are_recorded_and_reviewed() {
        let app = app().await;
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/policies",
            json!({"name": "no-deploy", "apply_to": ["tool_call"],
                   "detect": {"type": "agent_action", "soft_block": ["Bash(make deploy*)"], "catalog": false}}),
        )
        .await;
        assert!(st.is_success(), "{v}");
        let eval = |surface: &str, body: Value| {
            let mut b = body;
            b["surface"] = json!(surface);
            b["session"] = json!("rev");
            b
        };
        // Blocked by the user's list.
        let (_, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            eval(
                "claude-code",
                json!({"phase": "tool_call", "tool_name": "Bash",
                "tool_input": {"command": "make deploy"}}),
            ),
        )
        .await;
        assert_eq!(v["decision"], json!("soft_block"), "{v}");
        // Flagged by the catalog, hard block without Ngila.
        let (_, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            eval(
                "codex",
                json!({"phase": "tool_call", "tool_name": "Bash",
                "tool_input": {"command": "terraform apply"}}),
            ),
        )
        .await;
        assert_eq!(v["decision"], json!("hard_block"), "{v}");
        // Redacted by the secrets vault.
        let token = "ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789";
        let (_, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            eval(
                "sdk",
                json!({"phase": "input", "content": format!("deploy with {token} please")}),
            ),
        )
        .await;
        assert_eq!(v["decision"], json!("redact"), "{v}");
        // Nothing to say: no finding.
        let (_, v) = call(
            &app,
            "POST",
            "/api/guardrails/evaluate",
            eval(
                "sdk",
                json!({"phase": "tool_call", "tool_name": "Bash",
                "tool_input": {"command": "ls"}}),
            ),
        )
        .await;
        assert_eq!(v["decision"], json!("allow"), "{v}");

        let (st, v) = call(&app, "GET", "/api/guardrails/findings", Value::Null).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["count"], json!(3), "{v}");
        let all = v["findings"].as_array().unwrap().clone();
        let by = |surface: &str| {
            all.iter()
                .find(|f| f["surface"] == surface)
                .unwrap()
                .clone()
        };

        let blocked = by("claude-code");
        assert_eq!(blocked["decision"], json!("soft_block"));
        assert_eq!(blocked["point"], json!("tool_call"));
        assert_eq!(blocked["tool_name"], json!("Bash"));
        assert_eq!(blocked["session"], json!("rev"));
        assert_eq!(blocked["policies"], json!(["no-deploy"]));
        assert_eq!(blocked["local"][0]["provider"], json!("agent-action"));
        assert_eq!(blocked["ngila"], json!([]));
        assert_eq!(blocked["review"]["reviewed_at"], Value::Null);

        let flagged = by("codex");
        assert_eq!(flagged["policies"], json!(["agent-action"]));
        assert!(
            flagged["local"][0]["detections"][0]["category"]
                .as_str()
                .unwrap()
                .starts_with("destructive:"),
            "{flagged}"
        );
        assert_eq!(
            flagged["ngila"][0]["status"],
            json!("not_configured"),
            "{flagged}"
        );
        assert_eq!(flagged["ngila"][0]["escalation"], json!(true));
        assert!(flagged["reason"].as_str().unwrap().contains("auto mode"));

        let redacted = by("sdk");
        assert_eq!(redacted["decision"], json!("redact"));
        assert_eq!(redacted["local"][0]["provider"], json!("secrets"));
        let content = redacted["content"].as_str().unwrap();
        let span = &redacted["spans"][0];
        let (a, b) = (
            span["start"].as_u64().unwrap() as usize,
            span["end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&content[a..b], token, "{redacted}");

        // Filters.
        let count = |q: &str| {
            let app = app.clone();
            let uri = format!("/api/guardrails/findings?{q}");
            async move { call(&app, "GET", &uri, Value::Null).await.1["count"].clone() }
        };
        assert_eq!(count("decision=redact").await, json!(1));
        assert_eq!(count("decision=soft_block,hard_block").await, json!(2));
        assert_eq!(count("surface=codex").await, json!(1));
        assert_eq!(count("policy=agent-action").await, json!(1));
        assert_eq!(count("q=terraform").await, json!(1));
        assert_eq!(count("from=0&to=1").await, json!(0));
        assert_eq!(count("handled_by=user_block").await, json!(1));
        assert_eq!(count("handled_by=builtin").await, json!(2));
        // Ngila is not set up here: it answered nothing.
        assert_eq!(count("handled_by=ngila").await, json!(0));

        // Batch review.
        let ids = [blocked["id"].clone(), flagged["id"].clone()];
        let (st, v) = call(
            &app,
            "POST",
            "/api/guardrails/findings/review",
            json!({"ids": ids, "local": "correct", "ngila": "false_positive", "note": "checked"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["updated"], json!(2));
        assert_eq!(count("reviewed=false").await, json!(1));
        assert_eq!(count("reviewed=true").await, json!(2));
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/guardrails/findings/{}", ids[1]),
            Value::Null,
        )
        .await;
        assert_eq!(v["review"]["local"], json!("correct"));
        assert_eq!(v["review"]["ngila"], json!("false_positive"));
        let (st, _) = call(
            &app,
            "POST",
            "/api/guardrails/findings/review",
            json!({"ids": [ids[1]], "local": "incorrect"}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["review"]["note"], json!("checked"));
        assert!(v["review"]["reviewed_at"].is_number());
        // Left out: unchanged. Everything cleared: unreviewed again.
        call(
            &app,
            "POST",
            "/api/guardrails/findings/review",
            json!({"ids": [ids[1]], "ngila": "correct"}),
        )
        .await;
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/guardrails/findings/{}", ids[1]),
            Value::Null,
        )
        .await;
        assert_eq!(v["review"]["local"], json!("correct"));
        assert_eq!(v["review"]["ngila"], json!("correct"));
        call(
            &app,
            "POST",
            "/api/guardrails/findings/review",
            json!({"ids": [ids[1]], "local": null, "ngila": null, "note": null}),
        )
        .await;
        assert_eq!(count("reviewed=false").await, json!(2));
        let (st, _) = call(
            &app,
            "POST",
            "/api/guardrails/findings/review",
            json!({"ids": []}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = call(&app, "GET", "/api/guardrails/findings/999999", Value::Null).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Export: JSON lines.
        let req = Request::builder()
            .uri("/api/guardrails/findings/export?reviewed=true")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes.to_vec())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], ids[0]);

        // Retention.
        let (_, v) = call(
            &app,
            "GET",
            "/api/guardrails/findings/settings",
            Value::Null,
        )
        .await;
        assert_eq!(v["retention_days"], json!(30));
        let (st, v) = call(
            &app,
            "PUT",
            "/api/guardrails/findings/settings",
            json!({"retention_days": 7}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let (st, _) = call(
            &app,
            "PUT",
            "/api/guardrails/findings/settings",
            json!({"retention_days": -1}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(count("").await, json!(3));
    }

    #[tokio::test]
    async fn permission_routes_preserve_legacy_policies_and_isolate_mutations() {
        let app = app().await;
        let get = |uri| call(&app, "GET", uri, Value::Null);
        let (_, legacy) = get("/api/guardrails/policies").await;
        let (_, tools) = get("/api/permissions/policies").await;
        let (_, content) = get("/api/guardrails/content/policies").await;
        assert_eq!(legacy["count"], 4);
        assert_eq!(tools["count"], 2);
        assert_eq!(content["count"], 2);
        assert_eq!(
            get("/api/permissions/policies/secrets-vault").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get("/api/guardrails/content/policies/agent-action").await.0,
            StatusCode::NOT_FOUND
        );
        let policy =
            json!({"apply_to":["tool_call"],"detect":{"type":"permissions","deny":["Bash"]}});
        let wrong = json!({"apply_to":["input"],"detect":"secrets"});
        for (uri, body) in [
            ("/api/permissions/policies/secrets-vault", policy.clone()),
            ("/api/permissions/policies/new", wrong.clone()),
            (
                "/api/guardrails/content/policies/agent-action",
                wrong.clone(),
            ),
            ("/api/guardrails/content/policies/new", policy.clone()),
        ] {
            assert_eq!(
                call(&app, "PUT", uri, body).await.0,
                StatusCode::BAD_REQUEST,
                "{uri}"
            );
        }
        assert_eq!(
            call(
                &app,
                "DELETE",
                "/api/permissions/policies/secrets-vault",
                Value::Null
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "PUT", "/api/permissions/policies/new", policy.clone())
                .await
                .0,
            StatusCode::CREATED
        );
        let mut renamed = policy;
        renamed["name"] = json!("renamed");
        assert_eq!(
            call(&app, "PATCH", "/api/permissions/policies/new", renamed)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            get("/api/guardrails/policies/renamed").await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                &app,
                "DELETE",
                "/api/permissions/policies/renamed",
                Value::Null
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(get("/api/guardrails/policies").await.1, legacy);
    }

    #[tokio::test]
    async fn decisions_and_findings_are_scoped_before_paging_and_review() {
        let app = app().await;
        let get = |uri| call(&app, "GET", uri, Value::Null);
        let policy = json!({"apply_to":["tool_call"],"detect":{"type":"permissions","deny":["Bash(release)"]}});
        assert_eq!(
            call(
                &app,
                "PUT",
                "/api/permissions/policies/agent-action",
                policy
            )
            .await
            .0,
            StatusCode::OK
        );
        let content = json!({"apply_to":["tool_call"],"detect":{"type":"regex","patterns":[{"pattern":"release"}]},"action":"detect_only"});
        assert_eq!(
            call(
                &app,
                "PUT",
                "/api/guardrails/content/policies/content",
                content
            )
            .await
            .0,
            StatusCode::CREATED
        );
        for cmd in ["release", "echo safe-private-argument"] {
            let (_, out) = call(
                &app,
                "POST",
                "/api/guardrails/evaluate",
                json!({"tool_name":"Bash","tool_input":{"command":cmd}}),
            )
            .await;
            assert_eq!(
                out["decision"],
                if cmd == "release" {
                    "hard_block"
                } else {
                    "allow"
                }
            );
        }
        let (_, page) = get("/api/permissions/decisions?limit=1").await;
        assert_eq!(page["count"], 2, "{page}");
        let row = &page["decisions"][0];
        assert_eq!(row["routine"], true);
        assert_eq!(row["tool_name"], "Bash");
        assert!(!row.to_string().contains("safe-private-argument"));
        let (_, blocked) = get("/api/permissions/decisions?decision=hard_block").await;
        let (_, content) = get("/api/guardrails/content/findings").await;
        assert_eq!(content["count"], 1, "{content}");
        assert_eq!(content["findings"][0]["policies"], json!(["content"]));
        assert_eq!(content["findings"][0]["decision"], "allow");
        assert_eq!(blocked["decisions"][0]["policies"], json!(["agent-action"]));
        let cid = content["findings"][0]["id"].as_i64().unwrap();
        let pid = blocked["decisions"][0]["id"].as_i64().unwrap();
        assert_eq!(
            call(
                &app,
                "GET",
                &format!("/api/permissions/decisions/{cid}"),
                Value::Null
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        let (_, r) = call(
            &app,
            "POST",
            "/api/permissions/decisions/review",
            json!({"ids":[cid,pid],"local":"correct"}),
        )
        .await;
        assert_eq!(r["updated"], 1, "{r}");
        assert_eq!(
            get("/api/guardrails/content/findings?reviewed=true")
                .await
                .1["count"],
            0
        );
        assert_eq!(
            get("/api/permissions/decisions?reviewed=true").await.1["count"],
            1
        );
        assert_eq!(get("/api/guardrails/findings").await.1["count"], 2);
    }
}
