//! The models the gateway allows this device, for the model pickers of the
//! apps Edge captures (Bifrost's managed model lists): fetched with the
//! device's own credential, kept for ten minutes, refreshed in the background,
//! and served stale for up to an hour while the gateway cannot be reached.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::StatusCode;
use ogr_edge_proto::{AllowedModel, AllowedModels};
use serde_json::{Value, json};

/// A copy younger than this is used without asking again.
pub const FRESH: Duration = Duration::from_secs(10 * 60);
/// A copy older than this is not shown at all.
pub const STALE: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
pub struct Catalog {
    cell: RwLock<Option<(Instant, Arc<AllowedModels>)>>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Catalog {
    /// The list, if a copy is still usable.
    pub fn get(&self) -> Option<Arc<AllowedModels>> {
        self.usable(Instant::now())
    }

    fn usable(&self, now: Instant) -> Option<Arc<AllowedModels>> {
        let cell = self.cell.read().unwrap();
        let (at, list) = cell.as_ref()?;
        (now.duration_since(*at) < STALE).then(|| list.clone())
    }

    pub fn set(&self, list: AllowedModels) {
        *self.cell.write().unwrap() = Some((Instant::now(), Arc::new(list)));
    }

    /// Fetch now. One fetch at a time; a caller that waited for another
    /// one's fetch gets that result.
    pub async fn refresh(&self, control: &crate::control::Control) -> anyhow::Result<usize> {
        let started = Instant::now();
        let _one = self.refreshing.lock().await;
        if let Some((at, list)) = self.cell.read().unwrap().as_ref()
            && *at >= started
        {
            return Ok(list.models.len());
        }
        let list = control.allowed_models().await?;
        let n = list.models.len();
        self.set(list);
        crate::health::update(|h| {
            h.models = Some(n);
            h.models_at = Some(crate::health::now());
            h.models_error = None;
        });
        Ok(n)
    }
}

/// Answer for a `GET /v1/models` the gateway would serve, from the catalog.
pub enum Answer {
    Anthropic,
    Openai,
}

impl Answer {
    /// Which listing a gateway route prefix stands for.
    pub fn for_target(target: &str, path: &str) -> Option<Self> {
        if path.trim_end_matches('/') != "/v1/models" {
            return None;
        }
        match target {
            "/anthropic" => Some(Self::Anthropic),
            "/openai" => Some(Self::Openai),
            _ => None,
        }
    }

    /// The list in the vendor's shape, or a 503 in the vendor's error shape
    /// (the app then falls back to its own list).
    pub fn render(&self, list: Option<&AllowedModels>) -> (StatusCode, Bytes) {
        let Some(list) = list else {
            const MSG: &str = "the list of allowed models is not available yet";
            let body = match self {
                Self::Anthropic => json!({"type": "error",
                    "error": {"type": "overloaded_error", "message": MSG}}),
                Self::Openai => json!({"error": {"message": MSG,
                    "type": "server_error", "param": null, "code": "service_unavailable"}}),
            };
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Bytes::from(body.to_string()),
            );
        };
        let rows = list.models.iter();
        let body = match self {
            Self::Anthropic => {
                let data: Vec<Value> = rows.map(anthropic_row).collect();
                json!({
                    "first_id": data.first().map(|m| m["id"].clone()),
                    "last_id": data.last().map(|m| m["id"].clone()),
                    "has_more": false,
                    "data": data,
                })
            }
            Self::Openai => json!({
                "object": "list",
                "data": rows.map(|m| json!({
                    "id": m.id, "object": "model", "created": m.created, "owned_by": m.provider,
                })).collect::<Vec<_>>(),
            }),
        };
        (StatusCode::OK, Bytes::from(body.to_string()))
    }
}

/// Every row carries the provider-qualified gateway id, so the picker shows
/// whose model it is; the gateway routes on that id.
fn anthropic_row(m: &AllowedModel) -> Value {
    json!({
        "type": "model",
        "id": m.id,
        "display_name": m.display_name.clone().unwrap_or_else(|| m.id.clone()),
        "created_at": rfc3339(m.created),
    })
}

pub(crate) fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// The pickers Edge writes into apps' managed settings (Codex, Claude
/// Code), from the current list, or taken out where Edge does not manage
/// the app. Returns which apps are managed.
pub async fn write_pickers(engine: &crate::engine::Engine) -> (bool, bool) {
    let s = &engine.policy().config.settings;
    let on = (crate::codexcat::managing(s), crate::ccpicker::managing(s));
    let list = engine.models.get();
    let _ = tokio::task::spawn_blocking(move || {
        crate::codexcat::apply(list.as_deref(), on.0);
        crate::ccpicker::apply(list.as_deref(), on.1);
    })
    .await;
    on
}

/// Take out every picker Edge wrote (uninstall).
pub fn remove_pickers() {
    crate::codexcat::apply(None, false);
    crate::ccpicker::apply(None, false);
}

/// Keep the catalog current while the daemon runs.
pub async fn keep_fresh(engine: Arc<crate::engine::Engine>) {
    let mut failures = 0u32;
    loop {
        let wait = match engine.models.refresh(&engine.control).await {
            Ok(n) => {
                failures = 0;
                tracing::debug!(models = n, "model list refreshed");
                write_pickers(&engine).await;
                FRESH
            }
            Err(e) => {
                failures += 1;
                let msg = format!("{e:#}");
                tracing::warn!(error = %msg, "cannot fetch the model list");
                crate::health::update(|h| h.models_error = Some(msg));
                // 30 s, doubling, at most 2 min (Bifrost v1.0.1).
                Duration::from_secs((30u64 << (failures - 1).min(2)).min(120))
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> AllowedModels {
        AllowedModels {
            models: vec![
                AllowedModel {
                    id: "anthropic/claude-sonnet-4-5".into(),
                    provider: "anthropic".into(),
                    display_name: Some("Claude Sonnet 4.5".into()),
                    created: 1_700_000_000,
                },
                AllowedModel {
                    id: "openai/gpt-5".into(),
                    provider: "openai".into(),
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn served_fresh_then_stale_then_not_at_all() {
        let c = Catalog::default();
        assert!(c.get().is_none());
        c.set(list());
        let now = Instant::now();
        assert!(c.usable(now + FRESH + Duration::from_secs(1)).is_some());
        assert!(c.usable(now + STALE + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn listings_in_each_vendors_shape() {
        assert!(Answer::for_target("/anthropic", "/v1/messages").is_none());
        assert!(Answer::for_target("/genai", "/v1/models").is_none());
        let l = list();
        let (s, b) = Answer::for_target("/anthropic", "/v1/models")
            .unwrap()
            .render(Some(&l));
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["data"][0]["id"], "anthropic/claude-sonnet-4-5");
        assert_eq!(v["data"][0]["display_name"], "Claude Sonnet 4.5");
        assert_eq!(v["data"][0]["created_at"], "2023-11-14T22:13:20Z");
        assert_eq!(v["data"][1]["display_name"], "openai/gpt-5");
        assert_eq!(v["last_id"], "openai/gpt-5");
        assert_eq!(v["has_more"], false);
        let (_, b) = Answer::Openai.render(Some(&l));
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["object"], "list");
        assert_eq!(v["data"][1]["owned_by"], "openai");
        let (s, b) = Answer::Anthropic.render(None);
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["type"], "error");
        let (_, b) = Answer::Openai.render(None);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert!(v["error"]["message"].is_string());
    }
}
