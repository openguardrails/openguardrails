//! A2A v1 protocol bindings: JSON-RPC and HTTP+JSON ("REST"), normalized to
//! one [`Operation`] so the client-facing and agent-facing bindings can differ.
//!
//! JSON-RPC `params` is the canonical form. REST requests map onto the same
//! params (path segments become `id` / `taskId`, query strings become fields)
//! and REST responses carry the same object a JSON-RPC `result` would.

use serde_json::{Map, Value, json};

/// Transport binding names as they appear in agent cards and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    JsonRpc,
    Rest,
}

impl Binding {
    pub fn as_str(self) -> &'static str {
        match self {
            Binding::JsonRpc => "JSONRPC",
            Binding::Rest => "HTTP+JSON",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "JSONRPC" | "JSON-RPC" => Some(Binding::JsonRpc),
            "HTTP+JSON" | "HTTP_JSON" | "REST" => Some(Binding::Rest),
            _ => None,
        }
    }
}

/// A2A v1 operations the gateway proxies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    SendMessage,
    SendStreamingMessage,
    GetTask,
    ListTasks,
    CancelTask,
    SubscribeToTask,
    CreatePushConfig,
    GetPushConfig,
    ListPushConfigs,
    DeletePushConfig,
    GetExtendedAgentCard,
}

impl Method {
    pub const ALL: [Method; 11] = [
        Method::SendMessage,
        Method::SendStreamingMessage,
        Method::GetTask,
        Method::ListTasks,
        Method::CancelTask,
        Method::SubscribeToTask,
        Method::CreatePushConfig,
        Method::GetPushConfig,
        Method::ListPushConfigs,
        Method::DeletePushConfig,
        Method::GetExtendedAgentCard,
    ];

    /// JSON-RPC method name (also the Agent Logs operation name).
    pub fn name(self) -> &'static str {
        match self {
            Method::SendMessage => "SendMessage",
            Method::SendStreamingMessage => "SendStreamingMessage",
            Method::GetTask => "GetTask",
            Method::ListTasks => "ListTasks",
            Method::CancelTask => "CancelTask",
            Method::SubscribeToTask => "SubscribeToTask",
            Method::CreatePushConfig => "CreateTaskPushNotificationConfig",
            Method::GetPushConfig => "GetTaskPushNotificationConfig",
            Method::ListPushConfigs => "ListTaskPushNotificationConfigs",
            Method::DeletePushConfig => "DeleteTaskPushNotificationConfig",
            Method::GetExtendedAgentCard => "GetExtendedAgentCard",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == s)
    }

    pub fn is_streaming(self) -> bool {
        matches!(self, Method::SendStreamingMessage | Method::SubscribeToTask)
    }
}

/// One protocol operation with its JSON-RPC-shaped params.
#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub method: Method,
    pub params: Value,
}

impl Operation {
    pub fn new(method: Method, params: Value) -> Self {
        Self { method, params }
    }

    fn str_param(&self, keys: &[&str]) -> Option<String> {
        keys.iter()
            .find_map(|k| self.params.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    /// Task the operation targets (`id` for task operations, `taskId` for push
    /// configs and follow-up messages).
    pub fn task_id(&self) -> Option<String> {
        match self.method {
            Method::GetTask | Method::CancelTask | Method::SubscribeToTask => {
                self.str_param(&["id"])
            }
            Method::CreatePushConfig
            | Method::GetPushConfig
            | Method::ListPushConfigs
            | Method::DeletePushConfig => self
                .str_param(&["taskId", "task_id"])
                .or_else(|| {
                    self.params
                        .pointer("/config/taskId")
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .or_else(|| parent_task_id(&self.params)),
            Method::SendMessage | Method::SendStreamingMessage => self
                .params
                .pointer("/message/taskId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            _ => None,
        }
    }

    pub fn context_id(&self) -> Option<String> {
        match self.method {
            Method::SendMessage | Method::SendStreamingMessage => self
                .params
                .pointer("/message/contextId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            Method::ListTasks => self.str_param(&["contextId"]),
            _ => None,
        }
    }

    pub fn message_id(&self) -> Option<String> {
        self.params
            .pointer("/message/messageId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    }

    /// Push config id for get/delete.
    pub fn push_config_id(&self) -> Option<String> {
        match self.method {
            Method::GetPushConfig | Method::DeletePushConfig => self.str_param(&["id", "configId"]),
            _ => None,
        }
    }
}

fn parent_task_id(params: &Value) -> Option<String> {
    let parent = params
        .get("parent")
        .or_else(|| params.get("name"))?
        .as_str()?;
    let rest = parent.strip_prefix("tasks/")?;
    Some(rest.split('/').next()?.to_string()).filter(|s| !s.is_empty())
}

/// A2A protocol error with both JSON-RPC and HTTP+JSON representations.
#[derive(Debug, Clone, PartialEq)]
pub struct A2aError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    pub http_status: u16,
}

/// (JSON-RPC code, HTTP status, google.rpc status, ErrorInfo reason)
const ERROR_TABLE: &[(i64, u16, &str, &str)] = &[
    (-32001, 404, "NOT_FOUND", "TASK_NOT_FOUND"),
    (-32002, 409, "FAILED_PRECONDITION", "TASK_NOT_CANCELABLE"),
    (
        -32003,
        400,
        "UNIMPLEMENTED",
        "PUSH_NOTIFICATION_NOT_SUPPORTED",
    ),
    (-32004, 400, "UNIMPLEMENTED", "UNSUPPORTED_OPERATION"),
    (
        -32005,
        415,
        "INVALID_ARGUMENT",
        "CONTENT_TYPE_NOT_SUPPORTED",
    ),
    (-32006, 502, "INTERNAL", "INVALID_AGENT_RESPONSE"),
    (
        -32007,
        400,
        "FAILED_PRECONDITION",
        "EXTENDED_AGENT_CARD_NOT_CONFIGURED",
    ),
    (
        -32008,
        400,
        "FAILED_PRECONDITION",
        "EXTENSION_SUPPORT_REQUIRED",
    ),
    (-32009, 400, "FAILED_PRECONDITION", "VERSION_NOT_SUPPORTED"),
    (-32700, 400, "INVALID_ARGUMENT", "PARSE_ERROR"),
    (-32600, 400, "INVALID_ARGUMENT", "INVALID_REQUEST"),
    (-32601, 404, "UNIMPLEMENTED", "METHOD_NOT_FOUND"),
    (-32602, 400, "INVALID_ARGUMENT", "INVALID_PARAMS"),
    (-32603, 500, "INTERNAL", "INTERNAL"),
    (-31401, 401, "UNAUTHENTICATED", "UNAUTHENTICATED"),
    (-31403, 403, "PERMISSION_DENIED", "PERMISSION_DENIED"),
];

pub const PROTOCOL_DOMAIN: &str = "a2a-protocol.org";

impl A2aError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        let http_status = ERROR_TABLE
            .iter()
            .find(|e| e.0 == code)
            .map(|e| e.1)
            .unwrap_or(500);
        Self {
            code,
            message: message.into(),
            data: None,
            http_status,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.http_status = status;
        self
    }

    pub fn parse_error(m: impl Into<String>) -> Self {
        Self::new(-32700, m)
    }
    pub fn invalid_request(m: impl Into<String>) -> Self {
        Self::new(-32600, m)
    }
    pub fn method_not_found(m: impl Into<String>) -> Self {
        Self::new(-32601, m)
    }
    pub fn invalid_params(m: impl Into<String>) -> Self {
        Self::new(-32602, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(-32603, m)
    }
    pub fn unauthenticated(m: impl Into<String>) -> Self {
        Self::new(-31401, m)
    }
    pub fn permission_denied(m: impl Into<String>) -> Self {
        Self::new(-31403, m)
    }
    pub fn version_not_supported() -> Self {
        Self::new(-32009, "this version is not supported")
    }
    pub fn task_not_found(m: impl Into<String>) -> Self {
        Self::new(-32001, m)
    }
    pub fn unsupported_operation(m: impl Into<String>) -> Self {
        Self::new(-32004, m)
    }
    pub fn push_not_supported(m: impl Into<String>) -> Self {
        Self::new(-32003, m)
    }
    /// Upstream could not be reached or returned an unusable response.
    pub fn bad_gateway(m: impl Into<String>) -> Self {
        Self::new(-32603, m).with_status(502)
    }

    fn row(&self) -> Option<&'static (i64, u16, &'static str, &'static str)> {
        ERROR_TABLE.iter().find(|e| e.0 == self.code)
    }

    pub fn jsonrpc_error(&self) -> Value {
        let mut e = json!({"code": self.code, "message": self.message});
        if let Some(d) = &self.data {
            e["data"] = d.clone();
        }
        e
    }

    /// HTTP+JSON error body (`google.rpc.Status`-like, as the A2A REST binding uses).
    pub fn rest_body(&self) -> Value {
        let (status, reason) = self
            .row()
            .map(|r| (r.2, r.3))
            .unwrap_or(("INTERNAL", "INTERNAL"));
        json!({"error": {
            "code": self.http_status,
            "status": status,
            "message": self.message,
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": reason,
                "domain": PROTOCOL_DOMAIN,
            }],
        }})
    }

    /// Parse a JSON-RPC `error` object.
    pub fn from_jsonrpc(err: &Value) -> Self {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("upstream error")
            .to_string();
        let mut e = Self::new(code, message);
        e.data = err.get("data").cloned();
        e
    }

    /// Parse an HTTP+JSON error response.
    pub fn from_rest(status: u16, body: &Value) -> Self {
        let err = body.get("error").unwrap_or(body);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| format!("upstream HTTP {status}"));
        let reason = err.get("details").and_then(Value::as_array).and_then(|d| {
            d.iter()
                .find_map(|x| x.get("reason").and_then(Value::as_str))
        });
        let gstatus = err.get("status").and_then(Value::as_str);
        let code = reason
            .and_then(|r| ERROR_TABLE.iter().find(|e| e.3 == r))
            .map(|e| e.0)
            .or_else(|| {
                let s = gstatus?;
                ERROR_TABLE
                    .iter()
                    .find(|e| e.2 == s && e.1 == status)
                    .map(|e| e.0)
            })
            .unwrap_or(match status {
                400 => -32602,
                401 => -31401,
                403 => -31403,
                404 => -32001,
                405 | 501 => -32601,
                415 => -32005,
                _ => -32603,
            });
        let mut e = Self::new(code, message).with_status(status);
        e.data = err.get("details").cloned();
        e
    }
}

// ------------------------------------------------------------------ JSON-RPC

/// Rewrite snake_case top-level params keys to their ProtoJSON lowerCamelCase
/// names (A2A v1 requires both spellings to be accepted).
pub fn normalize_params(params: &mut Value) {
    let Some(o) = params.as_object_mut() else {
        return;
    };
    let keys: Vec<String> = o.keys().filter(|k| k.contains('_')).cloned().collect();
    for k in keys {
        let camel = snake_to_camel(&k);
        if !o.contains_key(&camel)
            && let Some(v) = o.remove(&k)
        {
            o.insert(camel, v);
        }
    }
}

fn snake_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, part) in s.split('_').enumerate() {
        if i == 0 || part.is_empty() {
            out.push_str(part);
        } else {
            let mut c = part.chars();
            if let Some(f) = c.next() {
                out.extend(f.to_uppercase());
                out.push_str(c.as_str());
            }
        }
    }
    out
}

/// JSON-RPC request id to echo (string or number; anything else is `null`).
pub fn jsonrpc_id(body: &Value) -> Value {
    match body.get("id") {
        Some(v @ (Value::String(_) | Value::Number(_))) => v.clone(),
        _ => Value::Null,
    }
}

/// Parse a JSON-RPC request. On failure returns the id to echo with the error.
pub fn parse_jsonrpc(body: &[u8]) -> Result<(Value, Operation), (Value, A2aError)> {
    let v: Value = serde_json::from_slice(body).map_err(|e| {
        (
            Value::Null,
            A2aError::parse_error(format!("invalid JSON: {e}")),
        )
    })?;
    let id = jsonrpc_id(&v);
    if v.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err((id, A2aError::invalid_request("jsonrpc must be \"2.0\"")));
    }
    let Some(name) = v.get("method").and_then(Value::as_str) else {
        return Err((id, A2aError::invalid_request("method is required")));
    };
    let Some(method) = Method::from_name(name) else {
        return Err((
            id,
            A2aError::method_not_found(format!("method not found: {name}")),
        ));
    };
    let mut params = v.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err((id, A2aError::invalid_params("params must be an object")));
    }
    normalize_params(&mut params);
    Ok((id, Operation::new(method, params)))
}

pub fn jsonrpc_request(op: &Operation, id: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": op.method.name(), "params": op.params})
}

pub fn jsonrpc_result(id: &Value, result: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn jsonrpc_error_response(id: &Value, err: &A2aError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": err.jsonrpc_error()})
}

// ------------------------------------------------------------------ HTTP+JSON

/// Decode a URL query string into ordered pairs.
pub fn query_pairs(query: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// Typed value for a REST query parameter (numbers and booleans become JSON
/// numbers/booleans so the params match their JSON-RPC form).
fn query_value(key: &str, raw: &str) -> Value {
    match key {
        "historyLength" | "pageSize" => raw
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.into())),
        "includeArtifacts" => Value::Bool(raw == "true"),
        _ => Value::String(raw.into()),
    }
}

fn body_object(body: &[u8]) -> Result<Map<String, Value>, A2aError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(o)) => Ok(o),
        Ok(_) => Err(A2aError::invalid_params(
            "request body must be a JSON object",
        )),
        Err(e) => Err(A2aError::parse_error(format!("invalid JSON: {e}"))),
    }
}

/// Percent-decode one path segment (`+` stays literal).
fn decode_segment(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Parse an HTTP+JSON request. `path` is relative to the binding root
/// (e.g. `/message:send`, `/tasks/t1:cancel`).
pub fn parse_rest(
    http_method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> Result<Operation, A2aError> {
    let path = path.trim_end_matches('/');
    let m = http_method.to_ascii_uppercase();
    let mut params = Map::new();
    for (k, v) in query_pairs(query) {
        let camel = snake_to_camel(&k);
        params.insert(camel.clone(), query_value(&camel, &v));
    }
    let with_body = |params: &mut Map<String, Value>| -> Result<(), A2aError> {
        let mut b = Value::Object(body_object(body)?);
        normalize_params(&mut b);
        if let Value::Object(o) = b {
            params.extend(o);
        }
        Ok(())
    };
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let not_found = || A2aError::method_not_found(format!("no A2A route for {m} {path}"));
    let method = match (m.as_str(), segments.as_slice()) {
        ("POST", ["message:send"]) => {
            with_body(&mut params)?;
            Method::SendMessage
        }
        ("POST", ["message:stream"]) => {
            with_body(&mut params)?;
            Method::SendStreamingMessage
        }
        ("GET", ["extendedAgentCard"]) | ("GET", ["card"]) => Method::GetExtendedAgentCard,
        ("GET", ["tasks"]) => Method::ListTasks,
        (_, ["tasks", rest]) => {
            if let Some(id) = rest.strip_suffix(":cancel") {
                if m != "POST" {
                    return Err(not_found());
                }
                with_body(&mut params)?;
                params.insert("id".into(), Value::String(decode_segment(id)));
                Method::CancelTask
            } else if let Some(id) = rest.strip_suffix(":subscribe") {
                if m != "POST" && m != "GET" {
                    return Err(not_found());
                }
                params.insert("id".into(), Value::String(decode_segment(id)));
                Method::SubscribeToTask
            } else if m == "GET" {
                params.insert("id".into(), Value::String(decode_segment(rest)));
                Method::GetTask
            } else {
                return Err(not_found());
            }
        }
        (_, ["tasks", task, "pushNotificationConfigs"]) => {
            let task = decode_segment(task);
            match m.as_str() {
                "POST" => {
                    with_body(&mut params)?;
                    params.insert("taskId".into(), Value::String(task));
                    Method::CreatePushConfig
                }
                "GET" => {
                    params.insert("taskId".into(), Value::String(task));
                    Method::ListPushConfigs
                }
                _ => return Err(not_found()),
            }
        }
        (_, ["tasks", task, "pushNotificationConfigs", cfg]) => {
            params.insert("taskId".into(), Value::String(decode_segment(task)));
            params.insert("id".into(), Value::String(decode_segment(cfg)));
            match m.as_str() {
                "GET" => Method::GetPushConfig,
                "DELETE" => Method::DeletePushConfig,
                _ => return Err(not_found()),
            }
        }
        _ => return Err(not_found()),
    };
    Ok(Operation::new(method, Value::Object(params)))
}

/// Percent-encode a path segment or query component (RFC 3986 unreserved kept).
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// An outbound HTTP+JSON request for `op`: `(method, path?query, body)`.
pub fn rest_request(op: &Operation) -> (&'static str, String, Option<Value>) {
    let mut params = op.params.as_object().cloned().unwrap_or_default();
    params.remove("tenant");
    let mut take = |k: &str| -> String {
        params
            .remove(k)
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default()
    };
    let to_query = |p: &Map<String, Value>| -> String {
        let pairs: Vec<String> = p
            .iter()
            .filter_map(|(k, v)| {
                let s = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => return None,
                };
                Some(format!("{}={}", enc(k), enc(&s)))
            })
            .collect();
        if pairs.is_empty() {
            String::new()
        } else {
            format!("?{}", pairs.join("&"))
        }
    };
    match op.method {
        Method::SendMessage => ("POST", "/message:send".into(), Some(op.params.clone())),
        Method::SendStreamingMessage => ("POST", "/message:stream".into(), Some(op.params.clone())),
        Method::GetExtendedAgentCard => ("GET", "/extendedAgentCard".into(), None),
        Method::ListTasks => ("GET", format!("/tasks{}", to_query(&params)), None),
        Method::GetTask => {
            let id = take("id");
            (
                "GET",
                format!("/tasks/{}{}", enc(&id), to_query(&params)),
                None,
            )
        }
        Method::CancelTask => {
            let id = take("id");
            (
                "POST",
                format!("/tasks/{}:cancel", enc(&id)),
                Some(Value::Object(params)),
            )
        }
        Method::SubscribeToTask => {
            let id = take("id");
            ("GET", format!("/tasks/{}:subscribe", enc(&id)), None)
        }
        Method::CreatePushConfig => {
            let task = op.task_id().unwrap_or_default();
            params.remove("taskId");
            (
                "POST",
                format!("/tasks/{}/pushNotificationConfigs", enc(&task)),
                Some(Value::Object(params)),
            )
        }
        Method::ListPushConfigs => {
            let task = op.task_id().unwrap_or_default();
            params.remove("taskId");
            (
                "GET",
                format!(
                    "/tasks/{}/pushNotificationConfigs{}",
                    enc(&task),
                    to_query(&params)
                ),
                None,
            )
        }
        Method::GetPushConfig | Method::DeletePushConfig => {
            let task = op.task_id().unwrap_or_default();
            let id = op.push_config_id().unwrap_or_default();
            let m = if op.method == Method::GetPushConfig {
                "GET"
            } else {
                "DELETE"
            };
            (
                m,
                format!("/tasks/{}/pushNotificationConfigs/{}", enc(&task), enc(&id)),
                None,
            )
        }
    }
}

/// A2A-Version header check: absent/empty or any 1.x is accepted.
pub fn supported_version(v: Option<&str>) -> bool {
    match v.map(str::trim) {
        None | Some("") => true,
        Some(v) => v.split('.').next() == Some("1"),
    }
}

/// Event type for one stream event (`task`, `message`, `status_update`, `artifact_update`).
pub fn event_type(event: &Value) -> Option<&'static str> {
    let o = event.as_object()?;
    if o.contains_key("statusUpdate") {
        Some("status_update")
    } else if o.contains_key("artifactUpdate") {
        Some("artifact_update")
    } else if o.contains_key("task") {
        Some("task")
    } else if o.contains_key("message") {
        Some("message")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonrpc_parse_and_normalize() {
        let (id, op) = parse_jsonrpc(
            br#"{"jsonrpc":"2.0","id":"r1","method":"GetTask","params":{"id":"t1","history_length":2}}"#,
        )
        .unwrap();
        assert_eq!(id, json!("r1"));
        assert_eq!(op.method, Method::GetTask);
        assert_eq!(op.params, json!({"id":"t1","historyLength":2}));
        assert_eq!(op.task_id().as_deref(), Some("t1"));

        let (id, e) =
            parse_jsonrpc(br#"{"jsonrpc":"2.0","id":7,"method":"message/send"}"#).unwrap_err();
        assert_eq!(id, json!(7));
        assert_eq!(e.code, -32601);
        assert_eq!(parse_jsonrpc(b"{").unwrap_err().1.code, -32700);
    }

    #[test]
    fn rest_roundtrip() {
        let cases = [
            (
                "POST",
                "/message:send",
                "",
                r#"{"message":{"messageId":"m"}}"#,
                Method::SendMessage,
            ),
            (
                "POST",
                "/message:stream",
                "",
                r#"{"message":{}}"#,
                Method::SendStreamingMessage,
            ),
            (
                "GET",
                "/tasks/t%201",
                "historyLength=3",
                "",
                Method::GetTask,
            ),
            (
                "GET",
                "/tasks",
                "contextId=c&pageSize=5",
                "",
                Method::ListTasks,
            ),
            ("POST", "/tasks/t1:cancel", "", "", Method::CancelTask),
            (
                "POST",
                "/tasks/t1:subscribe",
                "",
                "",
                Method::SubscribeToTask,
            ),
            (
                "GET",
                "/tasks/t1:subscribe",
                "",
                "",
                Method::SubscribeToTask,
            ),
            (
                "POST",
                "/tasks/t1/pushNotificationConfigs",
                "",
                r#"{"url":"https://cb"}"#,
                Method::CreatePushConfig,
            ),
            (
                "GET",
                "/tasks/t1/pushNotificationConfigs",
                "",
                "",
                Method::ListPushConfigs,
            ),
            (
                "GET",
                "/tasks/t1/pushNotificationConfigs/c1",
                "",
                "",
                Method::GetPushConfig,
            ),
            (
                "DELETE",
                "/tasks/t1/pushNotificationConfigs/c1",
                "",
                "",
                Method::DeletePushConfig,
            ),
            (
                "GET",
                "/extendedAgentCard",
                "",
                "",
                Method::GetExtendedAgentCard,
            ),
        ];
        for (m, p, q, b, want) in cases {
            let op = parse_rest(m, p, q, b.as_bytes()).unwrap_or_else(|e| panic!("{m} {p}: {e:?}"));
            assert_eq!(op.method, want, "{m} {p}");
            // Outbound mapping reproduces an equivalent request.
            let (om, op_path, body) = rest_request(&op);
            let (path, query) = op_path.split_once('?').unwrap_or((&op_path, ""));
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let back = parse_rest(om, path, query, body.as_bytes()).unwrap();
            assert_eq!(back, op, "{m} {p}");
        }
        let op = parse_rest("GET", "/tasks/t%201", "historyLength=3", b"").unwrap();
        assert_eq!(op.params, json!({"id":"t 1","historyLength":3}));
        assert_eq!(
            parse_rest("PUT", "/tasks/t1", "", b"").unwrap_err().code,
            -32601
        );
        assert_eq!(
            parse_rest("POST", "/tasks/t1/pushNotificationConfigs", "", b"")
                .unwrap()
                .task_id()
                .as_deref(),
            Some("t1")
        );
    }

    #[test]
    fn errors_map_both_ways() {
        let e = A2aError::task_not_found("no such task");
        assert_eq!(e.http_status, 404);
        let back = A2aError::from_rest(404, &e.rest_body());
        assert_eq!(back.code, -32001);
        assert_eq!(back.message, "no such task");
        let p = A2aError::permission_denied("denied");
        assert_eq!(p.http_status, 403);
        assert_eq!(A2aError::from_rest(403, &p.rest_body()).code, -31403);
        assert_eq!(A2aError::from_rest(500, &json!({})).code, -32603);
        let j = A2aError::from_jsonrpc(&json!({"code": -32002, "message": "nope"}));
        assert_eq!(j.http_status, 409);
    }

    #[test]
    fn versions_and_events() {
        assert!(supported_version(None));
        assert!(supported_version(Some("1.0")));
        assert!(supported_version(Some("1")));
        assert!(!supported_version(Some("0.3")));
        assert_eq!(
            event_type(&json!({"statusUpdate":{}})),
            Some("status_update")
        );
        assert_eq!(event_type(&json!({"task":{}})), Some("task"));
        assert_eq!(event_type(&json!({})), None);
    }
}
