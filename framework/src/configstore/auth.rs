//! Dashboard auth config (admin username/password) and sessions.
//!
//! Literal passwords are stored as bcrypt hashes (Bifrost `encrypt.Hash`).
//! `env.VAR` references are stored as references and compared against the
//! resolved value at login time.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ConfigStore, Result, now_rfc3339, secret};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AuthConfig {
    /// Raw username (literal or `env.VAR`).
    pub admin_username: String,
    /// bcrypt hash, or a raw `env.VAR` reference.
    pub admin_password: String,
    pub is_enabled: bool,
}

pub const BCRYPT_COST: u32 = 10;

pub fn hash_password(plain: &str) -> String {
    bcrypt::hash(plain, BCRYPT_COST).unwrap_or_default()
}

/// Verify a password against a bcrypt hash (blocking).
pub fn verify_password(plain: &str, hash: &str) -> bool {
    bcrypt::verify(plain, hash).unwrap_or(false)
}

fn is_bcrypt(s: &str) -> bool {
    s.starts_with("$2a$") || s.starts_with("$2b$") || s.starts_with("$2y$")
}

/// Constant-time-ish string comparison.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl AuthConfig {
    /// Build from an incoming API/config object, hashing a literal password.
    /// `existing` supplies the stored password when the incoming one is redacted/empty.
    pub fn from_input(input: &Value, existing: Option<&AuthConfig>) -> AuthConfig {
        let username = input
            .get("admin_username")
            .map(secret::to_raw)
            .unwrap_or_default();
        let pw_in = input.get("admin_password");
        let keep = match pw_in {
            None | Some(Value::Null) => true,
            Some(v) => secret::incoming_is_redacted(v) || secret::to_raw(v).is_empty(),
        };
        let password = if keep {
            existing
                .map(|e| e.admin_password.clone())
                .unwrap_or_default()
        } else {
            let raw = secret::to_raw(pw_in.unwrap());
            if secret::is_ref(&raw) || is_bcrypt(&raw) {
                raw
            } else {
                hash_password(&raw)
            }
        };
        let username = if username.is_empty() {
            existing
                .map(|e| e.admin_username.clone())
                .unwrap_or_default()
        } else {
            username
        };
        AuthConfig {
            admin_username: username,
            admin_password: password,
            is_enabled: input
                .get("is_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    pub fn username(&self) -> String {
        secret::resolve(&self.admin_username)
    }

    /// Verify credentials (blocking: bcrypt).
    pub fn verify(&self, username: &str, password: &str) -> bool {
        let user = self.username();
        if user.is_empty() || !ct_eq(&user, username) {
            return false;
        }
        if is_bcrypt(&self.admin_password) {
            bcrypt::verify(password, &self.admin_password).unwrap_or(false)
        } else {
            let expected = secret::resolve(&self.admin_password);
            !expected.is_empty() && ct_eq(&expected, password)
        }
    }

    /// API representation (password never returned).
    pub fn to_api(&self) -> Value {
        let password = if secret::is_ref(&self.admin_password) {
            serde_json::json!({
                "value": "<REDACTED>",
                "ref": self.admin_password,
                "type": secret::kind(&self.admin_password)
            })
        } else {
            serde_json::json!({ "value": "<redacted>" })
        };
        let username = if secret::is_ref(&self.admin_username) {
            serde_json::json!({
                "value": self.username(),
                "ref": self.admin_username,
                "type": secret::kind(&self.admin_username)
            })
        } else {
            serde_json::json!({ "value": self.admin_username, "type": "plain_text" })
        };
        serde_json::json!({
            "admin_username": username,
            "admin_password": password,
            "is_enabled": self.is_enabled,
        })
    }
}

impl ConfigStore {
    pub(crate) async fn load_auth_config(&self) -> Result<Option<AuthConfig>> {
        Ok(match self.kv_get("auth_config").await? {
            Some(v) => Some(serde_json::from_value(v)?),
            None => None,
        })
    }

    /// Persist the auth config. Returns true when credentials or the enabled flag changed.
    pub async fn set_auth_config(&self, cfg: &AuthConfig) -> Result<bool> {
        let before = self.load_auth_config().await?;
        self.kv_set("auth_config", &serde_json::to_value(cfg)?)
            .await?;
        self.refresh_caches().await?;
        Ok(before.as_ref() != Some(cfg))
    }

    /// A session of the local admin (no user).
    pub async fn create_session(&self, token: &str, ttl: chrono::Duration) -> Result<()> {
        self.create_user_session(token, ttl, None).await
    }

    /// A session bound to `user_id` (`None`: the local admin).
    pub async fn create_user_session(
        &self,
        token: &str,
        ttl: chrono::Duration,
        user_id: Option<&str>,
    ) -> Result<()> {
        let expires = (chrono::Utc::now() + ttl).to_rfc3339();
        sqlx::query(
            "INSERT INTO config_sessions (token, expires_at, created_at, user_id) VALUES (?, ?, ?, ?)",
        )
        .bind(token)
        .bind(expires)
        .bind(now_rfc3339())
        .bind(user_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn session_valid(&self, token: &str) -> Result<bool> {
        Ok(self.session_user(token).await?.is_some())
    }

    /// The live session's owner: `Some(None)` = local admin, `Some(Some(id))`
    /// = a user, `None` = no such (live) session.
    pub async fn session_user(&self, token: &str) -> Result<Option<Option<String>>> {
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT expires_at, user_id FROM config_sessions WHERE token = ?")
                .bind(token)
                .fetch_optional(self.pool())
                .await?;
        Ok(row.and_then(|(e, user)| {
            chrono::DateTime::parse_from_rfc3339(&e)
                .ok()
                .filter(|e| *e > chrono::Utc::now())
                .map(|_| user)
        }))
    }

    /// End every session of a user (removal, deactivation).
    pub async fn delete_user_sessions(&self, user_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM config_sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn delete_session(&self, token: &str) -> Result<()> {
        sqlx::query("DELETE FROM config_sessions WHERE token = ?")
            .bind(token)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn flush_sessions(&self) -> Result<()> {
        sqlx::query("DELETE FROM config_sessions")
            .execute(self.pool())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn auth_roundtrip_and_sessions() {
        let s = super::super::test_store().await;
        assert!(s.auth_config().is_none());
        let cfg = AuthConfig::from_input(
            &json!({"admin_username": "admin", "admin_password": "hunter22", "is_enabled": true}),
            None,
        );
        assert!(cfg.admin_password.starts_with("$2"));
        assert!(s.set_auth_config(&cfg).await.unwrap());
        let cached = s.auth_config().unwrap();
        assert!(cached.verify("admin", "hunter22"));
        assert!(!cached.verify("admin", "nope"));
        // Redacted password keeps the stored hash.
        let again = AuthConfig::from_input(
            &json!({"admin_username": {"value": "admin"}, "admin_password": {"value": "<redacted>"}, "is_enabled": true}),
            Some(&cached),
        );
        assert_eq!(again.admin_password, cached.admin_password);
        assert!(!s.set_auth_config(&again).await.unwrap());

        s.create_session("tok", chrono::Duration::hours(1))
            .await
            .unwrap();
        assert!(s.session_valid("tok").await.unwrap());
        s.flush_sessions().await.unwrap();
        assert!(!s.session_valid("tok").await.unwrap());
    }
}
