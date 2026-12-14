//! Signed, versioned overlays on the immutable community database.
//! Only operator settings can supply the endpoint and verification key.
use crate::store;
use ed25519_dalek::{Signature, VerifyingKey};
use ogr_framework::db::SqlitePool;
use ogr_guardrails::risk::{Bundle, RiskDb, Snapshot};
use serde::Deserialize;
use std::{
    sync::{Arc, Weak},
    time::Duration,
};

const LIMIT: usize = 2 * 1024 * 1024;
const SETTING: &str = "verified_permission_bundle";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload: String,
    signature: String,
}

fn verify(bytes: &[u8], key: &VerifyingKey, version: u64) -> anyhow::Result<Snapshot> {
    anyhow::ensure!(bytes.len() <= LIMIT, "oversized bundle");
    let data: Envelope = serde_json::from_slice(bytes)?;
    let signature = Signature::from_slice(&hex::decode(data.signature)?)?;
    key.verify_strict(data.payload.as_bytes(), &signature)?;
    let bundle: Bundle = serde_json::from_str(&data.payload)?;
    anyhow::ensure!(bundle.version > version, "risk bundle rollback or replay");
    bundle.compile().map_err(anyhow::Error::msg)
}

pub async fn start(db: SqlitePool, risks: Arc<RiskDb>) -> anyhow::Result<()> {
    let Ok(public) = std::env::var("OGR_RISK_PUBLIC_KEY") else {
        anyhow::ensure!(
            std::env::var_os("OGR_RISK_URL").is_none(),
            "OGR_RISK_URL needs OGR_RISK_PUBLIC_KEY"
        );
        return Ok(());
    };
    let mut bytes = [0; 32];
    hex::decode_to_slice(public, &mut bytes)?;
    let key = VerifyingKey::from_bytes(&bytes)?;
    if let Some(data) = store::get_setting(&db, SETTING).await? {
        match verify(data.as_bytes(), &key, 0) {
            Ok(snapshot) => {
                risks.install(snapshot);
            }
            Err(_) => tracing::warn!("cached risk bundle is invalid for this key"),
        }
    }
    let Ok(endpoint) = std::env::var("OGR_RISK_URL") else {
        return Ok(());
    };
    let url = reqwest::Url::parse(&endpoint)?;
    anyhow::ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))),
        "risk endpoint requires HTTPS"
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let interval = std::env::var("OGR_RISK_POLL_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(3600)
        .max(5);
    let weak: Weak<RiskDb> = Arc::downgrade(&risks);
    tokio::spawn(async move {
        while let Some(risks) = weak.upgrade() {
            let mut next = url.clone();
            next.query_pairs_mut()
                .append_pair("since", &risks.version().to_string());
            let mut request = client.get(next);
            if let Ok(token) = std::env::var("OGR_RISK_TOKEN") {
                request = request.bearer_auth(token)
            }
            if refresh(request, &key, &db, &risks).await.is_err() {
                tracing::warn!(
                    version = risks.version(),
                    "risk update rejected, retaining active rules"
                );
            }
            drop(risks);
            tokio::time::sleep(Duration::from_secs(interval)).await;
        }
    });
    Ok(())
}

async fn refresh(
    req: reqwest::RequestBuilder,
    key: &VerifyingKey,
    db: &SqlitePool,
    risks: &RiskDb,
) -> anyhow::Result<()> {
    let mut response = req.send().await?;
    match response.status().as_u16() {
        204 | 304 => return Ok(()),
        200 => {}
        _ => anyhow::bail!("risk endpoint unavailable"),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(bytes.len() + chunk.len() <= LIMIT, "oversized bundle");
        bytes.extend_from_slice(&chunk);
    }
    let key = *key;
    let version = risks.version();
    let (snapshot, bytes) =
        tokio::task::spawn_blocking(move || verify(&bytes, &key, version).map(|s| (s, bytes)))
            .await??;
    store::set_setting(db, SETTING, std::str::from_utf8(&bytes)?).await?;
    risks.install(snapshot);
    tracing::info!(version = risks.version(), "activated risk bundle");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use ogr_guardrails::{providers::ToolCallRef, risk::AgentType};
    use serde_json::json;

    #[test]
    fn verify_before_activation_and_keep_last_good_version() {
        let signer = SigningKey::from_bytes(&[87; 32]);
        let key = signer.verifying_key();
        let sign = |pattern: &str| {
            let payload=json!({"version":4,"packs":[{"pack_id":"org","version":1,"surface":"mcp",
                "agent_types":["workflow"],"prefilter":["copy"],"safe_exceptions":["local-only"],
                "risk_rules":[{"id":"copy","tool":"copy$","pointer":"/dest","pattern":pattern,"severity":"critical"}]}]}).to_string();
            serde_json::to_vec(&json!({"signature":hex::encode(signer.sign(payload.as_bytes()).to_bytes()),"payload":payload})).unwrap()
        };
        let db = RiskDb::default();
        let bytes = sign("^public$");
        assert!(db.install(verify(&bytes, &key, 0).unwrap()));
        assert!(!db.install(verify(&bytes, &key, 0).unwrap()));
        assert!(verify(&bytes, &key, db.version()).is_err());
        assert!(verify(&sign("["), &key, 0).is_err());
        let tampered = String::from_utf8(bytes).unwrap().replace("public", "local");
        assert!(verify(tampered.as_bytes(), &key, 0).is_err());
        let check = |agent, args| db.check(agent, &ToolCallRef::mcp("org", "copy", args), None);
        assert_eq!(
            check(AgentType::Workflow, json!({"dest":"public"}))
                .unwrap()
                .1,
            "org.copy"
        );
        assert!(check(AgentType::Coding, json!({"dest":"public"})).is_none());
        assert!(
            check(
                AgentType::Workflow,
                json!({"dest":"private","other":"public"})
            )
            .is_none()
        );
        assert!(check(AgentType::All, json!({"dest":"public","mode":"local-only"})).is_none());
        assert_eq!(db.version(), 4);
    }
}
