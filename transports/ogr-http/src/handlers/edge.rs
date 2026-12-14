//! Edge control plane: admin API (`/api/edge/*`) and the device API
//! (`/edge/v1/*`), which authenticates with device tokens instead of the
//! dashboard session.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use ogr_edge_control::EdgeError;
use ogr_edge_control::inventory::Kind;
use ogr_edge_proto::{
    Approval, EdgeSettings, EnrollRequest, Inventory, McpInspect, McpVerdict, SignRequest,
};
use ogr_guardrails_gateway::agent::{AgentEvalRequest, AgentPhase, evaluate_agent};
use serde::Deserialize;
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/edge/config", get(get_config).put(put_config))
        .route("/api/edge/ca", get(get_ca).post(generate_ca))
        .route("/api/edge/ca/certificate", get(ca_certificate))
        .route(
            "/api/edge/enrollment-tokens",
            get(list_tokens).post(create_token),
        )
        .route("/api/edge/enrollment-tokens/{id}", delete(delete_token))
        .route("/api/edge/devices", get(list_devices))
        .route("/api/edge/devices/{id}", delete(delete_device))
        .route("/api/edge/apps", get(list_apps))
        .route("/api/edge/mcp-servers", get(list_mcp))
        .route("/api/edge/approvals", post(decide))
        .route("/edge/v1/inventory", post(inventory))
        .route("/edge/v1/mcp/inspect", post(mcp_inspect))
        .route("/edge/v1/inspect", post(prompt_inspect))
        .route("/edge/v1/models", get(allowed_models))
        .route("/edge/v1/usage", get(usage))
        .route("/edge/v1/key", post(select_key))
        .route("/edge/v1/enroll", post(enroll))
        .route("/api/edge/signin", get(signin))
        .route("/api/edge/signin/complete", get(signin_complete))
        .route("/edge/v1/config", get(agent_config))
        .route("/edge/v1/sign", post(sign))
}

pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    state.edge.ensure_schema().await
}

impl From<EdgeError> for ApiErr {
    fn from(e: EdgeError) -> Self {
        match e {
            EdgeError::NotFound(m) => err(404, m),
            EdgeError::Invalid(m) => err(400, m),
            EdgeError::Unauthorized(m) => err(401, m),
            EdgeError::Conflict(m) => err(409, m),
            EdgeError::Internal(e) => {
                tracing::error!(error = %e, "edge control error");
                err(500, "internal error")
            }
        }
    }
}

type ApiResult<T = Json<Value>> = Result<T, ApiErr>;

/// With dashboard auth off, `/api` is open to the network. Everything that
/// could get someone a certificate enrolled devices trust, or change what
/// they intercept, is refused then.
fn require_auth_enabled(state: &SharedState) -> Result<(), ApiErr> {
    if state.store.auth_config().is_some_and(|a| a.is_enabled) {
        return Ok(());
    }
    Err(err(
        403,
        "edge management requires dashboard authentication to be enabled",
    ))
}

async fn get_config(State(s): State<SharedState>) -> ApiResult<Json<EdgeSettings>> {
    Ok(Json(s.edge.settings().await?))
}

async fn put_config(
    State(s): State<SharedState>,
    body: axum::body::Bytes,
) -> ApiResult<Json<EdgeSettings>> {
    require_auth_enabled(&s)?;
    let settings = EdgeSettings::parse_strict(parse(&body)?).map_err(|e| err(400, e))?;
    s.edge.set_settings(&settings).await?;
    Ok(Json(settings))
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiErr> {
    serde_json::from_slice(body).map_err(|e| err(400, format!("Invalid request payload: {e}")))
}

async fn get_ca(State(s): State<SharedState>) -> ApiResult {
    let pem = s.edge.ca_pem().await?;
    let fp = pem.as_deref().and_then(ogr_edge_control::ca::fingerprint);
    Ok(Json(
        json!({ "exists": pem.is_some(), "cert_pem": pem, "fingerprint": fp }),
    ))
}

#[derive(Deserialize, Default)]
struct GenerateCa {
    #[serde(default)]
    rotate: bool,
    /// Both set: import this CA instead of generating one.
    #[serde(default)]
    cert_pem: Option<String>,
    #[serde(default)]
    private_key_pem: Option<String>,
}

async fn generate_ca(State(s): State<SharedState>, body: axum::body::Bytes) -> ApiResult<Response> {
    require_auth_enabled(&s)?;
    let req: GenerateCa = if body.is_empty() {
        GenerateCa::default()
    } else {
        parse(&body)?
    };
    let ca = match (&req.cert_pem, &req.private_key_pem) {
        (None, None) => s.edge.generate_ca(req.rotate).await?,
        (Some(c), Some(k)) => s.edge.import_ca(c, k, req.rotate).await?,
        _ => return Err(err(400, "cert_pem and private_key_pem go together")),
    };
    Ok((StatusCode::CREATED, Json(ca)).into_response())
}

async fn ca_certificate(State(s): State<SharedState>) -> ApiResult<Response> {
    let pem = s
        .edge
        .ca_pem()
        .await?
        .ok_or_else(|| err(404, "no CA has been generated"))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-pem-file"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"ogr-edge-ca.crt\"",
            ),
        ],
        pem,
    )
        .into_response())
}

#[derive(Deserialize)]
struct CreateToken {
    name: String,
    #[serde(default)]
    virtual_key: Option<String>,
    #[serde(default = "one")]
    max_uses: i64,
    #[serde(default = "one_day")]
    expires_in_seconds: i64,
}

fn one() -> i64 {
    1
}
fn one_day() -> i64 {
    86_400
}

async fn create_token(
    State(s): State<SharedState>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    require_auth_enabled(&s)?;
    let r: CreateToken = parse(&body)?;
    let ttl = chrono::Duration::try_seconds(r.expires_in_seconds)
        .ok_or_else(|| err(400, "invalid expires_in_seconds"))?;
    let (rec, token) = s
        .edge
        .create_token(&r.name, r.virtual_key.as_deref(), r.max_uses, ttl)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "enrollment_token": rec, "token": token })),
    )
        .into_response())
}

async fn list_tokens(State(s): State<SharedState>) -> ApiResult {
    Ok(Json(json!({ "enrollment_tokens": s.edge.tokens().await? })))
}

async fn delete_token(State(s): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    require_auth_enabled(&s)?;
    s.edge.delete_token(&id).await?;
    Ok(Json(json!({ "message": "Enrollment token deleted" })))
}

async fn list_devices(State(s): State<SharedState>) -> ApiResult {
    let mut details = s.edge.device_details().await?;
    let org = s.store.load_org().await?;
    let mut out = Vec::new();
    for d in s.edge.devices().await? {
        let detail = details.remove(&d.id).unwrap_or_default();
        // The user who signed it in; else the key it was enrolled with.
        let owner = d
            .user_id
            .as_deref()
            .and_then(|u| org.user(u))
            .map(|u| u.email.clone())
            .or_else(|| {
                d.virtual_key
                    .as_deref()
                    .and_then(|k| s.governance.find_virtual_key(k))
                    .map(|k| k.name)
            });
        let mut v = json!(d);
        v["owner"] = json!(owner);
        if let (Some(v), Value::Object(detail)) = (v.as_object_mut(), json!(detail)) {
            v.extend(detail);
        }
        out.push(v);
    }
    Ok(Json(json!({ "devices": out })))
}

async fn delete_device(State(s): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    require_auth_enabled(&s)?;
    s.edge.delete_device(&id).await?;
    Ok(Json(json!({ "message": "Device revoked" })))
}

async fn list_apps(State(s): State<SharedState>) -> ApiResult {
    Ok(Json(json!({ "apps": s.edge.catalog(Kind::App).await? })))
}

async fn list_mcp(State(s): State<SharedState>) -> ApiResult {
    Ok(Json(
        json!({ "mcp_servers": s.edge.catalog(Kind::Mcp).await? }),
    ))
}

#[derive(Deserialize)]
struct Decide {
    kind: Kind,
    keys: Vec<String>,
    status: Approval,
    #[serde(default)]
    note: Option<String>,
}

async fn decide(State(s): State<SharedState>, body: axum::body::Bytes) -> ApiResult {
    require_auth_enabled(&s)?;
    let d: Decide = parse(&body)?;
    s.edge
        .decide(d.kind, &d.keys, d.status, d.note.as_deref())
        .await?;
    Ok(Json(json!({ "message": "Approval updated" })))
}

// ------------------------------------------------------ browser sign-in

/// Where the browser sign-in returns to: Edge listening on this computer.
#[derive(Deserialize)]
struct SignIn {
    port: u16,
    state: String,
}

impl SignIn {
    fn valid(&self) -> bool {
        self.port >= 1024
            && (16..=128).contains(&self.state.len())
            && self
                .state
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    fn back(&self, pairs: &[(&str, &str)]) -> Response {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
        q.append_pair("state", &self.state);
        Redirect::to(&format!(
            "http://127.0.0.1:{}/callback?{}",
            self.port,
            q.finish()
        ))
        .into_response()
    }

    fn complete_path(&self) -> String {
        format!(
            "/api/edge/signin/complete?port={}&state={}",
            self.port, self.state
        )
    }
}

fn page(status: StatusCode, message: &str) -> Response {
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>OpenGuardrails Edge</title>\
         <body style=\"font:15px system-ui;margin:60px auto;max-width:520px\">\
         <h2>OpenGuardrails Edge</h2><p>{message}</p></body>"
    );
    (status, Html(html)).into_response()
}

/// The tray's Sign in opens this in the default browser. With single
/// sign-on set up, the user signs in there, and Edge receives a one-use
/// enrollment token for their device on its loopback address.
async fn signin(
    State(s): State<SharedState>,
    h: HeaderMap,
    Query(q): Query<SignIn>,
) -> Result<Response, ApiErr> {
    if !q.valid() {
        return Ok(page(
            StatusCode::BAD_REQUEST,
            "This sign-in link is not valid. Start again from Edge.",
        ));
    }
    if signed_in_user(&s, &h).await?.is_some() {
        return Ok(Redirect::to(&q.complete_path()).into_response());
    }
    if !s.store.identity_config().await?.enabled {
        return Ok(q.back(&[(
            "error",
            "User provisioning not set up - contact your OpenGuardrails admin",
        )]));
    }
    let mut login = url::form_urlencoded::Serializer::new(String::from("/api/session/oidc/login?"));
    login.append_pair("redirect", &q.complete_path());
    Ok(Redirect::to(&login.finish()).into_response())
}

async fn signed_in_user(s: &SharedState, h: &HeaderMap) -> Result<Option<String>, ApiErr> {
    let Some(token) = super::session::session_token(h) else {
        return Ok(None);
    };
    Ok(s.store.session_user(&token).await?.flatten())
}

async fn signin_complete(
    State(s): State<SharedState>,
    h: HeaderMap,
    Query(q): Query<SignIn>,
) -> Result<Response, ApiErr> {
    if !q.valid() {
        return Ok(page(
            StatusCode::BAD_REQUEST,
            "This sign-in link is not valid. Start again from Edge.",
        ));
    }
    let Some(uid) = signed_in_user(&s, &h).await? else {
        return Ok(q.back(&[(
            "error",
            "Sign in with your organization account, then try again.",
        )]));
    };
    let org = s.store.load_org().await?;
    let Some(user) = org.user(&uid).filter(|u| u.active) else {
        return Ok(q.back(&[("error", "This account is not active.")]));
    };
    let gov = s.store.load_governance().await?;
    let keys = keys_of(&gov, user);
    let Some(key) = keys.first() else {
        return Ok(q.back(&[(
            "error",
            "No virtual key is assigned to you - contact your OpenGuardrails admin",
        )]));
    };
    let token = s
        .edge
        .create_signin_token(&uid, &format!("Sign-in: {}", user.email), &key.value)
        .await?;
    tracing::info!(user = %uid, "edge browser sign-in");
    Ok(q.back(&[("token", &token), ("user", &user.email)]))
}

// ------------------------------------------------------------- device API

fn device_token(h: &HeaderMap) -> Result<&str, ApiErr> {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| t.starts_with(ogr_edge_control::DEVICE_PREFIX))
        .ok_or_else(|| err(401, "device token required"))
}

async fn enroll(State(s): State<SharedState>, body: axum::body::Bytes) -> ApiResult<Response> {
    let r: EnrollRequest = parse(&body)?;
    Ok((StatusCode::CREATED, Json(s.edge.enroll(&r).await?)).into_response())
}

async fn agent_config(State(s): State<SharedState>, h: HeaderMap) -> ApiResult<Response> {
    let mut c = s.edge.agent_config(device_token(&h)?).await?;
    c.responses = response_check(&s);
    Ok(Json(c).into_response())
}

/// What the device does with answers chat apps get from their vendors.
fn response_check(s: &SharedState) -> ogr_edge_proto::ResponseCheck {
    use ogr_edge_proto::ResponseCheck;
    match s.guardrails.engine().llm_output_rules() {
        (_, true) => ResponseCheck::Hold,
        (true, false) => ResponseCheck::Monitor,
        _ => ResponseCheck::Off,
    }
}

async fn inventory(
    State(s): State<SharedState>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult {
    let token = device_token(&h)?;
    let inv: Inventory = parse(&body)?;
    s.edge.report_inventory(token, &inv).await?;
    Ok(Json(json!({ "message": "ok" })))
}

/// What the device's tray shows: the budget of its key and where the spend
/// went in the current budget window (or the last 30 days without one).
/// The active keys a user may sign Edge in with, as Bifrost Edge resolves
/// them: the user's own, then their teams', then their business units',
/// each group oldest first.
fn keys_of<'a>(
    gov: &'a ogr_framework::configstore::GovernanceData,
    user: &ogr_framework::configstore::org::User,
) -> Vec<&'a ogr_framework::configstore::VirtualKey> {
    let now = chrono::Utc::now();
    let usable: Vec<_> = gov
        .virtual_keys
        .iter()
        .filter(|k| k.is_active && !k.is_expired(now))
        .collect();
    let teams: Vec<&str> = user.team_ids().collect();
    let units: Vec<&str> = user.business_unit_ids().collect();
    let owned = |k: &&ogr_framework::configstore::VirtualKey| -> Option<u8> {
        if k.user_id.as_deref() == Some(user.id.as_str()) {
            Some(0)
        } else if k.team_id.as_deref().is_some_and(|t| teams.contains(&t)) {
            Some(1)
        } else if k
            .business_unit_id
            .as_deref()
            .is_some_and(|b| units.contains(&b))
        {
            Some(2)
        } else {
            None
        }
    };
    let mut keys: Vec<_> = usable
        .into_iter()
        .filter_map(|k| owned(&k).map(|o| (o, k)))
        .collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.created_at.cmp(&b.1.created_at)));
    keys.into_iter().map(|(_, k)| k).collect()
}

/// The keys of the user who signed `device` in (see `keys_of`).
async fn user_keys(
    s: &SharedState,
    device: &str,
) -> Result<Vec<ogr_framework::configstore::VirtualKey>, ApiErr> {
    let Some(uid) = s.edge.device_user(device).await? else {
        return Ok(Vec::new());
    };
    let org = s.store.load_org().await?;
    let Some(user) = org.user(&uid).filter(|u| u.active) else {
        return Ok(Vec::new());
    };
    let gov = s.store.load_governance().await?;
    Ok(keys_of(&gov, user).into_iter().cloned().collect())
}

#[derive(Deserialize)]
struct SelectKey {
    id: String,
}

/// A signed-in user picks which of their keys this device uses.
async fn select_key(
    State(s): State<SharedState>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let (device, _) = s.edge.authenticate(device_token(&h)?).await?;
    let r: SelectKey = parse(&body)?;
    let keys = user_keys(&s, &device).await?;
    let Some(key) = keys.iter().find(|k| k.id == r.id) else {
        return Err(err(404, "no such key of yours"));
    };
    s.edge.set_device_key(&device, &key.value).await?;
    tracing::info!(device = %device, key = %key.id, "edge device key selected");
    Ok(Json(json!({"ok": true, "account": key.name})).into_response())
}

async fn usage(State(s): State<SharedState>, h: HeaderMap) -> ApiResult<Response> {
    let (device, vk) = s.edge.authenticate(device_token(&h)?).await?;
    // The keys the user may switch between, each with its budget.
    let keys: Vec<Value> = user_keys(&s, &device)
        .await?
        .iter()
        .map(|k| {
            json!({
                "id": k.id,
                "name": k.name,
                "current": vk.as_deref() == Some(k.value.as_str()),
                "budget": s.governance.key_budget(&k.id).map(|(used, limit, _, _)| json!({"used": used, "limit": limit})),
            })
        })
        .collect();
    let Some(vk) = vk.as_deref().and_then(|k| s.governance.find_virtual_key(k)) else {
        return Ok(
            Json(json!({"budget": null, "top_models": [], "top_apps": [], "keys": keys}))
                .into_response(),
        );
    };
    let budget = s.governance.key_budget(&vk.id);
    let since = budget
        .and_then(|b| b.2)
        .unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(30));
    let mut top_models = Vec::new();
    let mut top_apps = Vec::new();
    if let Some(store) = s.observability.get().and_then(|o| o.store.clone()) {
        let f = ogr_framework::logstore::SearchFilters {
            virtual_key_ids: vec![vk.id.clone()],
            start_time: Some(since),
            ..Default::default()
        };
        let top = |v: Value, name: &dyn Fn(&Value) -> String| {
            let mut rows: Vec<Value> = v["rankings"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|r| json!({"name": name(r), "cost": r["total_cost"], "requests": r["total_requests"]}))
                .collect();
            rows.sort_by(|a, b| {
                let c = |v: &Value| v["cost"].as_f64().unwrap_or(0.0);
                c(b).total_cmp(&c(a))
                    .then(b["requests"].as_i64().cmp(&a["requests"].as_i64()))
            });
            rows.truncate(3);
            rows
        };
        if let Ok(v) = store.model_rankings(&f, None).await {
            top_models = top(v, &|r| {
                let (p, m) = (
                    r["provider"].as_str().unwrap_or(""),
                    r["model"].as_str().unwrap_or(""),
                );
                if p.is_empty() {
                    m.to_string()
                } else {
                    format!("{p}/{m}")
                }
            });
        }
        if let Ok(Some(v)) = store.dimension_rankings(&f, "app", None).await {
            top_apps = top(v, &|r| r["id"].as_str().unwrap_or("").to_string());
        }
    }
    Ok(Json(json!({
        "account": vk.name,
        "budget": budget.map(|(used, limit, _, resets)| json!({
            "used": used, "limit": limit, "resets_at": resets,
        })),
        "top_models": top_models,
        "top_apps": top_apps,
        "keys": keys,
    }))
    .into_response())
}

/// Guardrails on a prompt typed into a chat app (ChatGPT, Claude, Antigravity)
/// whose requests go to the vendor rather than through a gateway route, or
/// on the vendor's answer (`output`).
async fn prompt_inspect(
    State(s): State<SharedState>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let (_device, vk) = s.edge.authenticate(device_token(&h)?).await?;
    let p: ogr_edge_proto::PromptInspect = parse(&body)?;
    let mut req = AgentEvalRequest {
        surface: "edge".into(),
        phase: if p.output {
            AgentPhase::Output
        } else {
            AgentPhase::Input
        },
        content: Some(p.content.clone()),
        agent: Some(p.app.clone()),
        // The app waits on the answer; there is nobody to ask.
        virtual_key: vk,
        ..Default::default()
    };
    super::guardrails::with_key_owner(&s, &mut req);
    let (resp, _) = evaluate_agent(s.guardrails.engine(), req).await;
    let verdict = match resp.decision {
        ogr_guardrails_gateway::Decision::Allow => ogr_edge_proto::PromptVerdict {
            allow: true,
            ..Default::default()
        },
        ogr_guardrails_gateway::Decision::Redact => ogr_edge_proto::PromptVerdict {
            allow: true,
            reason: resp.reason.clone().unwrap_or_default(),
            replace: resp.updated_content.clone(),
        },
        _ => ogr_edge_proto::PromptVerdict {
            allow: false,
            reason: resp.reason.clone().unwrap_or_default(),
            replace: None,
        },
    };
    Ok(Json(verdict).into_response())
}

/// The models the device's key may use, for the pickers of the apps Edge
/// captures. Without a key, every model the gateway serves.
async fn allowed_models(State(s): State<SharedState>, h: HeaderMap) -> ApiResult<Response> {
    let (_, vk) = s.edge.authenticate(device_token(&h)?).await?;
    let vk = vk.as_deref().and_then(|k| s.governance.find_virtual_key(k));
    let ctx = super::inference::context(
        ogr_schemas::RequestType::ListModels,
        &HeaderMap::new(),
        None,
    );
    let list = s.engine.list_models(&ctx, None).await;
    let models = list
        .data
        .into_iter()
        .filter_map(|m| {
            let (provider, name) = m.id.split_once('/')?;
            // A key's `*` means any model; it names none.
            if name == "*" {
                return None;
            }
            if let Some(vk) = &vk
                && !s.governance.vk_allows(vk, provider, name)
            {
                return None;
            }
            Some(ogr_edge_proto::AllowedModel {
                provider: provider.to_string(),
                display_name: m
                    .extra
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(String::from),
                created: m.created,
                id: m.id,
            })
        })
        .collect();
    Ok(Json(ogr_edge_proto::AllowedModels { models }).into_response())
}

/// Guardrails on one side of a device's MCP tool call, and its log row.
async fn mcp_inspect(
    State(s): State<SharedState>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let (device, vk) = s.edge.authenticate(device_token(&h)?).await?;
    let m: McpInspect = parse(&body)?;
    let vk_row = vk.as_deref().and_then(|k| s.governance.find_virtual_key(k));
    let mut req = AgentEvalRequest {
        surface: "edge".into(),
        phase: if m.result.is_some() {
            AgentPhase::McpToolResult
        } else {
            AgentPhase::McpToolCall
        },
        mcp_server: Some(m.server.clone()),
        tool_name: Some(m.tool.clone()),
        tool_input: Some(m.arguments.clone()),
        tool_response: m.result.clone(),
        session: Some(m.call_id.clone()),
        agent: Some(m.app.clone()),
        virtual_key: vk,
        ..Default::default()
    };
    super::guardrails::with_key_owner(&s, &mut req);
    let (resp, _) = evaluate_agent(s.guardrails.engine(), req).await;
    let allow = matches!(
        resp.decision,
        ogr_guardrails_gateway::Decision::Allow | ogr_guardrails_gateway::Decision::Redact
    );
    let verdict = McpVerdict {
        allow,
        reason: resp.reason.clone().unwrap_or_default(),
        replace: if m.result.is_some() {
            resp.updated_output.clone()
        } else {
            resp.updated_input.clone()
        },
    };
    // One row per call: when it is refused, or once it has answered.
    if (!allow || m.result.is_some())
        && let Some(obs) = s.observability.get().filter(|o| o.config.enable_logging)
        && let Some(store) = &obs.store
    {
        let content = !obs.config.disable_content_logging;
        let failed = !allow || m.result.as_ref().is_some_and(|r| r["isError"] == true);
        let now = chrono::Utc::now();
        let row = ogr_framework::logstore::McpToolLog {
            id: uuid::Uuid::new_v4().to_string(),
            request_id: m.call_id.clone(),
            timestamp: now - chrono::Duration::milliseconds(m.latency_ms.min(86_400_000) as i64),
            created_at: now,
            tool_name: m.tool.clone(),
            server_label: m.server.clone(),
            virtual_key_id: vk_row.as_ref().map(|v| v.id.clone()),
            virtual_key_name: vk_row.as_ref().map(|v| v.name.clone()),
            app: Some(m.app.clone()),
            // The device sends the arguments it forwarded, after redaction.
            // Refused ones are not kept: they may be what was refused.
            arguments: (content && allow).then(|| m.arguments.clone()),
            result: content
                .then(|| verdict.replace.clone().or_else(|| m.result.clone()))
                .flatten()
                .filter(|_| allow),
            error_details: (!allow).then(|| json!({"error": {"message": verdict.reason}})),
            latency: Some(m.latency_ms as f64),
            status: if failed { "error" } else { "success" }.into(),
            metadata: Some(json!({
                "source": "endpoint", "device_id": device, "app_key": m.app,
                "decision": resp.decision.as_str(), "server_key": m.server_key,
            })),
            ..Default::default()
        };
        if let Err(e) = store.insert_mcp_log(&row).await {
            tracing::warn!(error = %e, "cannot log an edge MCP call");
        }
    }
    Ok(Json(verdict).into_response())
}

async fn sign(
    State(s): State<SharedState>,
    h: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let token = device_token(&h)?;
    let r: SignRequest = parse(&body)?;
    Ok(Json(s.edge.sign(token, &r).await?).into_response())
}

#[cfg(test)]
#[path = "edge_tests.rs"]
mod tests;
