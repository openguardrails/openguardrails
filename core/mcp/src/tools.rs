//! Conversions between MCP tool shapes and the gateway's chat/responses shapes.
//!
//! Tools are exposed to models and to the `/mcp` gateway as `<client>-<tool>`
//! (Bifrost's naming; client names cannot contain hyphens, so the first `-`
//! splits unambiguously).

use ogr_schemas::{FunctionDef, McpToolResult, Tool};
use serde_json::{Map, Value, json};

/// `"github-create_issue"` → `("github", "create_issue")`.
pub fn split_tool_name(name: &str) -> Option<(&str, &str)> {
    name.split_once('-')
        .filter(|(c, t)| !c.is_empty() && !t.is_empty())
}

pub fn prefixed_name(client: &str, tool: &str) -> String {
    format!("{client}-{tool}")
}

/// Input schema normalized for LLM providers: always an object schema, and
/// array properties get an `items` (some providers reject arrays without one).
pub fn input_schema(mcp_tool: &Value) -> Value {
    let mut schema = mcp_tool
        .get("inputSchema")
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"type": "object"}));
    if schema.get("type").is_none() {
        schema["type"] = json!("object");
    }
    // Beside a root union an empty `properties` reads as "no parameters".
    if schema.get("properties").is_none() && !ogr_schemas::toolschema::has_root_composition(&schema)
    {
        schema["properties"] = json!({});
    }
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        fix_array_schemas(props);
    }
    schema
}

fn fix_array_schemas(props: &mut Map<String, Value>) {
    for v in props.values_mut() {
        fix_schema(v);
    }
}

fn fix_schema(v: &mut Value) {
    let Some(obj) = v.as_object_mut() else { return };
    if obj.get("type").and_then(Value::as_str) == Some("array") && !obj.contains_key("items") {
        obj.insert("items".into(), json!({}));
    }
    if let Some(items) = obj.get_mut("items") {
        fix_schema(items);
    }
    if let Some(p) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        fix_array_schemas(p);
    }
}

fn description(mcp_tool: &Value) -> Option<String> {
    mcp_tool
        .get("description")
        .and_then(Value::as_str)
        .map(String::from)
}

/// Chat-completions tool definition for a (prefixed) MCP tool.
pub fn chat_tool(prefixed: &str, mcp_tool: &Value) -> Tool {
    Tool {
        kind: "function".into(),
        function: Some(FunctionDef {
            name: prefixed.to_string(),
            description: description(mcp_tool),
            parameters: Some(input_schema(mcp_tool)),
            extra: Map::new(),
        }),
        extra: Map::new(),
    }
}

/// Management-API tool shape (`MCPClientTool`): unprefixed name plus MCP metadata.
pub fn api_tool(mcp_tool: &Value) -> Value {
    let mut o = Map::new();
    o.insert(
        "name".into(),
        mcp_tool.get("name").cloned().unwrap_or_default(),
    );
    if let Some(d) = description(mcp_tool) {
        o.insert("description".into(), Value::String(d));
    }
    o.insert("parameters".into(), input_schema(mcp_tool));
    for (src, dst) in [
        ("title", "title"),
        ("icons", "icons"),
        ("outputSchema", "output_schema"),
        ("annotations", "annotations"),
    ] {
        if let Some(v) = mcp_tool.get(src).filter(|v| !v.is_null()) {
            o.insert(dst.into(), v.clone());
        }
    }
    Value::Object(o)
}

/// MCP tool object as served by the gateway's own `/mcp` endpoint.
pub fn gateway_tool(prefixed: &str, mcp_tool: &Value) -> Value {
    let mut t = mcp_tool.clone();
    if let Some(o) = t.as_object_mut() {
        o.insert("name".into(), Value::String(prefixed.to_string()));
        o.insert("inputSchema".into(), input_schema(mcp_tool));
    }
    t
}

fn success_text(tool: &str) -> String {
    format!("MCP tool '{tool}' executed successfully")
}

/// Tool-message content for a result: a string when the result is text only,
/// otherwise an array of chat content parts (text + images).
pub fn result_content(result: &McpToolResult, tool: &str) -> Value {
    let mut texts = Vec::new();
    let mut parts = Vec::new();
    let mut has_media = false;
    for item in &result.content {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                let t = item.get("text").and_then(Value::as_str).unwrap_or_default();
                texts.push(t.to_string());
                parts.push(json!({"type": "text", "text": t}));
            }
            Some("image") => {
                has_media = true;
                let mime = item
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                let data = item.get("data").and_then(Value::as_str).unwrap_or_default();
                parts.push(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}}));
            }
            Some("resource") => {
                let r = item.get("resource").cloned().unwrap_or_default();
                if let Some(t) = r.get("text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                    parts.push(json!({"type": "text", "text": t}));
                } else {
                    let uri = r.get("uri").and_then(Value::as_str).unwrap_or_default();
                    let s = format!("[resource: {uri}]");
                    texts.push(s.clone());
                    parts.push(json!({"type": "text", "text": s}));
                }
            }
            Some("resource_link") => {
                let uri = item.get("uri").and_then(Value::as_str).unwrap_or_default();
                let name = item.get("name").and_then(Value::as_str).unwrap_or(uri);
                let s = format!("[{name}]({uri})");
                texts.push(s.clone());
                parts.push(json!({"type": "text", "text": s}));
            }
            _ => {
                let s = item.to_string();
                texts.push(s.clone());
                parts.push(json!({"type": "text", "text": s}));
            }
        }
    }
    if texts.is_empty()
        && let Some(sc) = &result.structured_content
    {
        texts.push(sc.to_string());
        parts.push(json!({"type": "text", "text": sc.to_string()}));
    }
    if has_media {
        return Value::Array(parts);
    }
    let joined = texts.join("").trim().to_string();
    if joined.is_empty() {
        Value::String(success_text(tool))
    } else {
        Value::String(joined)
    }
}

/// Chat-format tool message (`{"role":"tool","content":...,"tool_call_id":...}`).
pub fn chat_tool_message(call_id: Option<&str>, result: &McpToolResult, tool: &str) -> Value {
    let mut m = json!({"role": "tool", "content": result_content(result, tool)});
    if let Some(id) = call_id {
        m["tool_call_id"] = json!(id);
    }
    if result.is_error {
        m["is_error"] = json!(true);
    }
    m
}

/// Responses-format tool output item (`{"type":"function_call_output",...}`).
pub fn responses_tool_message(call_id: Option<&str>, result: &McpToolResult, tool: &str) -> Value {
    let output = match result_content(result, tool) {
        Value::String(s) => Value::String(s),
        Value::Array(parts) => Value::Array(
            parts
                .into_iter()
                .map(|p| match p.get("type").and_then(Value::as_str) {
                    Some("image_url") => json!({"type": "input_image", "image_url": p["image_url"]["url"]}),
                    _ => json!({"type": "input_text", "text": p.get("text").cloned().unwrap_or_default()}),
                })
                .collect(),
        ),
        other => other,
    };
    let mut m = json!({"type": "function_call_output", "output": output});
    if let Some(id) = call_id {
        m["call_id"] = json!(id);
    }
    if result.is_error {
        m["status"] = json!("incomplete");
    }
    m
}

/// MCP `tools/call` result object for the gateway's `/mcp` endpoint.
pub fn mcp_call_result(result: &McpToolResult) -> Value {
    let mut r = json!({"content": result.content, "isError": result.is_error});
    if let Some(sc) = &result.structured_content {
        r["structuredContent"] = sc.clone();
    }
    r
}

/// Parse a JSON-encoded arguments string (empty = no arguments).
pub fn parse_arguments(raw: Option<&str>) -> Result<Map<String, Value>, String> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(Value::Null) => Ok(Map::new()),
        Ok(_) => Err("tool arguments must be a JSON object".into()),
        Err(e) => Err(format!("invalid tool arguments JSON: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_schema() {
        assert_eq!(
            split_tool_name("gh-create-issue"),
            Some(("gh", "create-issue"))
        );
        assert_eq!(split_tool_name("nohyphen"), None);
        let s = input_schema(
            &json!({"name":"x","inputSchema":{"type":"object","properties":{"a":{"type":"array"}}}}),
        );
        assert_eq!(s["properties"]["a"]["items"], json!({}));
    }

    #[test]
    fn content_conversion() {
        let r = McpToolResult::text("hi", false);
        assert_eq!(result_content(&r, "t"), json!("hi"));
        let empty = McpToolResult::default();
        assert_eq!(
            result_content(&empty, "t"),
            json!("MCP tool 't' executed successfully")
        );
        let m = responses_tool_message(Some("c1"), &McpToolResult::text("no", true), "t");
        assert_eq!(m["status"], "incomplete");
        assert_eq!(m["call_id"], "c1");
    }

    // Bifrost #10575
    #[test]
    fn root_union_gets_no_empty_properties() {
        let union = json!({"oneOf":[{"properties":{"a":{}}}]});
        let s = input_schema(&json!({"name":"x","inputSchema":union}));
        assert!(s.get("properties").is_none() && s["type"] == "object");
        assert_eq!(input_schema(&json!({"name":"x"}))["properties"], json!({}));
    }
}
