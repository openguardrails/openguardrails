//! Node-local sandbox sessions. Only operators select host runtimes and credentials.
//! A guest cannot enroll itself, assert identity or weaken Permissions.
use super::config::{ApiErr, ApiResult, err};
use super::identity::{Caller, Who};
use crate::state::SharedState;
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, post, put},
};
use ogr_guardrails_gateway::{
    Decision,
    agent::{AgentEvalRequest, AgentPhase, evaluate_agent},
};
use ogr_sandbox::{ALPINE, Backend, Kubernetes, Session};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/sandboxes", get(list).post(create))
        .route("/api/sandboxes/settings", put(settings))
        .route(
            "/api/sandboxes/templates/{name}",
            put(template).delete(delete_template),
        )
        .route("/api/sandboxes/runtimes/{kind}/check", get(check))
        .route("/api/sandboxes/instances/{id}", delete(remove))
        .route("/api/sandboxes/instances/{id}/exec", post(exec))
}

#[derive(Default)]
pub struct Manager {
    // Serialize reservations and metadata commits, never runtime work or user approvals.
    write: Mutex<()>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    max_instances: usize,
    lifetime_minutes: u32,
    idle_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_instances: 4,
            lifetime_minutes: 60,
            idle_minutes: 0,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Template {
    name: String,
    image: String,
    cpus: u16,
    memory_mib: u32,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Starting,
    Ready,
    Busy,
    Deleting,
    Failed,
    CleanupFailed,
}

#[derive(Clone, Serialize, Deserialize)]
struct Instance {
    id: String,
    owner: String,
    runtime: String,
    template: Template,
    created: i64,
    expires: i64,
    last_activity: i64,
    status: Status,
    uid: String,
}

impl Instance {
    fn session(&self) -> Result<Session, ApiErr> {
        let t = &self.template;
        Session::new(
            Uuid::parse_str(&self.id).map_err(|_| err(500, "Invalid sandbox ID"))?,
            backend(&self.runtime)?,
            t.image.clone(),
            t.cpus,
            t.memory_mib,
            (self.expires - self.created) as u32,
        )
        .map_err(|e| err(400, e.to_string()))
    }
    fn expired(&self, now: i64, idle: u32) -> bool {
        now >= self.expires || (idle > 0 && now - self.last_activity >= i64::from(idle) * 60)
    }
}

#[derive(Serialize, Deserialize)]
struct Registry {
    settings: Settings,
    templates: Vec<Template>,
    instances: Vec<Instance>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            instances: vec![],
            templates: vec![Template {
                name: "alpine".into(),
                image: ALPINE.into(),
                cpus: 1,
                memory_mib: 512,
            }],
        }
    }
}

const KEY: &str = "ogr_sandbox_registry_v1";
async fn load(s: &SharedState) -> Result<Registry, ApiErr> {
    s.store
        .kv_get(KEY)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map(|v| v.unwrap_or_default())
        .map_err(|_| err(500, "Invalid sandbox registry"))
}

async fn change<T>(
    s: &SharedState,
    f: impl FnOnce(&mut Registry) -> Result<T, ApiErr>,
) -> Result<T, ApiErr> {
    let _guard = s.sandboxes.write.lock().await;
    let mut registry = load(s).await?;
    let out = f(&mut registry)?;
    s.store.kv_set(KEY, &json!(registry)).await?;
    Ok(out)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn owner(c: &Caller) -> Result<String, ApiErr> {
    if c.actor.is_some() || c.who == Who::Open {
        return Err(err(403, "Sign in to manage sandboxes"));
    }
    Ok(c.actor_id())
}

fn enabled(kind: &str) -> bool {
    std::env::var("OGR_SANDBOX_RUNTIMES")
        .unwrap_or_default()
        .split(',')
        .any(|s| s.trim() == kind)
}

fn backend(kind: &str) -> Result<Backend, ApiErr> {
    if !enabled(kind) {
        return Err(err(409, "Sandbox runtime is disabled on this gateway"));
    }
    match kind {
        "local" => Ok(Backend::Local),
        "kata" => Ok(Backend::Kata(Kubernetes {
            context: std::env::var("OGR_SANDBOX_KUBE_CONTEXT").unwrap_or_default(),
            namespace: std::env::var("OGR_SANDBOX_NAMESPACE").unwrap_or_default(),
            runtime_class: std::env::var("OGR_SANDBOX_RUNTIME_CLASS")
                .unwrap_or_else(|_| "kata".into()),
        })),
        _ => Err(err(400, "Unknown runtime")),
    }
}

fn enterprise(s: &SharedState) -> bool {
    super::session::deployment_mode(s) == Some("enterprise")
}
fn available(s: &SharedState, kind: &str) -> bool {
    (kind == "local" || (kind == "kata" && enterprise(s))) && enabled(kind)
}

async fn list(State(s): State<SharedState>, c: Caller) -> ApiResult {
    let signed_in = owner(&c).ok();
    // Open dashboards show setup guidance without exposing private image names.
    let mut r = if signed_in.is_some() {
        load(&s).await?
    } else {
        Registry::default()
    };
    r.instances.retain(|i| {
        signed_in.as_ref() == Some(&i.owner) || (c.who == Who::LocalAdmin && c.actor.is_none())
    });
    let mut runtimes = vec!["local"];
    if enterprise(&s) {
        runtimes.push("kata")
    }
    let runtimes: Vec<_> = runtimes
        .into_iter()
        .map(|kind| json!({"kind":kind,"enabled":available(&s,kind)}))
        .collect();
    Ok(Json(
        json!({"authenticated":signed_in.is_some(),"owner":signed_in,
        "instances":r.instances,"templates":r.templates,"settings":r.settings,"runtimes":runtimes,
        "network":"offline","host_mounts":false,"auto_allow":false}),
    ))
}

async fn check(State(s): State<SharedState>, c: Caller, Path(kind): Path<String>) -> ApiResult {
    owner(&c)?;
    if !available(&s, &kind) {
        return Err(err(409, "Runtime unavailable"));
    }
    Session::probe(&backend(&kind)?).await.map_err(|e| {
        tracing::warn!(%e,"sandbox runtime check failed");
        err(503, "Runtime preflight failed")
    })?;
    Ok(Json(json!({"kind":kind,"ok":true})))
}

async fn settings(State(s): State<SharedState>, c: Caller, Json(v): Json<Settings>) -> ApiResult {
    owner(&c)?;
    if !(1..=64).contains(&v.max_instances)
        || !(1..=1440).contains(&v.lifetime_minutes)
        || v.idle_minutes > v.lifetime_minutes
    {
        return Err(err(400, "Invalid instance limit, lifetime or idle timeout"));
    }
    change(&s, |r| {
        r.settings = v;
        Ok(Json(json!(r.settings)))
    })
    .await
}

fn check_image(t: &Template) -> Result<(), ApiErr> {
    if t.image != ALPINE
        && !std::env::var("OGR_SANDBOX_IMAGES")
            .unwrap_or_default()
            .split(',')
            .any(|img| img.trim() == t.image)
    {
        return Err(err(400, "Image must be permitted by OGR_SANDBOX_IMAGES"));
    }
    Ok(())
}

async fn template(
    State(s): State<SharedState>,
    c: Caller,
    Path(name): Path<String>,
    Json(t): Json<Template>,
) -> ApiResult {
    owner(&c)?;
    if name != t.name
        || name.is_empty()
        || name.len() > 48
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || !(1..=8).contains(&t.cpus)
        || !(128..=8192).contains(&t.memory_mib)
    {
        return Err(err(400, "Invalid template name or resource limits"));
    }
    check_image(&t)?;
    Session::new(
        Uuid::nil(),
        Backend::Local,
        t.image.clone(),
        t.cpus,
        t.memory_mib,
        60,
    )
    .map_err(|e| err(400, e.to_string()))?;
    change(&s, |r| {
        r.templates.retain(|old| old.name != name);
        if r.templates.len() >= 100 {
            return Err(err(409, "Template limit reached"));
        }
        r.templates.push(t.clone());
        Ok(Json(json!(t)))
    })
    .await
}

async fn delete_template(
    State(s): State<SharedState>,
    c: Caller,
    Path(name): Path<String>,
) -> ApiResult {
    owner(&c)?;
    change(&s, |r| {
        let index = r
            .templates
            .iter()
            .position(|t| t.name == name)
            .ok_or_else(|| err(404, "Unknown template"))?;
        if r.templates.len() == 1 {
            return Err(err(409, "Keep at least one template"));
        }
        r.templates.remove(index);
        Ok(Json(json!({"deleted":name})))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    runtime: String,
    template: String,
}

async fn create(State(s): State<SharedState>, c: Caller, Json(v): Json<Create>) -> ApiResult {
    let owner = owner(&c)?;
    if !available(&s, &v.runtime) {
        return Err(err(409, "Runtime unavailable"));
    }
    let instance = change(&s, |r| {
        if r.instances.len() >= r.settings.max_instances {
            return Err(err(409, "Instance limit reached"));
        }
        let t = r
            .templates
            .iter()
            .find(|t| t.name == v.template)
            .ok_or_else(|| err(404, "Unknown template"))?;
        check_image(t)?;
        let created = now();
        let i = Instance {
            id: Uuid::new_v4().to_string(),
            owner,
            runtime: v.runtime,
            template: t.clone(),
            status: Status::Starting,
            uid: String::new(),
            created,
            expires: created + i64::from(r.settings.lifetime_minutes) * 60,
            last_activity: created,
        };
        i.session()?;
        r.instances.push(i.clone());
        Ok(i)
    })
    .await?;
    let response = Json(json!(instance));
    tokio::spawn(async move {
        let run = async {
            let session = instance.session()?;
            let created = session.create().await;
            let (status, uid) = match created {
                Ok(uid) => (Status::Ready, uid),
                Err(error) => {
                    tracing::warn!(%error,id=%instance.id,"sandbox creation failed");
                    let status = if session.delete().await.is_ok() {
                        Status::Failed
                    } else {
                        Status::CleanupFailed
                    };
                    (status, String::new())
                }
            };
            change(&s, |r| {
                if let Some(i) = r.instances.iter_mut().find(|i| i.id == instance.id) {
                    i.status = status;
                    i.uid = uid;
                    i.last_activity = now();
                }
                Ok(())
            })
            .await
        };
        if let Err(e) = run.await {
            tracing::error!(?e, "sandbox startup failed")
        }
    });
    Ok(response)
}

fn find<'a>(
    r: &'a mut Registry,
    id: &str,
    c: &Caller,
    admin: bool,
) -> Result<&'a mut Instance, ApiErr> {
    let who = owner(c)?;
    r.instances
        .iter_mut()
        .find(|i| i.id == id && (i.owner == who || admin && c.who == Who::LocalAdmin))
        .ok_or_else(|| err(404, "Sandbox not found"))
}

async fn cleanup(s: &SharedState, instance: Instance) -> Result<(), ApiErr> {
    let removed = instance.status == Status::Failed
        || match instance.session() {
            Ok(session) => session.delete().await.is_ok(),
            Err(_) => false,
        };
    change(s, |r| {
        if removed {
            r.instances.retain(|i| i.id != instance.id)
        } else if let Some(i) = r.instances.iter_mut().find(|i| i.id == instance.id) {
            i.status = Status::CleanupFailed;
            i.last_activity = now();
        }
        Ok(())
    })
    .await?;
    if !removed {
        return Err(err(503, "Could not confirm sandbox removal"));
    }
    Ok(())
}

async fn remove(State(s): State<SharedState>, c: Caller, Path(id): Path<String>) -> ApiResult {
    let instance = change(&s, |r| {
        let i = find(r, &id, &c, true)?;
        if matches!(i.status, Status::Busy | Status::Starting | Status::Deleting) {
            return Err(err(409, "Instance is busy"));
        }
        let old = i.clone();
        i.status = Status::Deleting;
        Ok(old)
    })
    .await?;
    tokio::spawn(async move { cleanup(&s, instance).await })
        .await
        .map_err(|_| err(500, "Cleanup interrupted"))??;
    Ok(Json(json!({"deleted":id})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    command: String,
}

async fn execute(s: &SharedState, i: &Instance, command: String) -> ApiResult {
    let request = AgentEvalRequest {
        surface: "sandbox".into(),
        tool_name: Some("Bash".into()),
        tool_input: Some(json!({"command":command})),
        user: Some(i.owner.clone()),
        session: Some(i.id.clone()),
        cwd: Some("/tmp".into()),
        ..Default::default()
    };
    let (verdict, _) = evaluate_agent(s.guardrails.engine(), request.clone()).await;
    if verdict.decision != Decision::Allow {
        return Err(err(403, "Command withheld by Permissions or Guardrails"));
    }
    let remaining = i.expires - now();
    if remaining <= 0 {
        return Err(err(409, "Sandbox expired"));
    }
    let result = tokio::time::timeout(
        Duration::from_secs(remaining as u64),
        i.session()?.execute(&i.uid, command, 60),
    )
    .await
    .map_err(|_| err(408, "Sandbox expired"))?
    .map_err(|e| {
        tracing::warn!(%e,id=%i.id,"sandbox command failed");
        err(502, "Sandbox execution failed")
    })?;
    let (review, _) = evaluate_agent(
        s.guardrails.engine(),
        AgentEvalRequest {
            phase: AgentPhase::ToolResult,
            tool_response: Some(result.clone()),
            ..request
        },
    )
    .await;
    match review.decision {
        Decision::Allow => Ok(Json(result)),
        Decision::Redact => review
            .updated_output
            .map(Json)
            .ok_or_else(|| err(403, "Result withheld by Guardrails")),
        _ => Err(err(403, "Result withheld by Guardrails")),
    }
}

async fn exec(
    State(s): State<SharedState>,
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Command>,
) -> ApiResult {
    if v.command.trim().is_empty() || v.command.len() > 16384 || v.command.contains('\0') {
        return Err(err(400, "Invalid command"));
    }
    let instance = change(&s, |r| {
        let idle = r.settings.idle_minutes;
        let i = find(r, &id, &c, false)?;
        if !available(&s, &i.runtime) || i.status != Status::Ready || i.expired(now(), idle) {
            return Err(err(409, "Sandbox is not ready"));
        }
        check_image(&i.template)?;
        i.status = Status::Busy;
        Ok(i.clone())
    })
    .await?;
    // The instance must leave Busy even if the HTTP client disconnects.
    tokio::spawn(async move {
        let result = execute(&s, &instance, v.command).await;
        let terminate = matches!(&result,Err(e) if e.0.is_server_error() || e.0.as_u16()==408);
        change(&s, |r| {
            if let Some(i) = r.instances.iter_mut().find(|i| i.id == id) {
                i.status = if terminate {
                    Status::Deleting
                } else {
                    Status::Ready
                };
                i.last_activity = now();
            }
            Ok(())
        })
        .await?;
        if terminate {
            cleanup(&s, instance).await?
        }
        result
    })
    .await
    .map_err(|_| err(500, "Sandbox execution interrupted"))?
}

async fn reap(s: &SharedState, restart: bool) -> Result<(), ApiErr> {
    let victims = {
        let _guard = s.sandboxes.write.lock().await;
        let mut r = load(s).await?;
        let mut victims = Vec::new();
        let t = now();
        for i in &mut r.instances {
            let due = match i.status {
                Status::Starting | Status::Busy | Status::Deleting => restart,
                Status::CleanupFailed => restart || t - i.last_activity > 60,
                Status::Ready | Status::Failed => i.expired(t, r.settings.idle_minutes),
            };
            if due {
                victims.push(i.clone());
                i.status = Status::Deleting;
            }
        }
        if !victims.is_empty() {
            s.store.kv_set(KEY, &json!(r)).await?
        }
        victims
    };
    // Mark all reservations before accepting requests. A slow cluster must
    // not hold up gateway startup or expiry of other instances.
    for i in victims {
        let state = s.clone();
        tokio::spawn(async move {
            if let Err(e) = cleanup(&state, i).await {
                tracing::warn!(?e, "sandbox cleanup will be retried")
            }
        });
    }
    Ok(())
}

pub async fn bootstrap(s: &SharedState) -> anyhow::Result<()> {
    let weak = std::sync::Arc::downgrade(s);
    reap(s, true)
        .await
        .map_err(|e| anyhow::anyhow!("sandbox startup recovery failed: {e:?}"))?;
    tokio::spawn(async move {
        while let Some(state) = weak.upgrade() {
            if let Err(e) = reap(&state, false).await {
                tracing::error!(?e, "sandbox reaper failed")
            }

            drop(state);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Instance {
        Instance {
            id: Uuid::new_v4().to_string(),
            owner: "me".into(),
            runtime: "local".into(),
            template: Registry::default().templates.remove(0),
            created: 10,
            expires: 1000,
            last_activity: 100,
            status: Status::Ready,
            uid: String::new(),
        }
    }

    #[test]
    fn only_owners_can_execute_and_local_admin_can_clean_up() {
        let mut registry = Registry::default();
        let vm = fixture();
        let id = vm.id.clone();
        registry.instances.push(vm);
        let caller = |who| Caller {
            who,
            ..Default::default()
        };
        let me = caller(Who::User("me".into()));
        let other = caller(Who::User("other".into()));
        let admin = caller(Who::LocalAdmin);
        let impersonating = Caller {
            actor: Some(Who::LocalAdmin),
            ..me.clone()
        };
        assert!(find(&mut registry, &id, &me, false).is_ok());
        assert!(find(&mut registry, &id, &admin, false).is_err());
        assert!(find(&mut registry, &id, &admin, true).is_ok());
        for c in [other, impersonating, Caller::default()] {
            assert!(find(&mut registry, &id, &c, true).is_err());
            assert!(find(&mut registry, &id, &c, false).is_err());
        }
    }

    #[tokio::test]
    async fn open_dashboard_cannot_provision_execute_or_mutate() {
        let (url, _) = crate::handlers::async_inference::tests::gateway().await;
        let client = reqwest::Client::new();
        let base = format!("{url}/api/sandboxes");
        let info: serde_json::Value = client
            .get(&base)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(info["authenticated"], false);
        for request in [
            client
                .post(&base)
                .json(&json!({"template":"alpine","runtime":"local"})),
            client
                .post(format!("{base}/instances/any/exec"))
                .json(&json!({"command":"id"})),
            client
                .put(format!("{base}/settings"))
                .json(&Settings::default()),
            client.delete(format!("{base}/instances/any")),
            client.get(format!("{base}/runtimes/local/check")),
        ] {
            assert_eq!(request.send().await.unwrap().status(), 403);
        }
    }

    #[test]
    fn idle_is_optional_but_expiry_is_absolute() {
        let i = fixture();
        assert!(!i.expired(999, 0));
        assert!(i.expired(1000, 0));
        assert!(!i.expired(159, 1));
        assert!(i.expired(160, 1));
        assert!(i.expired(1000, 100));
    }
}
