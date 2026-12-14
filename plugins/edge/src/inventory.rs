//! Inventory reported by devices, and the fleet's decisions on it.

use std::collections::{BTreeMap, BTreeSet};

use ogr_edge_proto::{Approval, Approvals, Inventory, MAX_INVENTORY, valid_key};
use ogr_framework::db::sqlx::{self, Row};
use serde::{Deserialize, Serialize};

use crate::{EdgeError, EdgeService, Result, clip, now};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    App,
    Mcp,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::App => "app",
            Kind::Mcp => "mcp",
        }
    }
}

/// One row of the deduplicated catalogs.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEntry {
    pub key: String,
    /// Names devices know it by (MCP servers).
    pub names: Vec<String>,
    /// MCP servers: `stdio`, `http` or `sse`.
    pub transport: String,
    pub tools: Vec<String>,
    pub versions: Vec<String>,
    pub devices: usize,
    pub status: Approval,
    pub note: String,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceApp {
    pub key: String,
    pub version: String,
    pub status: Approval,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceMcp {
    pub key: String,
    pub name: String,
    pub app: String,
    pub transport: String,
    pub tools: Vec<String>,
    pub status: Approval,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DeviceDetail {
    pub os_version: String,
    pub hardware_id: String,
    pub apps: Vec<DeviceApp>,
    pub mcp_servers: Vec<DeviceMcp>,
}

fn tools(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

fn parse(s: &str) -> Approval {
    match s {
        "approved" => Approval::Approved,
        "denied" => Approval::Denied,
        _ => Approval::Pending,
    }
}

impl EdgeService {
    /// Replace the reporting device's inventory.
    pub async fn report_inventory(&self, token: &str, inv: &Inventory) -> Result<()> {
        let (device, _) = self.authenticate(token).await?;
        if inv.apps.len() > MAX_INVENTORY || inv.mcp_servers.len() > MAX_INVENTORY {
            return Err(EdgeError::Invalid("inventory is too large".into()));
        }
        let keys_ok = inv.apps.iter().all(|a| valid_key(&a.key))
            && inv
                .mcp_servers
                .iter()
                .all(|m| valid_key(&m.key) && valid_key(&m.app));
        if !keys_ok {
            return Err(EdgeError::Invalid("invalid inventory key".into()));
        }
        let mut tx = self.db.begin().await?;
        for table in ["edge_device_info", "edge_device_apps", "edge_device_mcp"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE device_id = ?"
            )))
            .bind(&device)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO edge_device_info VALUES (?, ?, ?)")
            .bind(&device)
            .bind(clip(&inv.os_version))
            .bind(clip(&inv.hardware_id))
            .execute(&mut *tx)
            .await?;
        for a in &inv.apps {
            sqlx::query("INSERT OR REPLACE INTO edge_device_apps VALUES (?, ?, ?)")
                .bind(&device)
                .bind(&a.key)
                .bind(clip(&a.version))
                .execute(&mut *tx)
                .await?;
        }
        for m in &inv.mcp_servers {
            sqlx::query(
                "INSERT OR REPLACE INTO edge_device_mcp
                 (device_id, mcp_key, name, app_key, transport, tools) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(&device)
            .bind(&m.key)
            .bind(clip(&m.name))
            .bind(&m.app)
            .bind(clip(&m.transport))
            .bind(serde_json::to_string(
                &m.tools
                    .iter()
                    .take(MAX_INVENTORY)
                    .map(|t| clip(t))
                    .collect::<Vec<_>>(),
            )?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn approvals(&self) -> Result<Approvals> {
        let mut out = Approvals::default();
        for r in sqlx::query("SELECT kind, key, status FROM edge_approvals")
            .fetch_all(&self.db)
            .await?
        {
            let status = parse(r.get::<&str, _>("status"));
            let map = match r.get::<&str, _>("kind") {
                "app" => &mut out.apps,
                _ => &mut out.mcp,
            };
            map.insert(r.get("key"), status);
        }
        Ok(out)
    }

    /// Decide on one or many entries. `Pending` clears a decision.
    pub async fn decide(
        &self,
        kind: Kind,
        keys: &[String],
        status: Approval,
        note: Option<&str>,
    ) -> Result<()> {
        if keys.is_empty() || keys.len() > MAX_INVENTORY || !keys.iter().all(|k| valid_key(k)) {
            return Err(EdgeError::Invalid("keys: 1 to 500 valid keys".into()));
        }
        let mut tx = self.db.begin().await?;
        for k in keys {
            if status == Approval::Pending {
                sqlx::query("DELETE FROM edge_approvals WHERE kind = ? AND key = ?")
                    .bind(kind.as_str())
                    .bind(k)
                    .execute(&mut *tx)
                    .await?;
                continue;
            }
            let s = match status {
                Approval::Approved => "approved",
                _ => "denied",
            };
            sqlx::query(
                "INSERT INTO edge_approvals (kind, key, status, note, updated_at)
                 VALUES (?, ?, ?, COALESCE(?, ''), ?)
                 ON CONFLICT(kind, key) DO UPDATE SET status = excluded.status,
                   note = COALESCE(?, note), updated_at = excluded.updated_at",
            )
            .bind(kind.as_str())
            .bind(k)
            .bind(s)
            .bind(note.map(clip))
            .bind(now())
            .bind(note.map(clip))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        tracing::info!(
            kind = kind.as_str(),
            ?keys,
            ?status,
            "edge approval changed"
        );
        Ok(())
    }

    /// Everything seen on the fleet or decided on, deduplicated by key.
    pub async fn catalog(&self, kind: Kind) -> Result<Vec<CatalogEntry>> {
        #[derive(Default)]
        struct Seen {
            names: BTreeSet<String>,
            versions: BTreeSet<String>,
            devices: BTreeSet<String>,
            transport: String,
            tools: BTreeSet<String>,
        }
        let mut seen: BTreeMap<String, Seen> = BTreeMap::new();
        let sql = match kind {
            Kind::App => {
                "SELECT device_id, app_key AS key, version, '' AS name, '' AS transport, '[]' AS tools FROM edge_device_apps"
            }
            Kind::Mcp => {
                "SELECT device_id, mcp_key AS key, '' AS version, name, transport, tools FROM edge_device_mcp"
            }
        };
        for r in sqlx::query(sql).fetch_all(&self.db).await? {
            let e = seen.entry(r.get("key")).or_default();
            e.devices.insert(r.get("device_id"));
            for (set, col) in [(&mut e.names, "name"), (&mut e.versions, "version")] {
                let v: String = r.get(col);
                if !v.is_empty() {
                    set.insert(v);
                }
            }
            e.transport = r.get("transport");
            e.tools.extend(tools(r.get("tools")));
        }
        let mut decided = BTreeMap::new();
        for r in
            sqlx::query("SELECT key, status, note, updated_at FROM edge_approvals WHERE kind = ?")
                .bind(kind.as_str())
                .fetch_all(&self.db)
                .await?
        {
            let key: String = r.get("key");
            seen.entry(key.clone()).or_default();
            decided.insert(
                key,
                (
                    parse(r.get::<&str, _>("status")),
                    r.get::<String, _>("note"),
                    r.get::<String, _>("updated_at"),
                ),
            );
        }
        Ok(seen
            .into_iter()
            .map(|(key, s)| {
                let d = decided.remove(&key);
                let (status, note, updated_at) = match d {
                    Some((s, n, u)) => (s, n, Some(u)),
                    None => (Approval::Pending, String::new(), None),
                };
                CatalogEntry {
                    key,
                    names: s.names.into_iter().collect(),
                    transport: s.transport,
                    tools: s.tools.into_iter().collect(),
                    versions: s.versions.into_iter().collect(),
                    devices: s.devices.len(),
                    status,
                    note,
                    updated_at,
                }
            })
            .collect())
    }

    /// Inventory of every device, by device id.
    pub async fn device_details(&self) -> Result<BTreeMap<String, DeviceDetail>> {
        let approvals = self.approvals().await?;
        let status =
            |m: &BTreeMap<String, Approval>, k: &str| m.get(k).copied().unwrap_or_default();
        let mut out: BTreeMap<String, DeviceDetail> = BTreeMap::new();
        for r in sqlx::query("SELECT * FROM edge_device_info")
            .fetch_all(&self.db)
            .await?
        {
            let d = out.entry(r.get("device_id")).or_default();
            d.os_version = r.get("os_version");
            d.hardware_id = r.get("hardware_id");
        }
        for r in sqlx::query("SELECT * FROM edge_device_apps ORDER BY app_key")
            .fetch_all(&self.db)
            .await?
        {
            let key: String = r.get("app_key");
            out.entry(r.get("device_id"))
                .or_default()
                .apps
                .push(DeviceApp {
                    status: status(&approvals.apps, &key),
                    version: r.get("version"),
                    key,
                });
        }
        for r in sqlx::query("SELECT * FROM edge_device_mcp ORDER BY name, app_key")
            .fetch_all(&self.db)
            .await?
        {
            let key: String = r.get("mcp_key");
            out.entry(r.get("device_id"))
                .or_default()
                .mcp_servers
                .push(DeviceMcp {
                    status: status(&approvals.mcp, &key),
                    name: r.get("name"),
                    app: r.get("app_key"),
                    transport: r.get("transport"),
                    tools: tools(r.get("tools")),
                    key,
                });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{req, svc};
    use ogr_edge_proto::{InstalledApp, McpServer};

    fn inv(app: &str, mcp: &[(&str, &str)]) -> Inventory {
        Inventory {
            os_version: "1".into(),
            hardware_id: "hw".into(),
            apps: vec![InstalledApp {
                key: app.into(),
                version: "2".into(),
            }],
            mcp_servers: mcp
                .iter()
                .map(|(k, n)| McpServer {
                    key: (*k).into(),
                    name: (*n).into(),
                    app: app.into(),
                    transport: "stdio".into(),
                    tools: vec!["read".into()],
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn catalogs_dedupe_and_decisions_reach_devices() {
        let s = svc().await;
        let (_, tok) = s
            .create_token("t", None, 2, chrono::Duration::hours(1))
            .await
            .unwrap();
        let a = s.enroll(&req(&tok)).await.unwrap();
        let b = s.enroll(&req(&tok)).await.unwrap();
        s.report_inventory(&a.device_token, &inv("claude-code", &[("npx:x", "one")]))
            .await
            .unwrap();
        s.report_inventory(
            &b.device_token,
            &inv("claude-code", &[("npx:x", "renamed")]),
        )
        .await
        .unwrap();
        // The same server under two names is one entry.
        let c = s.catalog(Kind::Mcp).await.unwrap();
        assert_eq!((c.len(), c[0].devices), (1, 2));
        assert_eq!(c[0].names, ["one", "renamed"]);
        assert_eq!(c[0].status, Approval::Pending);
        assert_eq!(c[0].tools, ["read"]);

        s.decide(Kind::Mcp, &["npx:x".into()], Approval::Denied, Some("no"))
            .await
            .unwrap();
        let cfg = s.agent_config(&a.device_token).await.unwrap();
        assert_eq!(cfg.approvals.mcp["npx:x"], Approval::Denied);
        let d = s.device_details().await.unwrap();
        assert_eq!(d[&b.device_id].mcp_servers[0].status, Approval::Denied);

        // A report replaces the previous one; the decision stays on record.
        s.report_inventory(&a.device_token, &inv("cursor", &[]))
            .await
            .unwrap();
        s.delete_device(&b.device_id).await.unwrap();
        let c = s.catalog(Kind::Mcp).await.unwrap();
        assert_eq!((c[0].devices, c[0].status), (0, Approval::Denied));
        s.decide(Kind::Mcp, &["npx:x".into()], Approval::Pending, None)
            .await
            .unwrap();
        assert!(s.catalog(Kind::Mcp).await.unwrap().is_empty());

        assert!(s.report_inventory("nope", &inv("x", &[])).await.is_err());
        let mut big = inv("x", &[]);
        big.apps = vec![big.apps[0].clone(); MAX_INVENTORY + 1];
        assert!(matches!(
            s.report_inventory(&a.device_token, &big).await,
            Err(EdgeError::Invalid(_))
        ));
    }
}
