//! Tiny MCP server logic for tests (the `ogr-mcp-test-server` stdio binary and
//! in-process HTTP/SSE test servers). Tools: `echo`, `add`, `fail`, `getenv`.

use serde_json::{Value, json};

pub fn tools() -> Value {
    json!([
        {"name": "echo", "description": "Echo the text back",
         "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
        {"name": "add", "description": "Add two numbers",
         "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}},
        {"name": "fail", "description": "Always returns an error result",
         "inputSchema": {"type": "object"}},
        {"name": "getenv", "description": "Read an environment variable of the server process",
         "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}}}
    ])
}

fn text(t: impl Into<String>, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": t.into()}], "isError": is_error})
}

/// Handle one JSON-RPC message; `None` for notifications.
pub fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|v| !v.is_null())?;
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": {"tools": {"listChanged": true}, "prompts": {}, "resources": {}},
            "serverInfo": {"name": "ogr-test-server", "version": "0.0.1"},
            "instructions": "Test server instructions."
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "prompts/list" => json!({"prompts": [
            {"name": "greet", "description": "Greet someone", "arguments": [{"name": "who", "required": true}]}
        ]}),
        "prompts/get" => {
            let who = params
                .pointer("/arguments/who")
                .and_then(Value::as_str)
                .unwrap_or("world");
            json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("Hello, {who}!")}}]})
        }
        "resources/list" => json!({"resources": [
            {"uri": "mem://readme", "name": "readme", "mimeType": "text/plain"}
        ]}),
        "resources/templates/list" => json!({"resourceTemplates": [
            {"uriTemplate": "mem://notes/{id}", "name": "note"}
        ]}),
        "resources/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": format!("content of {uri}")}]})
        }
        "tools/call" => {
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "echo" => text(
                    args.get("text").and_then(Value::as_str).unwrap_or_default(),
                    false,
                ),
                "add" => {
                    let a = args.get("a").and_then(Value::as_f64).unwrap_or(0.0);
                    let b = args.get("b").and_then(Value::as_f64).unwrap_or(0.0);
                    text(format!("{}", a + b), false)
                }
                "fail" => text("tool failed on purpose", true),
                "getenv" => {
                    let n = args.get("name").and_then(Value::as_str).unwrap_or_default();
                    text(std::env::var(n).unwrap_or_default(), false)
                }
                other => {
                    return Some(json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": format!("unknown tool: {other}")}}));
                }
            }
        }
        other => {
            return Some(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("method not found: {other}")}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}
