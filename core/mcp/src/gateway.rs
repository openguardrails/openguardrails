//! The gateway's own MCP server (`/mcp`, `/mcp/{slug}`): exposes the
//! aggregated tools of all reachable clients as `<client>-<tool>` and executes
//! `tools/call` through [`McpManager::execute_tool`] (so MCP hooks — governance,
//! guardrails, logging — apply). Prompts are exposed as `<client>-<prompt>`,
//! resources and resource templates with their own URIs; reads go back to the
//! server that listed them (Bifrost `mcpserverresources.go`).
//! Transport-agnostic: the HTTP layer feeds decoded JSON-RPC messages in and
//! writes the replies out.

use ogr_core::Context;
use serde_json::{Value, json};

use crate::config::{McpClientConfig, whitelist_allows};
use crate::manager::{ClientSnapshot, GatewayScope, McpManager};
use crate::session::{PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
use crate::tools;

type RpcResult = Result<Value, (i64, String)>;

impl McpManager {
    /// Handle one JSON-RPC message or batch for `/mcp` (`slug = None`) or
    /// `/mcp/{slug}`. Returns `None` when nothing needs to be sent back
    /// (notifications / responses only).
    pub async fn handle_gateway_message(
        &self,
        ctx: &mut Context,
        slug: Option<&str>,
        msg: Value,
    ) -> Option<Value> {
        let scope = self.resolve_gateway_scope(ctx, slug);
        self.handle_scoped(ctx, scope.as_ref(), msg).await
    }

    async fn handle_scoped(
        &self,
        ctx: &mut Context,
        scope: Option<&GatewayScope>,
        msg: Value,
    ) -> Option<Value> {
        if let Value::Array(items) = msg {
            let mut out = Vec::new();
            for m in items {
                if let Some(r) = Box::pin(self.handle_scoped(ctx, scope, m)).await {
                    out.push(r);
                }
            }
            return (!out.is_empty()).then_some(Value::Array(out));
        }
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            // A response to something we never sent, or garbage.
            return id.map(|id| rpc_error(id, -32600, "Invalid Request"));
        };
        let id = id?; // notifications get no reply
        let Some(scope) = scope else {
            return Some(rpc_error(id, -32001, "access_denied"));
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result: RpcResult = match method {
            "initialize" => Ok(self.initialize_result(ctx, &params, scope)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.gateway_tools(ctx, scope)})),
            "tools/call" => self.gateway_call(ctx, scope, &params).await,
            "prompts/list" => Ok(json!({"prompts": self.gateway_prompts(ctx, scope)})),
            "prompts/get" => self.gateway_prompt_get(ctx, scope, &params).await,
            "resources/list" => Ok(json!({"resources": self.gateway_resources(ctx, scope, false)})),
            "resources/templates/list" => {
                Ok(json!({"resourceTemplates": self.gateway_resources(ctx, scope, true)}))
            }
            "resources/read" => self.gateway_resource_read(ctx, scope, &params).await,
            "completion/complete" => self.gateway_complete(ctx, scope, &params).await,
            "logging/setLevel" => Ok(json!({})),
            other => Err((-32601, format!("Method not found: {other}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => rpc_error(id, code, &m),
        })
    }

    /// Clients the request reaches in this scope (prompts/resources), by name.
    fn reachable_clients(&self, ctx: &Context, scope: &GatewayScope) -> Vec<ClientSnapshot> {
        let mut snaps: Vec<ClientSnapshot> = self
            .list_clients()
            .into_iter()
            .filter(|c| {
                Self::scope_includes_client(scope, &c.config)
                    && self.client_reachable(ctx, &c.config)
            })
            .collect();
        snaps.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        snaps
    }

    fn initialize_result(&self, ctx: &Context, params: &Value, scope: &GatewayScope) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION);
        let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            PROTOCOL_VERSION
        };
        let clients = self.reachable_clients(ctx, scope);
        let mut parts: Vec<String> = Vec::new();
        let replace = matches!(scope, GatewayScope::Virtual(v) if v.instructions_mode == "replace");
        if !replace {
            parts.extend(clients.iter().filter_map(|c| {
                c.instructions
                    .as_ref()
                    .filter(|i| !i.trim().is_empty())
                    .map(|i| format!("## {}\n{}", c.config.name, i))
            }));
        }
        if let GatewayScope::Virtual(v) = scope
            && let Some(i) = v.instructions.as_ref().filter(|i| !i.trim().is_empty())
        {
            parts.push(format!(
                "<virtual_mcp name=\"{}\">\n{}\n</virtual_mcp>",
                v.name, i
            ));
        }
        let has_prompts = clients.iter().any(|c| !c.catalog.prompts.is_empty());
        let has_resources = clients
            .iter()
            .any(|c| !c.catalog.resources.is_empty() || !c.catalog.resource_templates.is_empty());
        let mut caps = json!({"tools": {"listChanged": false}});
        if has_prompts {
            caps["prompts"] = json!({"listChanged": false});
        }
        if has_resources {
            caps["resources"] = json!({"listChanged": false});
        }
        if has_prompts || has_resources {
            caps["completions"] = json!({});
        }
        let mut r = json!({
            "protocolVersion": version,
            "capabilities": caps,
            "serverInfo": {"name": "openguardrails", "version": env!("CARGO_PKG_VERSION")},
        });
        if !parts.is_empty() {
            r["instructions"] = json!(parts.join("\n\n"));
        }
        r
    }

    fn gateway_tools(&self, ctx: &Context, scope: &GatewayScope) -> Vec<Value> {
        self.visible_tools(ctx, scope)
            .iter()
            .map(|(c, t)| {
                let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
                tools::gateway_tool(&tools::prefixed_name(&c.name, name), t)
            })
            .collect()
    }

    async fn gateway_call(
        &self,
        ctx: &mut Context,
        scope: &GatewayScope,
        params: &Value,
    ) -> RpcResult {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let args = params
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let Some((client, tool)) = tools::split_tool_name(name) else {
            return Ok(error_result(format!(
                "Tool execution failed: unknown tool '{name}'"
            )));
        };
        let in_scope = self
            .list_clients()
            .into_iter()
            .find(|c| c.config.name == client)
            .is_some_and(|c| Self::scope_includes(scope, &c.config, tool));
        if !in_scope {
            return Ok(error_result(format!(
                "Tool execution failed: unknown tool '{name}'"
            )));
        }
        let call = ogr_schemas::McpToolCall {
            client: client.to_string(),
            tool: tool.to_string(),
            arguments: args,
            call_id: Some(format!("mcp-{name}")),
        };
        match self.execute_tool(ctx, call).await {
            Ok(r) => Ok(tools::mcp_call_result(&r)),
            Err(e) if e.error.code.as_deref() == Some("guardrail_violation") => {
                Err((-32001, format!("PermissionDenied: {}", e.error.message)))
            }
            Err(e) => Ok(error_result(format!(
                "Tool execution failed: {}",
                e.error.message
            ))),
        }
    }

    // ------------------------------------------------------------ prompts

    fn gateway_prompts(&self, ctx: &Context, scope: &GatewayScope) -> Vec<Value> {
        let mut out = Vec::new();
        for c in self.reachable_clients(ctx, scope) {
            for p in &c.catalog.prompts {
                let name = p.get("name").and_then(Value::as_str).unwrap_or_default();
                if name.is_empty() || !prompt_exposed(&c.config, name) {
                    continue;
                }
                let mut p = p.clone();
                p["name"] = json!(tools::prefixed_name(&c.config.name, name));
                out.push(p);
            }
        }
        out
    }

    /// Resolve a prefixed prompt name to `(client, prompt)` the caller may use.
    fn resolve_prompt(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
        name: &str,
    ) -> Option<(String, String)> {
        let (client, prompt) = tools::split_tool_name(name)?;
        let c = self
            .reachable_clients(ctx, scope)
            .into_iter()
            .find(|c| c.config.name == client)?;
        prompt_exposed(&c.config, prompt).then(|| (client.to_string(), prompt.to_string()))
    }

    async fn gateway_prompt_get(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
        params: &Value,
    ) -> RpcResult {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (client, prompt) = self
            .resolve_prompt(ctx, scope, name)
            .ok_or_else(|| (-32602, format!("unknown prompt '{name}'")))?;
        let mut fwd = params.clone();
        fwd["name"] = json!(prompt);
        self.client_request(&client, "prompts/get", fwd).await
    }

    // ------------------------------------------------------------ resources

    fn gateway_resources(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
        templates: bool,
    ) -> Vec<Value> {
        let (list_field, uri_field) = if templates {
            ("templates", "uriTemplate")
        } else {
            ("resources", "uri")
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for c in self.reachable_clients(ctx, scope) {
            let items = if list_field == "templates" {
                &c.catalog.resource_templates
            } else {
                &c.catalog.resources
            };
            for r in items {
                let uri = r.get(uri_field).and_then(Value::as_str).unwrap_or_default();
                if uri.is_empty()
                    || !resource_exposed(&c.config, uri)
                    || !seen.insert(uri.to_string())
                {
                    continue;
                }
                out.push(r.clone());
            }
        }
        out
    }

    /// The client serving a resource URI: one that lists it, else one whose
    /// exposed template's literal prefix matches.
    fn resource_owner(&self, ctx: &Context, scope: &GatewayScope, uri: &str) -> Option<String> {
        let clients = self.reachable_clients(ctx, scope);
        let lists = |c: &ClientSnapshot| {
            c.catalog.resources.iter().any(|r| {
                r.get("uri").and_then(Value::as_str) == Some(uri)
                    && resource_exposed(&c.config, uri)
            })
        };
        if let Some(c) = clients.iter().find(|c| lists(c)) {
            return Some(c.config.name.clone());
        }
        clients
            .iter()
            .find(|c| {
                c.catalog.resource_templates.iter().any(|t| {
                    let tpl = t
                        .get("uriTemplate")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let prefix = tpl.split('{').next().unwrap_or_default();
                    !prefix.is_empty()
                        && uri.starts_with(prefix)
                        && resource_exposed(&c.config, tpl)
                })
            })
            .map(|c| c.config.name.clone())
    }

    async fn gateway_resource_read(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
        params: &Value,
    ) -> RpcResult {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let client = self
            .resource_owner(ctx, scope, uri)
            .ok_or_else(|| (-32002, format!("Resource not found: {uri}")))?;
        self.client_request(&client, "resources/read", params.clone())
            .await
    }

    async fn gateway_complete(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
        params: &Value,
    ) -> RpcResult {
        let empty = json!({"completion": {"values": [], "hasMore": false}});
        let r = params.get("ref").cloned().unwrap_or_default();
        match r.get("type").and_then(Value::as_str) {
            Some("ref/prompt") => {
                let name = r.get("name").and_then(Value::as_str).unwrap_or_default();
                let Some((client, prompt)) = self.resolve_prompt(ctx, scope, name) else {
                    return Ok(empty);
                };
                let mut fwd = params.clone();
                fwd["ref"]["name"] = json!(prompt);
                self.client_request(&client, "completion/complete", fwd)
                    .await
            }
            Some("ref/resource") => {
                let uri = r.get("uri").and_then(Value::as_str).unwrap_or_default();
                let owner = self.reachable_clients(ctx, scope).into_iter().find(|c| {
                    c.catalog
                        .resource_templates
                        .iter()
                        .any(|t| t.get("uriTemplate").and_then(Value::as_str) == Some(uri))
                        && resource_exposed(&c.config, uri)
                });
                match owner {
                    Some(c) => {
                        self.client_request(&c.config.name, "completion/complete", params.clone())
                            .await
                    }
                    None => Ok(empty),
                }
            }
            _ => Ok(empty),
        }
    }
}

/// `prompts_to_expose`: absent = all, `["*"]` = all, `[]` = none.
fn prompt_exposed(cfg: &McpClientConfig, name: &str) -> bool {
    cfg.prompts_to_expose
        .as_deref()
        .is_none_or(|l| whitelist_allows(Some(l), name))
}

/// `resources_to_expose` (URIs and URI templates): absent = all.
fn resource_exposed(cfg: &McpClientConfig, uri: &str) -> bool {
    cfg.resources_to_expose
        .as_deref()
        .is_none_or(|l| whitelist_allows(Some(l), uri))
}

fn error_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
