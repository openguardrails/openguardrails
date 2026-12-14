//! A ticket belongs to one live call on this gateway. Never persist the raw
//! arguments or let a late, duplicate or cancelled reply grant a future call.
use async_trait::async_trait;
use ogr_guardrails::review::{ApprovalRequest, Approver, Resolution};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;

struct Ticket {
    request: ApprovalRequest,
    deadline: Instant,
    reply: oneshot::Sender<Resolution>,
}

pub struct Approvals {
    pending: Mutex<BTreeMap<Uuid, Ticket>>,
    enabled: RwLock<Arc<dyn Fn() -> bool + Send + Sync>>,
    webhook: Option<reqwest::Url>,
}

struct Pending<'a>(&'a Approvals, Uuid);
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

impl Approvals {
    pub fn new(webhook: Option<reqwest::Url>) -> Self {
        Self {
            pending: Default::default(),
            enabled: RwLock::new(Arc::new(|| false)),
            webhook,
        }
    }

    pub fn set_access(&self, enabled: impl Fn() -> bool + Send + Sync + 'static) {
        *self.enabled.write().unwrap() = Arc::new(enabled);
    }
    pub fn enabled(&self) -> bool {
        (self.enabled.read().unwrap())()
    }

    pub fn list(&self) -> Vec<Value> {
        if !self.enabled() {
            return vec![];
        }
        let now = Instant::now();
        self.pending.lock().unwrap().iter().filter(|(_,t)|t.deadline>now).map(|(id,t)|
            json!({"id":id,"remaining_ms":t.deadline.duration_since(now).as_millis(),"request":t.request})
        ).collect()
    }

    pub fn respond(&self, id: Uuid, approve: bool) -> bool {
        if !self.enabled() {
            return false;
        }
        let Some(t) = self.pending.lock().unwrap().remove(&id) else {
            return false;
        };
        t.deadline > Instant::now()
            && t.reply
                .send(if approve {
                    Resolution::Approved
                } else {
                    Resolution::Denied
                })
                .is_ok()
    }
}

#[async_trait]
impl Approver for Approvals {
    async fn review(&self, request: ApprovalRequest, timeout: Duration) -> Resolution {
        if !self.enabled() || serde_json::to_vec(&request).map_or(true, |v| v.len() > 128 * 1024) {
            return Resolution::Unavailable;
        }
        let (tx, rx) = oneshot::channel();
        let id = Uuid::new_v4();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.len() >= 256 {
                return Resolution::Unavailable;
            }
            pending.insert(
                id,
                Ticket {
                    request,
                    deadline: Instant::now() + timeout,
                    reply: tx,
                },
            );
        }
        let _pending = Pending(self, id);
        if let Some(url) = self.webhook.clone() {
            // Slack-compatible notification. The webhook never grants approval.
            tokio::spawn(async move {
                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(4))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                else {
                    return;
                };
                let text = format!(
                    "OpenGuardrails permission request {id}. Review the pending call in the gateway console."
                );
                if !client
                    .post(url)
                    .json(&json!({"text":text}))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    tracing::warn!(%id,"approval notification failed");
                }
            });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) if self.enabled() => reply,
            _ => Resolution::Expired,
        }
    }
}
