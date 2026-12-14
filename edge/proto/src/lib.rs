//! Wire types of `/edge/v1/*`, shared by the agent (`ogr-edge`) and the
//! gateway's control plane (`ogr-edge-control`), plus the rule matching both
//! sides must agree on.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What happens to captured traffic of a domain or an application.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Decrypt; send matching paths to the gateway, the rest to the vendor.
    #[default]
    Gateway,
    /// Relay the original bytes to the vendor, never decrypt.
    Passthrough,
    /// Close the connection.
    Block,
}

/// What to do when traffic cannot be inspected (no CA yet, signing down).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailMode {
    /// Relay uninspected, so AI tools keep working.
    #[default]
    Open,
    Closed,
}

/// Requests whose path matches `path` go to `<gateway><target><path>`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteRule {
    /// Path prefix, matched on segment boundaries (`/v1/messages` matches
    /// `/v1/messages/count_tokens`, not `/v1/messagesx`).
    pub path: String,
    /// Match `path` only, not what is below it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
    /// Gateway path put in front, e.g. `/anthropic`. Unset: API-key requests
    /// go to the vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Gateway provider that serves API-key requests (`x-model-provider`).
    /// Unset: the gateway resolves the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Gateway path for requests that carry the caller's own subscription
    /// token (Claude OAuth, ChatGPT sign-in), which is the upstream credential
    /// and must never be replaced by a gateway key. Unset: straight to the vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_target: Option<String>,
    /// Check the prompt in this request against the guardrails, then send it
    /// to the vendor (a chat web app, which has no gateway route of its own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspect: Option<Inspect>,
}

/// How a prompt is read from, and a refusal written for, an app's own API.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Inspect {
    /// chatgpt.com `backend-api` conversations (web and desktop).
    Chatgpt,
    /// claude.ai chat completions (web and desktop).
    Claude,
    /// Google's Code Assist API (Antigravity, Gemini Code Assist).
    Cloudcode,
    /// Cursor's (and Grok Build's) model calls, answered by the gateway.
    Cursor,
}

/// A prompt a device asks the gateway to check (`/edge/v1/inspect`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptInspect {
    pub app: String,
    pub host: String,
    pub format: Inspect,
    pub content: String,
    /// The vendor's answer rather than the user's prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output: bool,
}

/// What the gateway's output rules ask of answers a chat app gets straight
/// from its vendor (ChatGPT, claude.ai), as the gateway does for its own.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseCheck {
    /// No output rules: answers are not looked at.
    #[default]
    Off,
    /// Only monitoring rules: answers pass at once and are checked after.
    Monitor,
    /// A rule may block: an answer is held until it has been checked.
    Hold,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptVerdict {
    pub allow: bool,
    #[serde(default)]
    pub reason: String,
    /// Redacted prompt to send instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<String>,
}

/// `GET /edge/v1/models`: the models the device's key may use.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowedModels {
    pub models: Vec<AllowedModel>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllowedModel {
    /// Provider-qualified gateway id, `anthropic/claude-sonnet-4-5`.
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Unix seconds, when the provider reports it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub created: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl AllowedModel {
    /// The model's name without its provider.
    pub fn name(&self) -> &str {
        self.id
            .strip_prefix(&self.provider)
            .and_then(|r| r.strip_prefix('/'))
            .unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainRule {
    /// Exact host name, or an IP address for a plain-HTTP endpoint.
    pub host: String,
    #[serde(default = "https_port", skip_serializing_if = "is_https_port")]
    pub port: u16,
    /// False for plain HTTP (a model server on the LAN).
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub tls: bool,
    /// Only these applications are intercepted; empty means all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only_apps: Vec<String>,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub routes: Vec<RouteRule>,
}

fn https_port() -> u16 {
    443
}
fn is_https_port(p: &u16) -> bool {
    *p == 443
}
fn yes() -> bool {
    true
}
fn is_yes(b: &bool) -> bool {
    *b
}

impl DomainRule {
    pub fn route(&self, path: &str) -> Option<&RouteRule> {
        self.routes
            .iter()
            .find(|r| segments_match(&r.path, path, r.exact))
    }
}

/// Prefix match on segment boundaries. A `.`/`..` segment never matches: the
/// receiving server might resolve it to another route.
pub fn path_matches(prefix: &str, path: &str) -> bool {
    segments_match(prefix, path, false)
}

/// `*` in `pattern` stands for one non-empty segment (an id in the path).
/// `exact`: the path has no segments beyond the pattern.
pub fn segments_match(pattern: &str, path: &str, exact: bool) -> bool {
    if path.split('/').any(|s| {
        let s = s.to_ascii_lowercase().replace("%2e", ".");
        s == "." || s == ".."
    }) {
        return false;
    }
    let want: Vec<&str> = pattern.trim_end_matches('/').split('/').collect();
    let got: Vec<&str> = if exact {
        path.split('/').collect()
    } else {
        path.trim_end_matches('/').split('/').collect()
    };
    let len_ok = if exact {
        got.len() == want.len()
    } else {
        got.len() >= want.len()
    };
    len_ok
        && want
            .iter()
            .zip(&got)
            .all(|(w, g)| if *w == "*" { !g.is_empty() } else { w == g })
}

/// Admin-editable settings (`/api/edge/config`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct EdgeSettings {
    /// Fleet kill switch: off means every connection is relayed untouched.
    pub interception: bool,
    pub fail_mode: FailMode,
    pub poll_interval_seconds: u64,
    /// How long an app that rejects our certificate is relayed for that host.
    /// 0 never relays: the app stays broken instead of uninspected.
    pub pin_failure_ttl_seconds: u64,
    pub domains: Vec<DomainRule>,
    /// Whether apps and MCP servers nobody has decided on keep working.
    pub allow_pending: bool,
    /// Put the devices' MCP servers behind the Edge shim: denied ones do not
    /// start, and tool calls pass the guardrails. Rewrites app configurations.
    pub mcp_enforcement: bool,
    /// Per-application override, keyed by app key (`claude-code`, `codex`, …).
    pub apps: BTreeMap<String, Mode>,
}

impl Default for EdgeSettings {
    fn default() -> Self {
        let domain = |host: &str, target: &str, paths: &[&str]| DomainRule {
            host: host.into(),
            port: 443,
            tls: true,
            only_apps: vec![],
            mode: Mode::Gateway,
            routes: paths
                .iter()
                .map(|p| RouteRule {
                    path: (*p).into(),
                    exact: false,
                    target: Some(target.into()),
                    provider: None,
                    subscription_target: (target == "/anthropic").then(|| target.into()),
                    inspect: None,
                })
                .collect(),
        };
        Self {
            interception: true,
            fail_mode: FailMode::Open,
            poll_interval_seconds: 60,
            pin_failure_ttl_seconds: 24 * 3600,
            allow_pending: true,
            mcp_enforcement: false,
            domains: vec![
                domain(
                    "api.anthropic.com",
                    "/anthropic",
                    &["/v1/messages", "/v1/models"],
                ),
                domain(
                    "api.openai.com",
                    "/openai",
                    &[
                        "/v1/chat/completions",
                        "/v1/completions",
                        "/v1/responses",
                        "/v1/embeddings",
                        "/v1/models",
                    ],
                ),
                domain(
                    "generativelanguage.googleapis.com",
                    "/genai",
                    &["/v1beta/models", "/v1/models"],
                ),
                // Codex signed in with ChatGPT. ChatGPT itself (web and desktop)
                // shares the host and is left alone: see `CHAT_APPS`.
                DomainRule {
                    host: "chatgpt.com".into(),
                    port: 443,
                    tls: true,
                    only_apps: vec!["codex-cli".into(), "codex-desktop".into()],
                    mode: Mode::Gateway,
                    routes: ["/backend-api/codex/responses", "/backend-api/codex/models"]
                        .into_iter()
                        .map(|p| RouteRule {
                            path: p.into(),
                            exact: true,
                            target: None,
                            provider: None,
                            subscription_target: Some("/chatgpt_passthrough".into()),
                            inspect: None,
                        })
                        .collect(),
                },
                // Antigravity (desktop and CLI) signed in with Google.
                code_assist("cloudcode-pa.googleapis.com"),
                code_assist("daily-cloudcode-pa.googleapis.com"),
                // Cursor's model picker lists the gateway's models; its
                // other calls cannot be checked, but approving or denying
                // the app still applies.
                DomainRule {
                    routes: checked(Inspect::Cursor, CURSOR_PICKER).collect(),
                    ..governed("api2.cursor.sh")
                },
                governed("api3.cursor.sh"),
            ]
            .into_iter()
            .chain(CURSOR_AGENT_HOSTS.iter().map(|h| cursor_agent(h)))
            .collect(),
            apps: BTreeMap::new(),
        }
    }
}

/// Rules an administrator can add to check prompts typed into ChatGPT and
/// Claude (web, and the desktop apps). Not on by default: these sites sit
/// behind Cloudflare, which challenges a browser whose connection, as Edge
/// re-makes it, does not look like that browser's own; the page then never
/// loads. The chatgpt.com one replaces the default rule for that host.
pub fn chat_apps() -> Vec<DomainRule> {
    let mut chatgpt = EdgeSettings::default()
        .domain("chatgpt.com")
        .cloned()
        .expect("default chatgpt.com rule");
    chatgpt.only_apps.clear();
    chatgpt.routes.extend(checked(
        Inspect::Chatgpt,
        &[
            "/backend-api/conversation",
            "/backend-api/f/conversation",
            // Signed out: the web, and the mobile web's form-encoded state.
            "/backend-anon/conversation",
            "/backend-anon/f/conversation",
            "/unauth-mweb/conversation/updates",
        ],
    ));
    vec![
        chatgpt,
        DomainRule {
            routes: checked(
                Inspect::Claude,
                &[
                    "/api/organizations/*/chat_conversations/*/completion",
                    "/api/organizations/*/chat_conversations/*/retry_completion",
                    // Claude Desktop's Chat in gateway mode: Edge keeps these
                    // conversations, so their view, title and sidebar name
                    // come from it.
                    "/api/organizations/*/chat_conversations/*/title",
                    "/api/organizations/*/chat_conversations/*",
                    "/api/organizations/*/chat_conversations",
                    "/api/organizations/*/chat_conversations_v2",
                ],
            )
            .collect(),
            ..governed("claude.ai")
        },
    ]
}

/// Exact paths whose prompt is checked before it goes to the vendor.
fn checked(format: Inspect, paths: &'static [&'static str]) -> impl Iterator<Item = RouteRule> {
    paths.iter().map(move |p| RouteRule {
        path: (*p).into(),
        exact: true,
        target: None,
        provider: None,
        subscription_target: None,
        inspect: Some(format),
    })
}

/// Where Cursor (and Grok Build) run the agent's model calls.
pub const CURSOR_AGENT_HOSTS: &[&str] = &[
    "api5.cursor.sh",
    "agent.api5.cursor.sh",
    "agentn.api5.cursor.sh",
    "agent.us.api5.cursor.sh",
    "agentn.us.api5.cursor.sh",
    "agent.global.api5.cursor.sh",
    "agentn.global.api5.cursor.sh",
];

/// Where Cursor's model picker gets its list and default model.
pub const CURSOR_PICKER: &[&str] = &[
    "/aiserver.v1.AiService/AvailableModels",
    "/aiserver.v1.AiService/GetDefaultModel",
    "/aiserver.v1.AiService/GetDefaultModelNudgeData",
];

/// The agent loop runs in Cursor; each model call it makes is answered by
/// the gateway. Its other calls go to Cursor unchanged.
fn cursor_agent(host: &str) -> DomainRule {
    DomainRule {
        routes: checked(
            Inspect::Cursor,
            &["/aiserver.v1.InferenceService/RunInference"],
        )
        .collect(),
        ..governed(host)
    }
}

fn code_assist(host: &str) -> DomainRule {
    DomainRule {
        routes: checked(
            Inspect::Cloudcode,
            &[
                "/v1internal:streamGenerateContent",
                "/v1internal:generateContent",
                // Antigravity Desktop's picker and token counts, which the
                // gateway serves in gateway mode.
                "/v1internal:fetchAvailableModels",
                "/v1internal:countTokens",
            ],
        )
        .collect(),
        ..governed(host)
    }
}

/// A host approvals apply to, relayed as it is.
fn governed(host: &str) -> DomainRule {
    DomainRule {
        host: host.into(),
        port: 443,
        tls: true,
        only_apps: vec![],
        mode: Mode::Gateway,
        routes: vec![],
    }
}

impl EdgeSettings {
    /// The TLS rule for a host on the standard port.
    pub fn domain(&self, host: &str) -> Option<&DomainRule> {
        self.rule(host, 443, true)
    }

    pub fn rule(&self, host: &str, port: u16, tls: bool) -> Option<&DomainRule> {
        let host = host.trim_end_matches('.');
        self.domains
            .iter()
            .find(|d| d.port == port && d.tls == tls && d.host.eq_ignore_ascii_case(host))
    }

    /// Whether some rule wants TLS (or plain HTTP) on this port.
    pub fn watches(&self, port: u16, tls: bool) -> bool {
        self.domains.iter().any(|d| d.port == port && d.tls == tls)
    }

    /// Parse settings an administrator sent. Agents ignore fields they do not
    /// know (the gateway may be newer); here one is a typo.
    pub fn parse_strict(v: serde_json::Value) -> Result<Self, String> {
        let parsed: Self = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        unknown("setting", &v, SETTINGS)?;
        for d in v["domains"].as_array().into_iter().flatten() {
            unknown("domain field", d, DOMAIN)?;
            for r in d["routes"].as_array().into_iter().flatten() {
                unknown("route field", r, ROUTE)?;
            }
        }
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.poll_interval_seconds < 5 {
            return Err("poll_interval_seconds must be at least 5".into());
        }
        let mut seen = std::collections::HashSet::new();
        for d in &self.domains {
            // Certificates are only signed for names; an IP needs plain HTTP.
            let ip = d.host.parse::<std::net::IpAddr>().is_ok();
            if !(valid_host(&d.host) || (ip && !d.tls)) {
                return Err(format!("invalid host '{}'", d.host));
            }
            if d.port == 0 {
                return Err(format!("{}: invalid port", d.host));
            }
            if !seen.insert((d.host.to_ascii_lowercase(), d.port)) {
                return Err(format!("duplicate host '{}'", d.host));
            }
            for r in &d.routes {
                for (p, wild) in [
                    (Some(&r.path), true),
                    (r.target.as_ref(), false),
                    (r.subscription_target.as_ref(), false),
                ]
                .into_iter()
                .filter_map(|(p, w)| p.map(|p| (p, w)))
                {
                    // `*` only as a whole segment of a matched path.
                    let star_ok = if wild {
                        p.split('/').all(|s| s == "*" || !s.contains('*'))
                    } else {
                        !p.contains('*')
                    };
                    let ok = p.starts_with('/')
                        && star_ok
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"/-_.:*".contains(&b))
                        && segments_match(p, &p.replace('*', "x"), false);
                    if !ok {
                        return Err(format!("{}: invalid path '{p}'", d.host));
                    }
                }
                let name_ok = |p: &String| {
                    !p.is_empty()
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                };
                if !r.provider.as_ref().is_none_or(name_ok) {
                    return Err(format!("{}: invalid provider", d.host));
                }
            }
        }
        Ok(())
    }
}

const SETTINGS: &[&str] = &[
    "interception",
    "fail_mode",
    "poll_interval_seconds",
    "pin_failure_ttl_seconds",
    "allow_pending",
    "mcp_enforcement",
    "domains",
    "apps",
];
const DOMAIN: &[&str] = &["host", "port", "tls", "only_apps", "mode", "routes"];
const ROUTE: &[&str] = &[
    "path",
    "exact",
    "target",
    "provider",
    "subscription_target",
    "inspect",
];

fn unknown(what: &str, v: &serde_json::Value, known: &[&str]) -> Result<(), String> {
    match v
        .as_object()
        .and_then(|o| o.keys().find(|k| !known.contains(&k.as_str())))
    {
        Some(k) => Err(format!("unknown {what} '{k}'")),
        None => Ok(()),
    }
}

/// A DNS name with at least two labels; no wildcards, no IP literals.
pub fn valid_host(h: &str) -> bool {
    let labels: Vec<&str> = h.split('.').collect();
    h.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && labels
            .last()
            .is_some_and(|l| l.bytes().any(|b| b.is_ascii_alphabetic()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub token: String,
    pub hostname: String,
    pub platform: String,
    pub arch: String,
    pub agent_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub device_id: String,
    /// Shown once; the gateway stores only its hash.
    pub device_token: String,
}

/// `GET /edge/v1/config`: everything a device needs to enforce policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentConfig {
    pub settings: EdgeSettings,
    /// Absent until an administrator generates the CA.
    pub ca_pem: Option<String>,
    /// Virtual key requests from this device are attributed to.
    pub virtual_key: Option<String>,
    #[serde(default)]
    pub approvals: Approvals,
    #[serde(default)]
    pub responses: ResponseCheck,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    #[default]
    Pending,
    Approved,
    Denied,
}

/// Decisions by app key and by MCP server key; an absent key is pending.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Approvals {
    #[serde(default)]
    pub apps: BTreeMap<String, Approval>,
    #[serde(default)]
    pub mcp: BTreeMap<String, Approval>,
}

impl Approvals {
    /// Whether an item with this decision may be used.
    pub fn permits(status: Option<&Approval>, allow_pending: bool) -> bool {
        match status.copied().unwrap_or_default() {
            Approval::Approved => true,
            Approval::Denied => false,
            Approval::Pending => allow_pending,
        }
    }
}

/// What a device found installed and configured (`POST /edge/v1/inventory`).
/// Replaces the device's previous report.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Inventory {
    #[serde(default)]
    pub os_version: String,
    #[serde(default)]
    pub hardware_id: String,
    pub apps: Vec<InstalledApp>,
    pub mcp_servers: Vec<McpServer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstalledApp {
    pub key: String,
    #[serde(default)]
    pub version: String,
}

/// One MCP registration in one app. `key` names what it connects to, so
/// renaming a registration does not change its decision. Never carries
/// environment values or credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct McpServer {
    pub key: String,
    /// Name in the app's configuration.
    pub name: String,
    pub app: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    /// Tool names seen when the server last listed them.
    #[serde(default)]
    pub tools: Vec<String>,
}

/// `POST /edge/v1/mcp/inspect`: one side of a tool call on a device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpInspect {
    pub server: String,
    pub server_key: String,
    pub app: String,
    pub tool: String,
    /// Arguments as the app sent them (both phases).
    #[serde(default)]
    pub arguments: serde_json::Value,
    /// Set once the tool has answered.
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    /// Same for the two phases of a call.
    pub call_id: String,
    #[serde(default)]
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpVerdict {
    pub allow: bool,
    #[serde(default)]
    pub reason: String,
    /// Replacement for the arguments or the result (redaction).
    #[serde(default)]
    pub replace: Option<serde_json::Value>,
}

/// Limits on a report, so one device cannot fill the gateway's tables.
pub const MAX_INVENTORY: usize = 500;

/// Keys as they may appear in inventory and approvals.
pub fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 200 && k.chars().all(|c| !c.is_control())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignRequest {
    pub host: String,
    /// The device's leaf public key (SubjectPublicKeyInfo PEM).
    pub public_key_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignResponse {
    pub cert_pem: String,
    /// Unix seconds.
    pub not_after: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_on_segments_and_reject_dots() {
        assert!(path_matches("/v1/messages", "/v1/messages"));
        assert!(path_matches("/v1/messages", "/v1/messages/count_tokens"));
        assert!(!path_matches("/v1/messages", "/v1/messagesx"));
        assert!(!path_matches("/v1/models", "/v1/models/../../api/config"));
        assert!(!path_matches("/v1/models", "/v1/models/%2e%2E/x"));
    }

    #[test]
    fn chat_app_rules() {
        let s = EdgeSettings::default();
        // ChatGPT and Claude themselves are not intercepted by default.
        assert_eq!(
            s.domain("chatgpt.com").unwrap().only_apps,
            ["codex-cli", "codex-desktop"]
        );
        assert!(s.domain("claude.ai").is_none());
        let mut s = EdgeSettings::default();
        s.domains.retain(|d| d.host != "chatgpt.com");
        s.domains.extend(chat_apps());
        assert!(s.validate().is_ok());
        let route = |h: &str, p: &str| s.domain(h).and_then(|d| d.route(p)).cloned();
        let claude = "/api/organizations/0f1e/chat_conversations/9a8b/completion";
        assert_eq!(
            route("claude.ai", claude).unwrap().inspect,
            Some(Inspect::Claude)
        );
        // Ids are one segment each; anything else under the path is not checked.
        assert!(route("claude.ai", "/api/organizations/x/projects/y").is_none());
        // A conversation itself, for Claude Desktop's gateway chats.
        assert!(route("claude.ai", "/api/organizations/x/chat_conversations/y").is_some());
        assert!(route("claude.ai", &format!("{claude}/x")).is_none());
        assert!(
            route(
                "claude.ai",
                "/api/organizations//chat_conversations/y/completion"
            )
            .is_none()
        );
        for p in [
            "/backend-api/f/conversation",
            "/backend-anon/f/conversation",
            "/unauth-mweb/conversation/updates",
        ] {
            assert_eq!(
                route("chatgpt.com", p).unwrap().inspect,
                Some(Inspect::Chatgpt)
            );
        }
        // Codex through the gateway is unchanged, and on the same host.
        let codex = route("chatgpt.com", "/backend-api/codex/responses").unwrap();
        assert_eq!(
            codex.subscription_target.as_deref(),
            Some("/chatgpt_passthrough")
        );
        assert!(s.domain("chatgpt.com").unwrap().only_apps.is_empty());
    }

    #[test]
    fn code_assist_and_cursor_by_default() {
        let s = EdgeSettings::default();
        let r = s
            .domain("cloudcode-pa.googleapis.com")
            .and_then(|d| d.route("/v1internal:streamGenerateContent"))
            .unwrap();
        assert_eq!(r.inspect, Some(Inspect::Cloudcode));
        for p in [
            "/v1internal:fetchAvailableModels",
            "/v1internal:countTokens",
        ] {
            assert!(
                s.domain("daily-cloudcode-pa.googleapis.com")
                    .unwrap()
                    .route(p)
                    .is_some()
            );
        }
        assert!(s.domain("api3.cursor.sh").unwrap().routes.is_empty());
        let api2 = s.domain("api2.cursor.sh").unwrap();
        for p in CURSOR_PICKER {
            assert_eq!(api2.route(p).unwrap().inspect, Some(Inspect::Cursor));
        }
        assert!(api2.route("/aiserver.v1.AiService/StreamCpp").is_none());
        for h in CURSOR_AGENT_HOSTS {
            let r = s
                .domain(h)
                .and_then(|d| d.route("/aiserver.v1.InferenceService/RunInference"))
                .unwrap();
            assert_eq!(r.inspect, Some(Inspect::Cursor));
            assert!(
                s.domain(h)
                    .unwrap()
                    .route("/agent.v1.AgentService/WarmUp")
                    .is_none()
            );
        }
    }

    #[test]
    fn wildcards_only_as_whole_segments_of_a_path() {
        let mut s = EdgeSettings::default();
        let r = &mut s.domains[0].routes[0];
        r.path = "/v1/*/x".into();
        assert!(s.validate().is_ok());
        for bad in ["/v1/a*/x", "/v1/**"] {
            s.domains[0].routes[0].path = bad.into();
            assert!(s.validate().is_err(), "{bad}");
        }
        s.domains[0].routes[0].path = "/v1/messages".into();
        s.domains[0].routes[0].target = Some("/*".into());
        assert!(s.validate().is_err());
        assert!(segments_match("/a/*", "/a/b/c", false));
        assert!(!segments_match("/a/*", "/a/b/c", true));
        assert!(segments_match("/a/*", "/a/b", true));
    }

    #[test]
    fn defaults_are_valid_and_round_trip() {
        let s = EdgeSettings::default();
        s.validate().unwrap();
        let v = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<EdgeSettings>(&v).unwrap(), s);
        assert!(s.domain("API.Anthropic.com.").is_some());
        assert!(s.domain("evil.com").is_none());
    }

    /// An older agent keeps working with a newer gateway; a typo by an
    /// administrator is refused; every real field is accepted.
    #[test]
    fn unknown_fields() {
        let mut s = EdgeSettings::default();
        s.domains[0].only_apps = vec!["x".into()];
        s.domains[0].port = 8443;
        s.domains[0].tls = false;
        s.domains[0].routes[0].exact = true;
        s.domains[0].routes[0].provider = Some("p".into());
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(EdgeSettings::parse_strict(v.clone()).unwrap(), s);
        for path in ["", "/domains/0", "/domains/0/routes/0"] {
            let mut v = v.clone();
            v.pointer_mut(path).unwrap()["from_the_future"] = serde_json::json!(1);
            assert_eq!(
                serde_json::from_value::<EdgeSettings>(v.clone()).unwrap(),
                s
            );
            assert!(EdgeSettings::parse_strict(v).is_err(), "{path}");
        }
    }

    #[test]
    fn validation() {
        for bad in ["localhost", "*.openai.com", "1.2.3.4", "a..b", "-a.com"] {
            assert!(!valid_host(bad), "{bad}");
        }
        let mut s = EdgeSettings::default();
        s.domains[0].routes[0].target = Some("/a?b".into());
        assert!(s.validate().is_err());
        let mut s = EdgeSettings::default();
        s.domains.push(s.domains[0].clone());
        assert!(s.validate().is_err());
        let mut s = EdgeSettings::default();
        s.domains[0].host = "10.9.0.1".into();
        assert!(s.validate().is_err());
        s.domains[0].tls = false;
        s.domains[0].port = 8000;
        s.validate().unwrap();
        assert!(s.rule("10.9.0.1", 8000, false).is_some());
        assert!(s.rule("10.9.0.1", 8000, true).is_none());
    }
}
