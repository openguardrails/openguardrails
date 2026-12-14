//! Virtual MCP management on [`McpManager`] (Bifrost `handlers/virtualmcp.go`
//! and the configstore's Virtual MCP methods): CRUD, virtual-key attachments,
//! slug allocation and `config.json` seeding.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use serde_json::Value;

use crate::config::slugify;
use crate::manager::{ManageError, McpManager};
use crate::virtual_mcp::{McpToolSpec, VirtualMcp, VirtualMcpRequest, valid_slug};

pub const ERR_SLUG_EXISTS: &str = "an MCP endpoint with this slug already exists";
pub const ERR_SLUG_INVALID: &str =
    "could not derive an MCP endpoint slug; provide an endpoint_slug";
pub const ERR_NOT_FOUND: &str = "virtual MCP not found";

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl McpManager {
    /// All Virtual MCPs in id order.
    pub fn list_virtual_mcps(&self) -> Vec<VirtualMcp> {
        self.vmcps.read().unwrap().clone()
    }

    pub fn get_virtual_mcp(&self, id: i64) -> Option<VirtualMcp> {
        self.vmcps
            .read()
            .unwrap()
            .iter()
            .find(|v| v.id == id)
            .cloned()
    }

    /// Virtual keys a Virtual MCP is attached to (sorted).
    pub fn virtual_mcp_key_ids(&self, id: i64) -> Vec<String> {
        self.vmcp_keys
            .read()
            .unwrap()
            .get(&id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Ids of the Virtual MCPs a virtual key is attached to (enabled or not).
    pub fn virtual_mcp_ids_for_key(&self, vk_id: &str) -> Vec<i64> {
        self.vmcp_keys
            .read()
            .unwrap()
            .iter()
            .filter(|(_, keys)| keys.contains(vk_id))
            .map(|(id, _)| *id)
            .collect()
    }

    fn slug_taken(&self, slug: &str, except: Option<i64>) -> bool {
        self.vmcps
            .read()
            .unwrap()
            .iter()
            .any(|v| v.endpoint_slug == slug && Some(v.id) != except)
            || self.client_by_slug(slug).is_some()
    }

    /// Explicit slug: validated and must be free. Derived: from the name,
    /// suffixed `-2`, `-3`, … on collision.
    fn allocate_slug(&self, explicit: Option<&str>, name: &str) -> Result<String, ManageError> {
        if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            if !valid_slug(s) {
                return Err(ManageError::bad_request(format!(
                    "invalid endpoint_slug '{s}': use lowercase letters, digits and single hyphens"
                )));
            }
            if self.slug_taken(s, None) {
                return Err(ManageError::new(409, ERR_SLUG_EXISTS));
            }
            return Ok(s.to_string());
        }
        let base = slugify(name);
        if base.is_empty() {
            return Err(ManageError::bad_request(ERR_SLUG_INVALID));
        }
        let mut slug = base.clone();
        let mut n = 2;
        while self.slug_taken(&slug, None) {
            slug = format!("{base}-{n}");
            n += 1;
        }
        Ok(slug)
    }

    /// Specs must name configured clients by `client_id` (a name is refused).
    fn validate_specs(&self, specs: &[McpToolSpec]) -> Result<(), ManageError> {
        let known: BTreeSet<String> = self
            .list_clients()
            .into_iter()
            .map(|c| c.config.id)
            .collect();
        let invalid: Vec<&str> = specs
            .iter()
            .filter(|s| s.mcp_client_id.is_empty() || !known.contains(&s.mcp_client_id))
            .map(|s| s.mcp_client_id.as_str())
            .collect();
        if invalid.is_empty() {
            Ok(())
        } else {
            Err(ManageError::bad_request(format!(
                "invalid MCP client IDs: {}",
                invalid.join(", ")
            )))
        }
    }

    fn validate_mode(mode: &str) -> Result<(), ManageError> {
        match mode {
            "append" | "replace" => Ok(()),
            other => Err(ManageError::bad_request(format!(
                "invalid instructions_mode '{other}': must be append or replace"
            ))),
        }
    }

    fn name_taken(&self, name: &str, except: Option<i64>) -> bool {
        self.vmcps
            .read()
            .unwrap()
            .iter()
            .any(|v| v.name == name && Some(v.id) != except)
    }

    async fn persist(&self, v: &mut VirtualMcp) -> Result<(), ManageError> {
        match &self.store {
            Some(store) => {
                v.id = store.put_virtual_mcp(v).await.map_err(|e| {
                    if e.to_string().contains("UNIQUE") {
                        ManageError::new(
                            409,
                            "a virtual MCP with this name or endpoint already exists",
                        )
                    } else {
                        ManageError::new(500, e.to_string())
                    }
                })?;
            }
            None if v.id == 0 => v.id = self.next_vmcp_id.fetch_add(1, Ordering::SeqCst),
            None => {}
        }
        let mut list = self.vmcps.write().unwrap();
        match list.iter_mut().find(|x| x.id == v.id) {
            Some(slot) => *slot = v.clone(),
            None => {
                list.push(v.clone());
                list.sort_by_key(|x| x.id);
            }
        }
        Ok(())
    }

    /// Create a Virtual MCP. `enabled` defaults to `true`, `instructions_mode`
    /// to `append`; `endpoint_slug` is derived from the name when omitted.
    pub async fn create_virtual_mcp(
        &self,
        req: VirtualMcpRequest,
    ) -> Result<VirtualMcp, ManageError> {
        let _w = self.vmcp_write.lock().await;
        let name = req.name.clone().unwrap_or_default();
        if name.trim().is_empty() {
            return Err(ManageError::bad_request("name is required"));
        }
        let tools = req.tools.clone().unwrap_or_default();
        self.validate_specs(&tools)?;
        let mode = req
            .instructions_mode
            .clone()
            .unwrap_or_else(|| "append".into());
        Self::validate_mode(&mode)?;
        if self.name_taken(&name, None) {
            return Err(ManageError::new(
                409,
                "a virtual MCP with this name or endpoint already exists",
            ));
        }
        let slug = self.allocate_slug(req.endpoint_slug.as_deref(), &name)?;
        let ts = now();
        let mut v = VirtualMcp {
            id: 0,
            name,
            endpoint_slug: slug,
            description: req.description.filter(|d| !d.is_empty()),
            instructions: req.instructions.filter(|d| !d.is_empty()),
            instructions_mode: mode,
            enabled: req.enabled.unwrap_or(true),
            tools,
            created_at: ts.clone(),
            updated_at: ts,
        };
        self.persist(&mut v).await?;
        for vk in req.virtual_key_ids.unwrap_or_default() {
            self.write_assignment(v.id, &vk, true).await?;
        }
        Ok(v)
    }

    /// Partial update; `endpoint_slug` is immutable and ignored. An empty
    /// `instructions` / `description` string clears it.
    pub async fn update_virtual_mcp(
        &self,
        id: i64,
        req: VirtualMcpRequest,
    ) -> Result<VirtualMcp, ManageError> {
        let _w = self.vmcp_write.lock().await;
        let mut v = self
            .get_virtual_mcp(id)
            .ok_or_else(|| ManageError::new(404, ERR_NOT_FOUND))?;
        if let Some(tools) = req.tools {
            self.validate_specs(&tools)?;
            v.tools = tools;
        }
        if let Some(name) = req.name.filter(|n| !n.trim().is_empty()) {
            if self.name_taken(&name, Some(id)) {
                return Err(ManageError::new(
                    409,
                    "a virtual MCP with this name or endpoint already exists",
                ));
            }
            v.name = name;
        }
        if let Some(d) = req.description {
            v.description = Some(d).filter(|d| !d.is_empty());
        }
        if let Some(i) = req.instructions {
            v.instructions = Some(i).filter(|d| !d.is_empty());
        }
        if let Some(m) = req.instructions_mode {
            Self::validate_mode(&m)?;
            v.instructions_mode = m;
        }
        if let Some(e) = req.enabled {
            v.enabled = e;
        }
        if let Some(keys) = req.virtual_key_ids {
            let current = self.virtual_mcp_key_ids(id);
            for vk in current.iter().filter(|k| !keys.contains(k)) {
                self.write_assignment(id, vk, false).await?;
            }
            for vk in keys.iter().filter(|k| !current.contains(k)) {
                self.write_assignment(id, vk, true).await?;
            }
        }
        v.updated_at = now();
        self.persist(&mut v).await?;
        Ok(v)
    }

    pub async fn delete_virtual_mcp(&self, id: i64) -> Result<VirtualMcp, ManageError> {
        let _w = self.vmcp_write.lock().await;
        let v = self
            .get_virtual_mcp(id)
            .ok_or_else(|| ManageError::new(404, ERR_NOT_FOUND))?;
        if let Some(store) = &self.store {
            store
                .delete_virtual_mcp(id)
                .await
                .map_err(|e| ManageError::new(500, e.to_string()))?;
        }
        self.vmcps.write().unwrap().retain(|x| x.id != id);
        self.vmcp_keys.write().unwrap().remove(&id);
        Ok(v)
    }

    async fn write_assignment(
        &self,
        id: i64,
        vk_id: &str,
        attached: bool,
    ) -> Result<(), ManageError> {
        if let Some(store) = &self.store {
            store
                .set_virtual_mcp_assignment(id, vk_id, attached)
                .await
                .map_err(|e| ManageError::new(500, e.to_string()))?;
        }
        let mut keys = self.vmcp_keys.write().unwrap();
        if attached {
            keys.entry(id).or_default().insert(vk_id.to_string());
        } else if let Some(s) = keys.get_mut(&id) {
            s.remove(vk_id);
        }
        Ok(())
    }

    /// Attach (or detach) a virtual key. The caller checks the key exists.
    pub async fn set_virtual_mcp_key(
        &self,
        id: i64,
        vk_id: &str,
        attached: bool,
    ) -> Result<(), ManageError> {
        let _w = self.vmcp_write.lock().await;
        if self.get_virtual_mcp(id).is_none() {
            return Err(ManageError::new(404, ERR_NOT_FOUND));
        }
        self.write_assignment(id, vk_id, attached).await
    }

    /// Drop every attachment of a deleted virtual key.
    pub async fn forget_virtual_key(&self, vk_id: &str) {
        for id in self.virtual_mcp_ids_for_key(vk_id) {
            let _ = self.set_virtual_mcp_key(id, vk_id, false).await;
        }
    }

    /// Load Virtual MCPs and attachments from the store; when the store has
    /// none, seed them from `config.json` (`mcp.virtual_mcps`, or the
    /// deprecated `mcp.tool_groups`). Specs may name clients by
    /// `mcp_client_name` there.
    pub(crate) async fn bootstrap_virtual_mcps(&self, mcp: Option<&Value>) -> anyhow::Result<()> {
        if let Some(store) = &self.store {
            let defs = store.list_virtual_mcps().await?;
            let assignments = store.virtual_mcp_assignments().await?;
            if !defs.is_empty() {
                *self.vmcps.write().unwrap() = defs;
                *self.vmcp_keys.write().unwrap() = assignments
                    .into_iter()
                    .map(|(k, v)| (k, v.into_iter().collect()))
                    .collect();
                return Ok(());
            }
        }
        let seeds = mcp
            .and_then(|m| m.get("virtual_mcps").or_else(|| m.get("tool_groups")))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let clients = self.list_clients();
        for mut raw in seeds {
            if let Some(specs) = raw.get_mut("tools").and_then(Value::as_array_mut) {
                for s in specs {
                    if s.get("mcp_client_id").and_then(Value::as_str).is_none()
                        && let Some(name) = s.get("mcp_client_name").and_then(Value::as_str)
                        && let Some(c) = clients.iter().find(|c| c.config.name == name)
                    {
                        s["mcp_client_id"] = Value::String(c.config.id.clone());
                    }
                }
            }
            let name = raw
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match VirtualMcpRequest::from_json(&raw) {
                Ok(req) => {
                    if let Err(e) = self.create_virtual_mcp(req).await {
                        tracing::error!(virtual_mcp = %name, error = %e, "skipping invalid virtual MCP from config.json");
                    }
                }
                Err(e) => {
                    tracing::error!(virtual_mcp = %name, error = %e, "skipping invalid virtual MCP from config.json")
                }
            }
        }
        Ok(())
    }
}
