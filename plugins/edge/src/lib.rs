//! Edge control plane: who may enroll, what each device enforces, and the CA
//! that signs the certificates devices present to local AI apps.
//!
//! The CA private key never leaves the gateway. A device generates its own
//! leaf key, sends the public half, and gets a short-lived certificate back,
//! only for a host the fleet policy intercepts. Revoking a device therefore
//! ends its ability to intercept once its last leaf expires.

pub mod ca;
pub mod inventory;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use ogr_edge_proto::{
    AgentConfig, EdgeSettings, EnrollRequest, EnrollResponse, Mode, SignRequest, SignResponse,
};
use ogr_framework::db::{SqlitePool, sqlx};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::sync::Mutex;

pub const ENROLL_PREFIX: &str = "ogr-enroll-";
pub const DEVICE_PREFIX: &str = "ck-ogr-agent-";

#[derive(Debug)]
pub enum EdgeError {
    NotFound(&'static str),
    Invalid(String),
    Unauthorized(&'static str),
    Conflict(String),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for EdgeError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

pub type Result<T> = std::result::Result<T, EdgeError>;

#[derive(Debug, Clone, Serialize)]
pub struct EnrollmentToken {
    pub id: String,
    pub name: String,
    pub virtual_key_set: bool,
    pub max_uses: i64,
    pub uses: i64,
    pub expires_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub id: String,
    pub hostname: String,
    pub platform: String,
    pub arch: String,
    pub agent_version: String,
    pub enrollment_token_id: String,
    pub created_at: String,
    pub last_seen_at: String,
    /// Which virtual key its traffic is attributed to; never sent out.
    #[serde(skip)]
    pub virtual_key: Option<String>,
    /// The user who signed it in from the browser.
    pub user_id: Option<String>,
}

/// A CA just generated or imported. The only answer that carries its key.
#[derive(Serialize)]
pub struct NewCa {
    pub cert_pem: String,
    pub private_key_pem: String,
    pub fingerprint: String,
}

pub struct EdgeService {
    db: SqlitePool,
    /// Serializes CA creation, so two requests cannot both generate one.
    ca_lock: Mutex<()>,
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 244 random bits (two v4 UUIDs).
fn secret(prefix: &str) -> String {
    format!(
        "{prefix}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn clip(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(128).collect()
}

impl EdgeService {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            db,
            ca_lock: Mutex::new(()),
        })
    }

    pub async fn ensure_schema(&self) -> anyhow::Result<()> {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS edge_kv (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS edge_enrollment_tokens (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                token_hash TEXT NOT NULL UNIQUE,
                virtual_key TEXT,
                max_uses INTEGER NOT NULL,
                uses INTEGER NOT NULL DEFAULT 0,
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS edge_devices (
                id TEXT PRIMARY KEY,
                token_hash TEXT NOT NULL UNIQUE,
                hostname TEXT NOT NULL,
                platform TEXT NOT NULL,
                arch TEXT NOT NULL,
                agent_version TEXT NOT NULL,
                virtual_key TEXT,
                enrollment_token_id TEXT NOT NULL,
                created_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS edge_device_info (
                device_id TEXT PRIMARY KEY REFERENCES edge_devices(id) ON DELETE CASCADE,
                os_version TEXT NOT NULL,
                hardware_id TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS edge_device_apps (
                device_id TEXT NOT NULL REFERENCES edge_devices(id) ON DELETE CASCADE,
                app_key TEXT NOT NULL,
                version TEXT NOT NULL,
                PRIMARY KEY (device_id, app_key)
            )",
            "CREATE TABLE IF NOT EXISTS edge_device_mcp (
                device_id TEXT NOT NULL REFERENCES edge_devices(id) ON DELETE CASCADE,
                mcp_key TEXT NOT NULL,
                name TEXT NOT NULL,
                app_key TEXT NOT NULL,
                transport TEXT NOT NULL,
                tools TEXT NOT NULL DEFAULT '[]',
                PRIMARY KEY (device_id, mcp_key, name, app_key)
            )",
            "CREATE TABLE IF NOT EXISTS edge_approvals (
                kind TEXT NOT NULL,
                key TEXT NOT NULL,
                status TEXT NOT NULL,
                note TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, key)
            )",
        ] {
            sqlx::query(stmt).execute(&self.db).await?;
        }
        // Tables created before these columns existed.
        for (table, column, alter) in [
            (
                "edge_device_mcp",
                "tools",
                "ALTER TABLE edge_device_mcp ADD COLUMN tools TEXT NOT NULL DEFAULT '[]'",
            ),
            // The user who signed the device in (browser sign-in).
            (
                "edge_enrollment_tokens",
                "user_id",
                "ALTER TABLE edge_enrollment_tokens ADD COLUMN user_id TEXT",
            ),
            (
                "edge_devices",
                "user_id",
                "ALTER TABLE edge_devices ADD COLUMN user_id TEXT",
            ),
        ] {
            let has: i64 = sqlx::query("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(&self.db)
                .await?
                .get(0);
            if has == 0 {
                sqlx::query(alter).execute(&self.db).await?;
            }
        }
        Ok(())
    }

    async fn kv(&self, key: &str) -> Result<Option<String>> {
        Ok(sqlx::query("SELECT value FROM edge_kv WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.db)
            .await?
            .map(|r| r.get(0)))
    }

    async fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO edge_kv (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    // ---------------------------------------------------------- settings

    pub async fn settings(&self) -> Result<EdgeSettings> {
        match self.kv("settings").await? {
            Some(s) => Ok(serde_json::from_str(&s)?),
            None => Ok(EdgeSettings::default()),
        }
    }

    pub async fn set_settings(&self, s: &EdgeSettings) -> Result<()> {
        s.validate().map_err(EdgeError::Invalid)?;
        self.kv_set("settings", &serde_json::to_string(s)?).await
    }

    // ---------------------------------------------------------------- CA

    pub async fn ca_pem(&self) -> Result<Option<String>> {
        Ok(self.load_ca().await?.map(|c| c.cert_pem))
    }

    async fn load_ca(&self) -> Result<Option<ca::Ca>> {
        match self.kv("ca").await? {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    /// Generate the fleet CA. Replacing one needs `rotate`: every device must
    /// then trust the new certificate before interception works again.
    pub async fn generate_ca(&self, rotate: bool) -> Result<NewCa> {
        self.put_ca(ca::Ca::generate()?, rotate).await
    }

    /// Use the organization's own CA.
    pub async fn import_ca(&self, cert_pem: &str, key_pem: &str, rotate: bool) -> Result<NewCa> {
        let ca =
            ca::Ca::import(cert_pem, key_pem).map_err(|e| EdgeError::Invalid(e.to_string()))?;
        self.put_ca(ca, rotate).await
    }

    async fn put_ca(&self, ca: ca::Ca, rotate: bool) -> Result<NewCa> {
        let _g = self.ca_lock.lock().await;
        if !rotate && self.load_ca().await?.is_some() {
            return Err(EdgeError::Conflict(
                "a CA already exists; pass rotate=true to replace it".into(),
            ));
        }
        self.kv_set("ca", &serde_json::to_string(&ca)?).await?;
        Ok(NewCa {
            fingerprint: ca::fingerprint(&ca.cert_pem).unwrap_or_default(),
            cert_pem: ca.cert_pem,
            private_key_pem: ca.key_pem,
        })
    }

    // ------------------------------------------------- enrollment tokens

    /// Returns the record and the token itself, which is not stored.
    pub async fn create_token(
        &self,
        name: &str,
        virtual_key: Option<&str>,
        max_uses: i64,
        ttl: chrono::Duration,
    ) -> Result<(EnrollmentToken, String)> {
        self.insert_token(name, virtual_key, max_uses, ttl, None)
            .await
    }

    /// A browser sign-in's token: one use, minutes long, for `user_id`'s
    /// device and attributed to their key. Not listed with the admin's tokens.
    pub async fn create_signin_token(
        &self,
        user_id: &str,
        name: &str,
        virtual_key: &str,
    ) -> Result<String> {
        sqlx::query(
            "DELETE FROM edge_enrollment_tokens
             WHERE user_id IS NOT NULL AND (uses >= max_uses OR expires_at < ?)",
        )
        .bind(now())
        .execute(&self.db)
        .await?;
        let ttl = chrono::Duration::minutes(5);
        Ok(self
            .insert_token(name, Some(virtual_key), 1, ttl, Some(user_id))
            .await?
            .1)
    }

    async fn insert_token(
        &self,
        name: &str,
        virtual_key: Option<&str>,
        max_uses: i64,
        ttl: chrono::Duration,
        user_id: Option<&str>,
    ) -> Result<(EnrollmentToken, String)> {
        let name = clip(name.trim());
        if name.is_empty() {
            return Err(EdgeError::Invalid("name is required".into()));
        }
        if max_uses < 1 {
            return Err(EdgeError::Invalid("max_uses must be at least 1".into()));
        }
        if ttl <= chrono::Duration::zero() || ttl > chrono::Duration::days(365) {
            return Err(EdgeError::Invalid(
                "expires_in_seconds must be between 1 second and 365 days".into(),
            ));
        }
        if virtual_key.is_some_and(|v| !v.starts_with("sk-ogr-")) {
            return Err(EdgeError::Invalid(
                "virtual_key must start with sk-ogr-".into(),
            ));
        }
        let token = secret(ENROLL_PREFIX);
        let rec = EnrollmentToken {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            virtual_key_set: virtual_key.is_some(),
            max_uses,
            uses: 0,
            expires_at: (Utc::now() + ttl).to_rfc3339(),
            created_at: now(),
        };
        sqlx::query(
            "INSERT INTO edge_enrollment_tokens
             (id, name, token_hash, virtual_key, max_uses, uses, expires_at, created_at, user_id)
             VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?)",
        )
        .bind(&rec.id)
        .bind(&rec.name)
        .bind(hash(&token))
        .bind(virtual_key)
        .bind(max_uses)
        .bind(&rec.expires_at)
        .bind(&rec.created_at)
        .bind(user_id)
        .execute(&self.db)
        .await?;
        Ok((rec, token))
    }

    pub async fn tokens(&self) -> Result<Vec<EnrollmentToken>> {
        let rows = sqlx::query(
            "SELECT * FROM edge_enrollment_tokens WHERE user_id IS NULL ORDER BY created_at DESC",
        )
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .iter()
            .map(|r| EnrollmentToken {
                id: r.get("id"),
                name: r.get("name"),
                virtual_key_set: r.get::<Option<String>, _>("virtual_key").is_some(),
                max_uses: r.get("max_uses"),
                uses: r.get("uses"),
                expires_at: r.get("expires_at"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    pub async fn delete_token(&self, id: &str) -> Result<()> {
        let n = sqlx::query("DELETE FROM edge_enrollment_tokens WHERE id = ?")
            .bind(id)
            .execute(&self.db)
            .await?
            .rows_affected();
        (n > 0)
            .then_some(())
            .ok_or(EdgeError::NotFound("enrollment token not found"))
    }

    // ----------------------------------------------------------- devices

    pub async fn enroll(&self, req: &EnrollRequest) -> Result<EnrollResponse> {
        const BAD: EdgeError = EdgeError::Unauthorized("invalid or expired enrollment token");
        let mut tx = self.db.begin().await?;
        // One statement checks and consumes a use, so concurrent enrollments
        // cannot exceed max_uses.
        let row = sqlx::query(
            "UPDATE edge_enrollment_tokens SET uses = uses + 1
             WHERE token_hash = ? AND uses < max_uses
             RETURNING id, virtual_key, expires_at, user_id",
        )
        .bind(hash(&req.token))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BAD)?;
        let expires: DateTime<Utc> = row.get::<String, _>("expires_at").parse()?;
        if expires <= Utc::now() {
            return Err(BAD); // dropping tx rolls the use back
        }
        let device_id = uuid::Uuid::new_v4().to_string();
        let device_token = secret(DEVICE_PREFIX);
        sqlx::query(
            "INSERT INTO edge_devices
             (id, token_hash, hostname, platform, arch, agent_version, virtual_key,
              enrollment_token_id, created_at, last_seen_at, user_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&device_id)
        .bind(hash(&device_token))
        .bind(clip(&req.hostname))
        .bind(clip(&req.platform))
        .bind(clip(&req.arch))
        .bind(clip(&req.agent_version))
        .bind(row.get::<Option<String>, _>("virtual_key"))
        .bind(row.get::<String, _>("id"))
        .bind(now())
        .bind(now())
        .bind(row.get::<Option<String>, _>("user_id"))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tracing::info!(device = %device_id, "edge device enrolled");
        Ok(EnrollResponse {
            device_id,
            device_token,
        })
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        let rows = sqlx::query("SELECT * FROM edge_devices ORDER BY created_at DESC")
            .fetch_all(&self.db)
            .await?;
        Ok(rows
            .iter()
            .map(|r| Device {
                id: r.get("id"),
                hostname: r.get("hostname"),
                platform: r.get("platform"),
                arch: r.get("arch"),
                agent_version: r.get("agent_version"),
                enrollment_token_id: r.get("enrollment_token_id"),
                created_at: r.get("created_at"),
                last_seen_at: r.get("last_seen_at"),
                virtual_key: r.get("virtual_key"),
                user_id: r.get("user_id"),
            })
            .collect())
    }

    /// Revoke: the device's token stops working immediately.
    pub async fn delete_device(&self, id: &str) -> Result<()> {
        let n = sqlx::query("DELETE FROM edge_devices WHERE id = ?")
            .bind(id)
            .execute(&self.db)
            .await?
            .rows_affected();
        (n > 0)
            .then_some(())
            .ok_or(EdgeError::NotFound("device not found"))
    }

    /// Authenticate a device token; returns (device id, virtual key).
    pub async fn authenticate(&self, token: &str) -> Result<(String, Option<String>)> {
        let row = sqlx::query(
            "UPDATE edge_devices SET last_seen_at = ? WHERE token_hash = ?
             RETURNING id, virtual_key",
        )
        .bind(now())
        .bind(hash(token))
        .fetch_optional(&self.db)
        .await?
        .ok_or(EdgeError::Unauthorized("unknown or revoked device"))?;
        Ok((row.get("id"), row.get("virtual_key")))
    }

    /// The user who signed the device in, if one did.
    pub async fn device_user(&self, device_id: &str) -> Result<Option<String>> {
        Ok(sqlx::query("SELECT user_id FROM edge_devices WHERE id = ?")
            .bind(device_id)
            .fetch_optional(&self.db)
            .await?
            .and_then(|r| r.get("user_id")))
    }

    /// Attribute the device's traffic to another key (the user's choice).
    pub async fn set_device_key(&self, device_id: &str, virtual_key: &str) -> Result<()> {
        sqlx::query("UPDATE edge_devices SET virtual_key = ? WHERE id = ?")
            .bind(virtual_key)
            .bind(device_id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    pub async fn agent_config(&self, token: &str) -> Result<AgentConfig> {
        let (_, virtual_key) = self.authenticate(token).await?;
        Ok(AgentConfig {
            settings: self.settings().await?,
            ca_pem: self.ca_pem().await?,
            virtual_key,
            approvals: self.approvals().await?,
            // The gateway handler fills this from its guardrails.
            responses: Default::default(),
        })
    }

    /// Sign a leaf for a host the fleet intercepts.
    pub async fn sign(&self, token: &str, req: &SignRequest) -> Result<SignResponse> {
        let (device, _) = self.authenticate(token).await?;
        let settings = self.settings().await?;
        let rule = settings
            .domains
            .iter()
            .find(|d| d.tls && d.host.eq_ignore_ascii_case(&req.host))
            .filter(|d| settings.interception && d.mode == Mode::Gateway)
            .ok_or_else(|| EdgeError::Invalid(format!("{} is not intercepted", clip(&req.host))))?;
        let ca = self
            .load_ca()
            .await?
            .ok_or_else(|| EdgeError::Conflict("no CA has been generated".into()))?;
        let host = rule.host.to_ascii_lowercase();
        let out = ca.sign(&host, &req.public_key_pem)?;
        tracing::info!(%device, %host, "edge leaf certificate signed");
        Ok(out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn svc() -> Arc<EdgeService> {
        let s = EdgeService::new(ogr_framework::db::open_memory().await.unwrap());
        s.ensure_schema().await.unwrap();
        s
    }

    pub(crate) fn req(token: &str) -> EnrollRequest {
        EnrollRequest {
            token: token.into(),
            hostname: "h\n1".into(),
            platform: "linux".into(),
            arch: "x86_64".into(),
            agent_version: "0".into(),
        }
    }

    #[tokio::test]
    async fn enroll_consumes_uses_and_respects_expiry_and_revocation() {
        let s = svc().await;
        let (_, tok) = s
            .create_token("t", Some("sk-ogr-x"), 1, chrono::Duration::hours(1))
            .await
            .unwrap();
        let d = s.enroll(&req(&tok)).await.unwrap();
        assert!(matches!(
            s.enroll(&req(&tok)).await,
            Err(EdgeError::Unauthorized(_))
        ));
        let cfg = s.agent_config(&d.device_token).await.unwrap();
        assert_eq!(cfg.virtual_key.as_deref(), Some("sk-ogr-x"));
        assert_eq!(s.devices().await.unwrap()[0].hostname, "h1");

        // The enrollment token is not a device token.
        assert!(s.agent_config(&tok).await.is_err());
        s.delete_device(&d.device_id).await.unwrap();
        assert!(matches!(
            s.agent_config(&d.device_token).await,
            Err(EdgeError::Unauthorized(_))
        ));

        let (rec, tok) = s
            .create_token("old", None, 5, chrono::Duration::hours(1))
            .await
            .unwrap();
        sqlx::query("UPDATE edge_enrollment_tokens SET expires_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00+00:00")
            .bind(&rec.id)
            .execute(&s.db)
            .await
            .unwrap();
        assert!(s.enroll(&req(&tok)).await.is_err());
        let uses = s.tokens().await.unwrap();
        assert_eq!(uses.iter().find(|t| t.id == rec.id).unwrap().uses, 0);
    }

    #[tokio::test]
    async fn browser_sign_in_enrolls_the_users_device() {
        let s = svc().await;
        let tok = s
            .create_signin_token("u1", "Sign-in: a@b.co", "sk-ogr-mine")
            .await
            .unwrap();
        // Not one of the admin's tokens.
        assert!(s.tokens().await.unwrap().is_empty());
        let d = s.enroll(&req(&tok)).await.unwrap();
        let cfg = s.agent_config(&d.device_token).await.unwrap();
        assert_eq!(cfg.virtual_key.as_deref(), Some("sk-ogr-mine"));
        assert_eq!(s.devices().await.unwrap()[0].user_id.as_deref(), Some("u1"));
        // One use; and a used one is cleared by the next sign-in.
        assert!(s.enroll(&req(&tok)).await.is_err());
        s.create_signin_token("u1", "Sign-in: a@b.co", "sk-ogr-mine")
            .await
            .unwrap();
        let n: i64 = sqlx::query("SELECT COUNT(*) FROM edge_enrollment_tokens")
            .fetch_one(&s.db)
            .await
            .unwrap()
            .get(0);
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn signs_only_intercepted_hosts() {
        let s = svc().await;
        let (_, tok) = s
            .create_token("t", None, 1, chrono::Duration::hours(1))
            .await
            .unwrap();
        let d = s.enroll(&req(&tok)).await.unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let sign = |host: &str| SignRequest {
            host: host.into(),
            public_key_pem: key.public_key_pem(),
        };
        assert!(matches!(
            s.sign(&d.device_token, &sign("api.anthropic.com")).await,
            Err(EdgeError::Conflict(_))
        ));
        s.generate_ca(false).await.unwrap();
        assert!(matches!(
            s.generate_ca(false).await,
            Err(EdgeError::Conflict(_))
        ));
        let out = s
            .sign(&d.device_token, &sign("api.anthropic.com"))
            .await
            .unwrap();
        assert!(out.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(out.not_after > Utc::now().timestamp());
        for bad in ["bank.example.com", "api.anthropic.com.evil.com", "*"] {
            assert!(
                matches!(
                    s.sign(&d.device_token, &sign(bad)).await,
                    Err(EdgeError::Invalid(_))
                ),
                "{bad}"
            );
        }
        assert!(s.sign("nope", &sign("api.anthropic.com")).await.is_err());
        let mut st = s.settings().await.unwrap();
        st.interception = false;
        s.set_settings(&st).await.unwrap();
        assert!(
            s.sign(&d.device_token, &sign("api.anthropic.com"))
                .await
                .is_err()
        );
    }
}
