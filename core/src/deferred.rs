//! Deferred per-request work whose results belong in the request's log entry
//! but must not delay the response (e.g. monitor-mode guardrails, which
//! Bifrost evaluates in the background).
//!
//! A plugin registers a task with [`defer`]; the task resolves to context
//! values (`key -> value`) to merge. The logging plugin [`take`]s the tasks for
//! a request, waits for them (bounded), merges the values and only then writes
//! the log entry.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use tokio::task::JoinHandle;

pub type DeferredValues = HashMap<String, Value>;

static PENDING: LazyLock<Mutex<HashMap<String, Vec<JoinHandle<DeferredValues>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run `fut` in the background and attach its values to `request_id`'s log.
pub fn defer<F>(request_id: &str, fut: F)
where
    F: Future<Output = DeferredValues> + Send + 'static,
{
    let handle = tokio::spawn(fut);
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(request_id.to_string())
        .or_default()
        .push(handle);
}

/// Remove and return the pending tasks for a request.
pub fn take(request_id: &str) -> Vec<JoinHandle<DeferredValues>> {
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(request_id)
        .unwrap_or_default()
}

/// Merge deferred values into `target`: objects merge per key, arrays append,
/// anything else is replaced.
pub fn merge(target: &mut Value, add: Value) {
    match (target, add) {
        (Value::Object(t), Value::Object(a)) => {
            for (k, v) in a {
                match t.get_mut(&k) {
                    Some(existing) => merge(existing, v),
                    None => {
                        t.insert(k, v);
                    }
                }
            }
        }
        (Value::Array(t), Value::Array(a)) => t.extend(a),
        (t, a) => *t = a,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn defer_take_merge() {
        defer("r1", async {
            DeferredValues::from([("k".into(), json!({"a": [2]}))])
        });
        let handles = take("r1");
        assert_eq!(handles.len(), 1);
        assert!(take("r1").is_empty());
        let mut v = json!({"a": [1], "b": true});
        for h in handles {
            for (_, add) in h.await.unwrap() {
                merge(&mut v, add);
            }
        }
        assert_eq!(v, json!({"a": [1, 2], "b": true}));
    }
}
