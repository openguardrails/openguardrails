//! Reserved for transport-authenticated VM/container sessions. No resolver
//! is installed today. Edge telemetry and request headers are not attestation.
use std::net::SocketAddr;

pub enum IsolationLevel {
    Container,
    MicroVm,
}
pub enum NetworkPolicy {
    Airgapped,
    Allowlist,
    EgressProxy,
    Open,
}

pub struct SandboxContext {
    pub sandbox_id: String,
    pub isolation_level: IsolationLevel,
    pub network_policy: NetworkPolicy,
    pub ephemeral: bool,
    pub mounted_secrets: bool,
}

#[async_trait::async_trait]
pub trait SandboxResolver: Send + Sync {
    async fn resolve(
        &self,
        peer: SocketAddr,
        verified_peer_identity: Option<&str>,
    ) -> Option<SandboxContext>;
}
