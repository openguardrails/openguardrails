//! Config replication for clustered gateways.
//!
//! Every node keeps its own SQLite config store. Changes to the replicated
//! tables are captured by triggers into `cluster_changelog`, stamped with a
//! hybrid logical clock (HLC) by [`Replicator::collect`], shipped to peers
//! and applied there by [`Replicator::apply`]: per row, the newest HLC wins
//! (last-writer-wins register; ties broken by node id). Deletes leave a
//! tombstone so a late, older upsert cannot resurrect the row.
//!
//! Anti-entropy ([`Replicator::digest`], [`Replicator::versions`],
//! [`Replicator::diff`], [`Replicator::rows`]) repairs anything a node missed
//! (it was down, partitioned, or a broadcast failed), so the cluster converges
//! without a reliable broadcast.
//!
//! Rows written while applying peers' changes are not captured again: the
//! triggers check the one-row `cluster_apply` table, which `apply` sets inside
//! its own transaction (SQLite has one writer at a time, so no local write can
//! interleave and be missed).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

/// A replicated table and the subsystem that reloads after it changes.
#[derive(Debug, Clone, Copy)]
pub struct Replicated {
    pub table: &'static str,
    /// Reload group (see the gateway's cluster reload hooks).
    pub group: &'static str,
    /// Rows a trigger skips (`{R}` stands for `NEW`/`OLD`): node-local keys.
    pub skip: Option<&'static str>,
}

const fn t(table: &'static str, group: &'static str) -> Replicated {
    Replicated {
        table,
        group,
        skip: None,
    }
}

/// Tables replicated in phase 1, parents before children (foreign keys).
///
/// Not replicated (node-local by design): request, MCP, relay and agent logs;
/// async jobs and webhook deliveries (each node works its own queue); edge
/// devices and the edge CA; the skills repository (blobs). See
/// `docs/design/clustering.md`.
pub const TABLES: &[Replicated] = &[
    Replicated {
        table: "config_kv",
        group: "config",
        // Node-local keys: sandbox runtime ownership, restart flag and adaptive routing's state
        // snapshot (written by the cluster leader only; other nodes get holds
        // over the `adaptive_routing` topic, so replicating it would only
        // reload every node's config each time the leader saves).
        skip: Some(
            "{R}.\"key\" IN ('restart_required', 'ee.adaptive_routing.snapshot', 'ogr_sandbox_registry_v1')",
        ),
    },
    t("config_providers", "providers"),
    t("config_keys", "providers"),
    t("governance_docs", "governance"),
    t("config_sessions", "sessions"),
    t("guardrail_providers", "guardrails"),
    t("guardrail_rules", "guardrails"),
    t("guardrail_policies", "guardrails"),
    t("guardrail_settings", "guardrails"),
    t("ogr_mcp_clients", "mcp"),
    t("ogr_mcp_virtual_mcps", "mcp"),
    t("ogr_mcp_virtual_mcp_keys", "mcp"),
    t("ogr_mcp_kv", "mcp"),
    t("relays", "relays"),
    t("webhook_endpoints", "webhooks"),
    t("rss_feeds", "rss"),
    t("agent_registrations", "agents"),
];

/// One replicated row change. `pk` and `row` are the JSON texts SQLite
/// produced on the origin (`json_array` of the key, `json_object` of the
/// row), passed through untouched so every node keys rows identically.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub table: String,
    pub pk: String,
    /// `None`: the row was deleted.
    #[serde(default)]
    pub row: Option<String>,
    pub hlc: String,
}

/// A row's version, for anti-entropy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub table: String,
    pub pk: String,
    pub hlc: String,
}

/// What [`Replicator::apply`] did.
#[derive(Debug, Default, Clone, Serialize)]
pub struct ApplyReport {
    pub applied: usize,
    /// Older than (or equal to) what this node has.
    pub stale: usize,
    /// Tables this node does not replicate (a newer peer).
    pub unknown: usize,
    /// Rows the database refused (e.g. a unique name taken by another row).
    pub conflicts: usize,
    /// Reload groups touched.
    pub groups: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct TableInfo {
    name: String,
    group: String,
    columns: Vec<String>,
    pk: Vec<String>,
    skip: Option<String>,
}

/// Hybrid logical clock: `<unix ms, 13 digits>.<counter, 5 digits>.<node id>`,
/// so versions compare as strings.
pub struct Hlc {
    node: String,
    state: Mutex<(u64, u32)>,
}

pub fn hlc_parts(s: &str) -> Option<(u64, u32, &str)> {
    let mut it = s.splitn(3, '.');
    let ms = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    Some((ms, c, it.next()?))
}

fn hlc_fmt(ms: u64, c: u32, node: &str) -> String {
    format!("{ms:013}.{c:05}.{node}")
}

impl Hlc {
    pub fn new(node: &str) -> Self {
        Self {
            node: node.to_string(),
            state: Mutex::new((0, 0)),
        }
    }

    fn wall() -> u64 {
        chrono::Utc::now().timestamp_millis().max(0) as u64
    }

    /// A new timestamp, greater than every one issued or observed before.
    pub fn now(&self) -> String {
        let mut s = self.state.lock().unwrap();
        let wall = Self::wall();
        if wall > s.0 {
            *s = (wall, 0);
        } else {
            s.1 += 1;
        }
        hlc_fmt(s.0, s.1, &self.node)
    }

    /// Move past a timestamp seen from a peer.
    pub fn observe(&self, remote: &str) {
        let Some((ms, c, _)) = hlc_parts(remote) else {
            return;
        };
        let mut s = self.state.lock().unwrap();
        if (ms, c) > *s {
            *s = (ms, c);
        }
    }

    /// The version given to rows that existed before clustering was enabled:
    /// older than any real change.
    pub fn epoch(&self) -> String {
        hlc_fmt(0, 0, &self.node)
    }
}

fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Usage fields the governance flusher rewrites every few seconds; peers
/// share usage through counters, not rows (see `usage` in the gateway).
const VOLATILE_DOC_FIELDS: &[&str] = &[
    "current_usage",
    "last_reset",
    "token_current_usage",
    "token_last_reset",
    "request_current_usage",
    "request_last_reset",
];

/// Content hash used to drop writes that change nothing peers care about
/// (timestamps only, or usage counters).
pub fn content_hash(table: &str, row: &str) -> String {
    let mut v: Value = serde_json::from_str(row).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("updated_at");
        if table == "governance_docs"
            && matches!(
                o.get("kind").and_then(Value::as_str),
                Some("budget" | "rate_limit")
            )
            && let Some(data) = o.get("data").and_then(Value::as_str)
            && let Ok(mut d) = serde_json::from_str::<Value>(data)
        {
            if let Some(dm) = d.as_object_mut() {
                for f in VOLATILE_DOC_FIELDS {
                    dm.remove(*f);
                }
            }
            o.insert("data".into(), d);
        }
    }
    let canon = serde_json::to_string(&sorted(v)).unwrap_or_default();
    hex(&Sha256::digest(canon.as_bytes()))
}

fn sorted(v: Value) -> Value {
    match v {
        Value::Object(o) => {
            let m: BTreeMap<String, Value> = o.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            Value::Object(m.into_iter().collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(sorted).collect()),
        v => v,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const TRIGGER_PREFIX: &str = "ogr_cluster_";

/// Change capture and versioned apply over one config store database.
pub struct Replicator {
    pool: SqlitePool,
    node: String,
    clock: Hlc,
    tables: Vec<TableInfo>,
    by_name: HashMap<String, usize>,
    /// Serializes collect/apply (they read-modify-write `cluster_rows`).
    lock: tokio::sync::Mutex<()>,
}

impl Replicator {
    /// Create the cluster tables, (re)install the capture triggers on every
    /// table in `tables` that exists, and version rows that predate clustering.
    pub async fn install(
        pool: SqlitePool,
        node: &str,
        tables: &[Replicated],
    ) -> Result<Self, sqlx::Error> {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS cluster_changelog (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                tbl TEXT NOT NULL,
                pk TEXT NOT NULL,
                row TEXT
            )",
            "CREATE TABLE IF NOT EXISTS cluster_rows (
                tbl TEXT NOT NULL,
                pk TEXT NOT NULL,
                hlc TEXT NOT NULL,
                hash TEXT,
                deleted INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (tbl, pk)
            )",
            "CREATE TABLE IF NOT EXISTS cluster_apply (id INTEGER PRIMARY KEY CHECK (id = 1), active INTEGER NOT NULL)",
            "INSERT OR IGNORE INTO cluster_apply (id, active) VALUES (1, 0)",
            "UPDATE cluster_apply SET active = 0",
        ] {
            sqlx::query(stmt).execute(&pool).await?;
        }
        let mut infos = Vec::new();
        for r in tables {
            let cols = sqlx::query(
                "SELECT name, pk, upper(type) AS ty FROM pragma_table_info(?) ORDER BY cid",
            )
            .bind(r.table)
            .fetch_all(&pool)
            .await?;
            if cols.is_empty() {
                tracing::debug!(table = r.table, "replicated table absent, skipped");
                continue;
            }
            if cols
                .iter()
                .any(|c| c.get::<String, _>("ty").contains("BLOB"))
            {
                tracing::warn!(
                    table = r.table,
                    "BLOB columns are not replicated; table skipped"
                );
                continue;
            }
            let columns: Vec<String> = cols.iter().map(|c| c.get("name")).collect();
            let mut pk: Vec<(i64, String)> = cols
                .iter()
                .filter(|c| c.get::<i64, _>("pk") > 0)
                .map(|c| (c.get("pk"), c.get("name")))
                .collect();
            pk.sort();
            if pk.is_empty() {
                tracing::warn!(
                    table = r.table,
                    "table without a primary key is not replicated"
                );
                continue;
            }
            infos.push(TableInfo {
                name: r.table.to_string(),
                group: r.group.to_string(),
                columns,
                pk: pk.into_iter().map(|(_, n)| n).collect(),
                skip: r.skip.map(String::from),
            });
        }
        let me = Self {
            by_name: infos
                .iter()
                .enumerate()
                .map(|(i, t)| (t.name.clone(), i))
                .collect(),
            tables: infos,
            pool,
            node: node.to_string(),
            clock: Hlc::new(node),
            lock: tokio::sync::Mutex::new(()),
        };
        me.install_triggers().await?;
        me.adopt_existing().await?;
        Ok(me)
    }

    /// Drop the capture triggers (clustering off) so nothing accumulates.
    pub async fn uninstall(pool: &SqlitePool) -> Result<(), sqlx::Error> {
        let names: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ogr_cluster_%'",
        )
        .fetch_all(pool)
        .await?;
        for (n,) in names {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP TRIGGER IF EXISTS {}",
                q(&n)
            )))
            .execute(pool)
            .await?;
        }
        let has: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'cluster_changelog'",
        )
        .fetch_optional(pool)
        .await?;
        if has.is_some() {
            sqlx::query("DELETE FROM cluster_changelog")
                .execute(pool)
                .await?;
        }
        Ok(())
    }

    pub fn node(&self) -> &str {
        &self.node
    }

    pub fn clock(&self) -> &Hlc {
        &self.clock
    }

    /// Names of the tables being replicated.
    pub fn tables(&self) -> Vec<String> {
        self.tables.iter().map(|t| t.name.clone()).collect()
    }

    fn pk_expr(t: &TableInfo, r: &str) -> String {
        let parts: Vec<String> = t.pk.iter().map(|c| format!("{r}.{}", q(c))).collect();
        format!("json_array({})", parts.join(", "))
    }

    fn row_expr(t: &TableInfo, r: &str) -> String {
        let parts: Vec<String> = t
            .columns
            .iter()
            .map(|c| format!("{}, {r}.{}", lit(c), q(c)))
            .collect();
        format!("json_object({})", parts.join(", "))
    }

    async fn install_triggers(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let names: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ogr_cluster_%'",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (n,) in names {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP TRIGGER IF EXISTS {}",
                q(&n)
            )))
            .execute(&mut *tx)
            .await?;
        }
        for t in &self.tables {
            let when = |r: &str| {
                let mut w = "(SELECT active FROM cluster_apply) = 0".to_string();
                if let Some(s) = &t.skip {
                    w.push_str(&format!(" AND NOT ({})", s.replace("{R}", r)));
                }
                w
            };
            let tn = lit(&t.name);
            let stmts = [
                format!(
                    "CREATE TRIGGER {} AFTER INSERT ON {} WHEN {} BEGIN \
                     INSERT INTO cluster_changelog (tbl, pk, row) VALUES ({tn}, {}, {}); END",
                    q(&format!("{TRIGGER_PREFIX}{}_ins", t.name)),
                    q(&t.name),
                    when("NEW"),
                    Self::pk_expr(t, "NEW"),
                    Self::row_expr(t, "NEW"),
                ),
                format!(
                    "CREATE TRIGGER {} AFTER UPDATE ON {} WHEN {} BEGIN \
                     INSERT INTO cluster_changelog (tbl, pk, row) SELECT {tn}, {old}, NULL WHERE {old} <> {new}; \
                     INSERT INTO cluster_changelog (tbl, pk, row) VALUES ({tn}, {new}, {}); END",
                    q(&format!("{TRIGGER_PREFIX}{}_upd", t.name)),
                    q(&t.name),
                    when("NEW"),
                    Self::row_expr(t, "NEW"),
                    old = Self::pk_expr(t, "OLD"),
                    new = Self::pk_expr(t, "NEW"),
                ),
                format!(
                    "CREATE TRIGGER {} AFTER DELETE ON {} WHEN {} BEGIN \
                     INSERT INTO cluster_changelog (tbl, pk, row) VALUES ({tn}, {}, NULL); END",
                    q(&format!("{TRIGGER_PREFIX}{}_del", t.name)),
                    q(&t.name),
                    when("OLD"),
                    Self::pk_expr(t, "OLD"),
                ),
            ];
            for s in stmts {
                sqlx::query(sqlx::AssertSqlSafe(s))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Give rows without a version the epoch version (older than any change).
    async fn adopt_existing(&self) -> Result<(), sqlx::Error> {
        let _g = self.lock.lock().await;
        let epoch = self.clock.epoch();
        for t in &self.tables {
            let tn = q(&t.name);
            // Node-local rows are never versioned (they would make digests differ).
            let local = t.skip.as_ref().map(|x| x.replace("{R}", &tn));
            if let Some(local) = &local {
                let sql = format!(
                    "DELETE FROM cluster_rows WHERE tbl = ? AND pk IN (SELECT {} FROM {tn} WHERE {local})",
                    Self::pk_expr(t, &tn),
                );
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(&t.name)
                    .execute(&self.pool)
                    .await?;
            }
            let sql = format!(
                "SELECT {} AS pk, {} AS row FROM {tn} WHERE {} NOT IN (SELECT pk FROM cluster_rows WHERE tbl = ?){}",
                Self::pk_expr(t, &tn),
                Self::row_expr(t, &tn),
                Self::pk_expr(t, &tn),
                local.map(|l| format!(" AND NOT ({l})")).unwrap_or_default(),
            );
            let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&t.name)
                .fetch_all(&self.pool)
                .await?;
            for r in rows {
                let pk: String = r.get("pk");
                let row: String = r.get("row");
                sqlx::query(
                    "INSERT OR IGNORE INTO cluster_rows (tbl, pk, hlc, hash, deleted) VALUES (?, ?, ?, ?, 0)",
                )
                .bind(&t.name)
                .bind(&pk)
                .bind(&epoch)
                .bind(content_hash(&t.name, &row))
                .execute(&self.pool)
                .await?;
            }
        }
        // Writes captured before this point are covered by the adoption.
        sqlx::query("DELETE FROM cluster_changelog")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Turn captured local writes into versioned changes to broadcast.
    /// Writes that change nothing peers care about are dropped.
    pub async fn collect(&self, limit: i64) -> Result<Vec<Change>, sqlx::Error> {
        let _g = self.lock.lock().await;
        let mut tx = self.pool.begin().await?;
        let rows: Vec<(i64, String, String, Option<String>)> =
            sqlx::query_as("SELECT seq, tbl, pk, row FROM cluster_changelog ORDER BY seq LIMIT ?")
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
        let Some(max) = rows.last().map(|r| r.0) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (_, tbl, pk, row) in rows {
            let cur: Option<(Option<String>, i64)> =
                sqlx::query_as("SELECT hash, deleted FROM cluster_rows WHERE tbl = ? AND pk = ?")
                    .bind(&tbl)
                    .bind(&pk)
                    .fetch_optional(&mut *tx)
                    .await?;
            let hash = row.as_deref().map(|r| content_hash(&tbl, r));
            let unchanged = match (&cur, &hash) {
                (Some((h, 0)), Some(new)) => h.as_deref() == Some(new.as_str()),
                (Some((_, d)), None) => *d != 0,
                _ => false,
            };
            if unchanged {
                continue;
            }
            let hlc = self.clock.now();
            sqlx::query(
                "INSERT INTO cluster_rows (tbl, pk, hlc, hash, deleted) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(tbl, pk) DO UPDATE SET hlc = excluded.hlc, hash = excluded.hash, deleted = excluded.deleted",
            )
            .bind(&tbl)
            .bind(&pk)
            .bind(&hlc)
            .bind(&hash)
            .bind(row.is_none() as i64)
            .execute(&mut *tx)
            .await?;
            out.push(Change {
                table: tbl,
                pk,
                row,
                hlc,
            });
        }
        sqlx::query("DELETE FROM cluster_changelog WHERE seq <= ?")
            .bind(max)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Number of captured writes not yet collected.
    pub async fn backlog(&self) -> Result<i64, sqlx::Error> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cluster_changelog")
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    /// Apply peers' changes: per row, only a newer version than ours wins.
    pub async fn apply(&self, changes: &[Change]) -> Result<ApplyReport, sqlx::Error> {
        let mut rep = ApplyReport::default();
        if changes.is_empty() {
            return Ok(rep);
        }
        let _g = self.lock.lock().await;
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE cluster_apply SET active = 1")
            .execute(&mut *tx)
            .await?;
        for c in changes {
            let Some(t) = self.by_name.get(&c.table).map(|i| &self.tables[*i]) else {
                rep.unknown += 1;
                continue;
            };
            if hlc_parts(&c.hlc).is_none() {
                rep.unknown += 1;
                continue;
            }
            self.clock.observe(&c.hlc);
            let cur: Option<(String,)> =
                sqlx::query_as("SELECT hlc FROM cluster_rows WHERE tbl = ? AND pk = ?")
                    .bind(&c.table)
                    .bind(&c.pk)
                    .fetch_optional(&mut *tx)
                    .await?;
            if cur.is_some_and(|(h,)| h >= c.hlc) {
                rep.stale += 1;
                continue;
            }
            let res = match &c.row {
                Some(row) => {
                    let keys: BTreeSet<String> =
                        serde_json::from_str::<serde_json::Map<String, Value>>(row)
                            .map(|m| m.into_iter().map(|(k, _)| k).collect())
                            .unwrap_or_default();
                    // Columns both sides know: a newer peer's extra columns are
                    // dropped, an older peer's missing ones keep their defaults.
                    let cols: Vec<String> = t
                        .columns
                        .iter()
                        .filter(|c| keys.contains(c.as_str()))
                        .cloned()
                        .collect();
                    if t.pk.iter().any(|p| !keys.contains(p)) {
                        rep.conflicts += 1;
                        continue;
                    }
                    let names: Vec<String> = cols.iter().map(|c| q(c)).collect();
                    let vals: Vec<String> = cols
                        .iter()
                        .map(|c| format!("json_extract(?1, {})", lit(&format!("$.\"{c}\""))))
                        .collect();
                    let sets: Vec<String> = cols
                        .iter()
                        .filter(|c| !t.pk.contains(c))
                        .map(|c| format!("{0} = excluded.{0}", q(c)))
                        .collect();
                    let conflict = if sets.is_empty() {
                        "DO NOTHING".to_string()
                    } else {
                        format!("DO UPDATE SET {}", sets.join(", "))
                    };
                    let pk_cols: Vec<String> = t.pk.iter().map(|c| q(c)).collect();
                    let sql = format!(
                        "INSERT INTO {} ({}) SELECT {} WHERE 1 ON CONFLICT({}) {conflict}",
                        q(&t.name),
                        names.join(", "),
                        vals.join(", "),
                        pk_cols.join(", "),
                    );
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .bind(row)
                        .execute(&mut *tx)
                        .await
                }
                None => {
                    let conds: Vec<String> =
                        t.pk.iter()
                            .enumerate()
                            .map(|(i, c)| format!("{} = json_extract(?1, '$[{i}]')", q(c)))
                            .collect();
                    let sql = format!("DELETE FROM {} WHERE {}", q(&t.name), conds.join(" AND "));
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .bind(&c.pk)
                        .execute(&mut *tx)
                        .await
                }
            };
            if let Err(e) = res {
                tracing::warn!(table = %c.table, pk = %c.pk, error = %e, "replicated change refused");
                rep.conflicts += 1;
                continue;
            }
            sqlx::query(
                "INSERT INTO cluster_rows (tbl, pk, hlc, hash, deleted) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(tbl, pk) DO UPDATE SET hlc = excluded.hlc, hash = excluded.hash, deleted = excluded.deleted",
            )
            .bind(&c.table)
            .bind(&c.pk)
            .bind(&c.hlc)
            .bind(c.row.as_deref().map(|r| content_hash(&c.table, r)))
            .bind(c.row.is_none() as i64)
            .execute(&mut *tx)
            .await?;
            rep.applied += 1;
            rep.groups.insert(t.group.clone());
        }
        sqlx::query("UPDATE cluster_apply SET active = 0")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(rep)
    }

    /// Every row version this node holds (tombstones included).
    pub async fn versions(&self) -> Result<Vec<Version>, sqlx::Error> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT tbl, pk, hlc FROM cluster_rows ORDER BY tbl, pk")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(table, pk, hlc)| Version { table, pk, hlc })
            .collect())
    }

    /// Hash over all row versions: equal digests mean equal replicated state.
    pub async fn digest(&self) -> Result<String, sqlx::Error> {
        let mut h = Sha256::new();
        for v in self.versions().await? {
            h.update(v.table.as_bytes());
            h.update([0]);
            h.update(v.pk.as_bytes());
            h.update([0]);
            h.update(v.hlc.as_bytes());
            h.update(b"\n");
        }
        Ok(hex(&h.finalize()))
    }

    /// Compare with a peer's versions: `(rows to pull from it, rows to push to it)`.
    pub async fn diff(
        &self,
        remote: &[Version],
    ) -> Result<(Vec<Version>, Vec<Version>), sqlx::Error> {
        let local: HashMap<(String, String), String> = self
            .versions()
            .await?
            .into_iter()
            .map(|v| ((v.table, v.pk), v.hlc))
            .collect();
        let mut pull = Vec::new();
        for r in remote {
            match local.get(&(r.table.clone(), r.pk.clone())) {
                Some(l) if *l >= r.hlc => {}
                _ if self.by_name.contains_key(&r.table) => pull.push(r.clone()),
                _ => {}
            }
        }
        let remote_map: HashMap<(&str, &str), &str> = remote
            .iter()
            .map(|v| ((v.table.as_str(), v.pk.as_str()), v.hlc.as_str()))
            .collect();
        let mut push: Vec<Version> = local
            .iter()
            .filter(|((t, p), h)| {
                remote_map
                    .get(&(t.as_str(), p.as_str()))
                    .is_none_or(|r| *r < h.as_str())
            })
            .map(|((t, p), h)| Version {
                table: t.clone(),
                pk: p.clone(),
                hlc: h.clone(),
            })
            .collect();
        push.sort();
        Ok((pull, push))
    }

    /// The current state of the given rows as changes (tombstones as deletes),
    /// in replication order (parents first).
    pub async fn rows(&self, keys: &[Version]) -> Result<Vec<Change>, sqlx::Error> {
        let mut keys: Vec<&Version> = keys.iter().collect();
        keys.sort_by_key(|k| {
            (
                self.by_name.get(&k.table).copied().unwrap_or(usize::MAX),
                k.hlc.clone(),
            )
        });
        let mut out = Vec::new();
        for k in keys {
            let Some(t) = self.by_name.get(&k.table).map(|i| &self.tables[*i]) else {
                continue;
            };
            let meta: Option<(String, i64)> =
                sqlx::query_as("SELECT hlc, deleted FROM cluster_rows WHERE tbl = ? AND pk = ?")
                    .bind(&k.table)
                    .bind(&k.pk)
                    .fetch_optional(&self.pool)
                    .await?;
            let Some((hlc, deleted)) = meta else { continue };
            let row = if deleted != 0 {
                None
            } else {
                let conds: Vec<String> =
                    t.pk.iter()
                        .enumerate()
                        .map(|(i, c)| format!("{} = json_extract(?1, '$[{i}]')", q(c)))
                        .collect();
                let sql = format!(
                    "SELECT {} AS row FROM {} WHERE {}",
                    Self::row_expr(t, q(&t.name).as_str()),
                    q(&t.name),
                    conds.join(" AND ")
                );
                let r: Option<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(&k.pk)
                    .fetch_optional(&self.pool)
                    .await?;
                match r {
                    Some((row,)) => Some(row),
                    // Captured but not collected yet: the next broadcast carries it.
                    None => continue,
                }
            };
            out.push(Change {
                table: k.table.clone(),
                pk: k.pk.clone(),
                row,
                hlc,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> SqlitePool {
        let pool = crate::db::open_memory().await.unwrap();
        for s in [
            "CREATE TABLE parent (name TEXT PRIMARY KEY, config TEXT NOT NULL, updated_at TEXT)",
            "CREATE TABLE child (id TEXT PRIMARY KEY, parent TEXT NOT NULL REFERENCES parent(name) ON DELETE CASCADE, name TEXT NOT NULL UNIQUE, n INTEGER NOT NULL DEFAULT 0)",
            "CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            "CREATE TABLE seq (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL)",
            "CREATE TABLE local_only (id TEXT PRIMARY KEY)",
        ] {
            sqlx::query(s).execute(&pool).await.unwrap();
        }
        pool
    }

    const TABLES_T: &[Replicated] = &[
        t("parent", "p"),
        t("child", "p"),
        Replicated {
            table: "kv",
            group: "kv",
            skip: Some("{R}.\"key\" = 'local'"),
        },
        t("seq", "s"),
        t("missing", "m"),
    ];

    async fn node(id: &str) -> (SqlitePool, Replicator) {
        let pool = db().await;
        let r = Replicator::install(pool.clone(), id, TABLES_T)
            .await
            .unwrap();
        (pool, r)
    }

    async fn exec(pool: &SqlitePool, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn one(pool: &SqlitePool, sql: &str) -> Option<String> {
        sqlx::query_as::<_, (String,)>(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_optional(pool)
            .await
            .unwrap()
            .map(|r| r.0)
    }

    #[test]
    fn hlc_orders_and_observes() {
        let a = Hlc::new("a");
        let x = a.now();
        let y = a.now();
        assert!(y > x);
        let far = hlc_fmt(hlc_parts(&y).unwrap().0 + 60_000, 7, "b");
        a.observe(&far);
        assert!(a.now() > far);
        assert!(a.epoch() < x);
        assert_eq!(
            hlc_parts("0000000000001.00002.node.with.dots"),
            Some((1, 2, "node.with.dots"))
        );
    }

    #[test]
    fn usage_only_changes_hash_equal() {
        let a = r#"{"kind":"budget","id":"b","data":"{\"max_limit\":10,\"current_usage\":1,\"last_reset\":\"x\"}","updated_at":"1"}"#;
        let b = r#"{"kind":"budget","id":"b","data":"{\"current_usage\":5,\"max_limit\":10,\"last_reset\":\"y\"}","updated_at":"2"}"#;
        let c = r#"{"kind":"budget","id":"b","data":"{\"max_limit\":20,\"current_usage\":5}","updated_at":"2"}"#;
        assert_eq!(
            content_hash("governance_docs", a),
            content_hash("governance_docs", b)
        );
        assert_ne!(
            content_hash("governance_docs", a),
            content_hash("governance_docs", c)
        );
        // Other kinds keep usage-looking fields.
        let v1 = r#"{"kind":"virtual_key","data":"{\"current_usage\":1}"}"#;
        let v2 = r#"{"kind":"virtual_key","data":"{\"current_usage\":2}"}"#;
        assert_ne!(
            content_hash("governance_docs", v1),
            content_hash("governance_docs", v2)
        );
    }

    #[tokio::test]
    async fn replicates_inserts_updates_deletes() {
        let (pa, a) = node("a").await;
        let (pb, b) = node("b").await;
        assert_eq!(a.tables(), vec!["parent", "child", "kv", "seq"]);
        exec(
            &pa,
            "INSERT INTO parent VALUES ('openai', '{\"x\":1}', 't1')",
        )
        .await;
        exec(
            &pa,
            "INSERT INTO child (id, parent, name, n) VALUES ('k1', 'openai', 'key-1', 3)",
        )
        .await;
        exec(&pa, "INSERT INTO seq (name) VALUES ('first')").await;
        exec(&pa, "INSERT INTO kv VALUES ('local', 'node-only')").await;
        let ch = a.collect(100).await.unwrap();
        assert_eq!(ch.len(), 3, "{ch:?}");
        let rep = b.apply(&ch).await.unwrap();
        assert_eq!(rep.applied, 3);
        assert_eq!(rep.groups.into_iter().collect::<Vec<_>>(), vec!["p", "s"]);
        assert_eq!(
            one(&pb, "SELECT config FROM parent").await.unwrap(),
            "{\"x\":1}"
        );
        assert_eq!(
            one(&pb, "SELECT CAST(n AS TEXT) FROM child WHERE id = 'k1'")
                .await
                .unwrap(),
            "3"
        );
        assert_eq!(
            one(&pb, "SELECT name FROM seq WHERE id = 1").await.unwrap(),
            "first"
        );
        assert!(
            one(&pb, "SELECT value FROM kv").await.is_none(),
            "skipped key"
        );
        // Applying did not capture anything on b.
        assert_eq!(b.backlog().await.unwrap(), 0);
        assert!(b.collect(100).await.unwrap().is_empty());

        exec(
            &pa,
            "UPDATE parent SET config = '{\"x\":2}' WHERE name = 'openai'",
        )
        .await;
        exec(&pa, "DELETE FROM child WHERE id = 'k1'").await;
        let ch = a.collect(100).await.unwrap();
        assert_eq!(ch.len(), 2);
        b.apply(&ch).await.unwrap();
        assert_eq!(
            one(&pb, "SELECT config FROM parent").await.unwrap(),
            "{\"x\":2}"
        );
        assert!(one(&pb, "SELECT id FROM child").await.is_none());
        assert_eq!(a.digest().await.unwrap(), b.digest().await.unwrap());

        // Re-delivery and older versions are ignored.
        let rep = b.apply(&ch).await.unwrap();
        assert_eq!((rep.applied, rep.stale), (0, 2));
    }

    #[tokio::test]
    async fn sandbox_registry_stays_with_its_runtime() {
        let db = db().await;
        exec(
            &db,
            "CREATE TABLE config_kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        )
        .await;
        exec(
            &db,
            "INSERT INTO config_kv VALUES ('ogr_sandbox_registry_v1', 'before')",
        )
        .await;
        let repl = Replicator::install(db.clone(), "a", TABLES).await.unwrap();
        assert!(repl.versions().await.unwrap().is_empty());
        exec(&db, "UPDATE config_kv SET value = 'after'").await;
        assert!(repl.collect(10).await.unwrap().is_empty());
        exec(
            &db,
            "INSERT INTO config_kv VALUES ('proxy_config','shared')",
        )
        .await;
        assert_eq!(repl.collect(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn existing_node_local_rows_are_not_adopted() {
        let pa = db().await;
        let pb = db().await;
        exec(&pa, "INSERT INTO kv VALUES ('local', 'a-only')").await;
        exec(&pb, "INSERT INTO kv VALUES ('local', 'b-only')").await;
        let a = Replicator::install(pa.clone(), "a", TABLES_T)
            .await
            .unwrap();
        let b = Replicator::install(pb.clone(), "b", TABLES_T)
            .await
            .unwrap();
        assert!(a.versions().await.unwrap().is_empty());
        assert_eq!(a.digest().await.unwrap(), b.digest().await.unwrap());
    }

    #[tokio::test]
    async fn timestamp_only_writes_are_not_shipped() {
        let (pa, a) = node("a").await;
        exec(&pa, "INSERT INTO parent VALUES ('p', '{}', 't1')").await;
        assert_eq!(a.collect(10).await.unwrap().len(), 1);
        exec(&pa, "UPDATE parent SET updated_at = 't2'").await;
        assert!(a.collect(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn last_writer_wins_and_tombstones_hold() {
        let (pa, a) = node("a").await;
        let (pb, b) = node("b").await;
        exec(&pa, "INSERT INTO kv VALUES ('k', 'from-a')").await;
        let from_a = a.collect(10).await.unwrap();
        exec(&pb, "INSERT INTO kv VALUES ('k', 'from-b')").await;
        let from_b = b.collect(10).await.unwrap();
        // b wrote later: b's version wins on both nodes, whatever the order.
        assert!(from_b[0].hlc > from_a[0].hlc);
        a.apply(&from_b).await.unwrap();
        b.apply(&from_a).await.unwrap();
        assert_eq!(one(&pa, "SELECT value FROM kv").await.unwrap(), "from-b");
        assert_eq!(one(&pb, "SELECT value FROM kv").await.unwrap(), "from-b");

        exec(&pa, "DELETE FROM kv WHERE key = 'k'").await;
        let del = a.collect(10).await.unwrap();
        b.apply(&del).await.unwrap();
        // A late copy of the older upsert does not bring it back.
        let rep = b.apply(&from_b).await.unwrap();
        assert_eq!(rep.stale, 1);
        assert!(one(&pb, "SELECT value FROM kv").await.is_none());
    }

    #[tokio::test]
    async fn anti_entropy_converges() {
        let (pa, a) = node("a").await;
        let (pb, b) = node("b").await;
        // Rows from before clustering on both sides, plus changes b never got.
        exec(&pa, "INSERT INTO parent VALUES ('pa', '{}', NULL)").await;
        exec(&pb, "INSERT INTO parent VALUES ('pb', '{}', NULL)").await;
        let (pa2, a2) = (
            pa.clone(),
            Replicator::install(pa.clone(), "a", TABLES_T)
                .await
                .unwrap(),
        );
        let b2 = Replicator::install(pb.clone(), "b", TABLES_T)
            .await
            .unwrap();
        drop((a, b));
        exec(&pa2, "INSERT INTO child VALUES ('c', 'pa', 'n', 1)").await;
        a2.collect(10).await.unwrap(); // broadcast lost
        assert_ne!(a2.digest().await.unwrap(), b2.digest().await.unwrap());

        let (pull, push) = b2.diff(&a2.versions().await.unwrap()).await.unwrap();
        assert_eq!(pull.len(), 2, "{pull:?}");
        assert_eq!(push.len(), 1);
        let rows = a2.rows(&pull).await.unwrap();
        assert_eq!(rows[0].table, "parent", "parents first");
        b2.apply(&rows).await.unwrap();
        a2.apply(&b2.rows(&push).await.unwrap()).await.unwrap();
        assert_eq!(a2.digest().await.unwrap(), b2.digest().await.unwrap());
        assert_eq!(one(&pb, "SELECT id FROM child").await.unwrap(), "c");
        assert_eq!(
            one(&pa2, "SELECT name FROM parent WHERE name = 'pb'")
                .await
                .unwrap(),
            "pb"
        );
    }

    #[tokio::test]
    async fn conflicts_and_unknown_tables_are_counted() {
        let (pa, a) = node("a").await;
        let (pb, b) = node("b").await;
        exec(&pa, "INSERT INTO parent VALUES ('p', '{}', NULL)").await;
        exec(&pb, "INSERT INTO parent VALUES ('p', '{}', NULL)").await;
        exec(&pa, "INSERT INTO child VALUES ('c1', 'p', 'same-name', 0)").await;
        exec(&pb, "INSERT INTO child VALUES ('c2', 'p', 'same-name', 0)").await;
        let mut ch = a.collect(10).await.unwrap();
        b.collect(10).await.unwrap();
        ch.push(Change {
            table: "from_the_future".into(),
            pk: "[1]".into(),
            row: Some("{}".into()),
            hlc: a.clock().now(),
        });
        let rep = b.apply(&ch).await.unwrap();
        assert_eq!(rep.unknown, 1);
        assert_eq!(rep.conflicts, 1, "unique name taken");
    }

    #[tokio::test]
    async fn newer_peer_columns_are_ignored() {
        let (pb, b) = node("b").await;
        let row = r#"{"name":"p","config":"{}","updated_at":null,"added_later":"x"}"#;
        let rep = b
            .apply(&[Change {
                table: "parent".into(),
                pk: r#"["p"]"#.into(),
                row: Some(row.into()),
                hlc: b.clock().now(),
            }])
            .await
            .unwrap();
        assert_eq!(rep.applied, 1);
        assert_eq!(one(&pb, "SELECT name FROM parent").await.unwrap(), "p");
    }

    #[tokio::test]
    async fn uninstall_drops_triggers() {
        let (pa, _a) = node("a").await;
        Replicator::uninstall(&pa).await.unwrap();
        exec(&pa, "INSERT INTO kv VALUES ('x', 'y')").await;
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cluster_changelog")
            .fetch_one(&pa)
            .await
            .unwrap();
        assert_eq!(n, 0);
        // Idempotent, and fine on a database that never clustered.
        Replicator::uninstall(&db().await).await.unwrap();
    }
}
