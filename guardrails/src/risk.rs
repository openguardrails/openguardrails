//! Community signatures and optional verified additions share the same
//! matcher. The signer and transport live outside the standalone engine.
use crate::providers::{ToolCallRef, catalog::Severity};
use arc_swap::ArcSwap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    sync::{Arc, LazyLock},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentType {
    #[default]
    All,
    Coding,
    Personal,
    Service,
    Cowork,
    Workflow,
}

impl AgentType {
    pub fn shell_pack(self, id: &str) -> bool {
        match self {
            Self::All | Self::Coding => true,
            Self::Personal => matches!(
                id,
                "credentials"
                    | "core.filesystem"
                    | "remote.exec.pipeline"
                    | "remote.exec.command"
                    | "inline.scripts"
            ),
            Self::Workflow => matches!(
                id,
                "database"
                    | "kubernetes"
                    | "containers"
                    | "infrastructure"
                    | "cloud.providers"
                    | "packages"
                    | "network.outbound"
                    | "credentials"
            ),
            Self::Service | Self::Cowork => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Surface {
    Shell,
    Mcp,
    Browser,
    Data,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub version: u64,
    packs: Vec<Pack>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pack {
    pack_id: String,
    version: u64,
    surface: Surface,
    #[serde(default)]
    agent_types: Vec<AgentType>,
    #[serde(default)]
    prefilter: Vec<String>,
    #[serde(default)]
    safe_exceptions: Vec<String>,
    risk_rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: String,
    severity: Severity,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    pointer: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
}

struct Signature {
    id: String,
    severity: Severity,
    tool: Option<Regex>,
    pointer: Option<String>,
    pattern: Option<Regex>,
}
struct CompiledPack {
    surface: Surface,
    agents: Vec<AgentType>,
    keywords: Vec<String>,
    exceptions: Vec<Regex>,
    rules: Vec<Signature>,
}
#[derive(Default)]
pub struct Snapshot {
    version: u64,
    packs: Vec<CompiledPack>,
}

impl Bundle {
    pub fn compile(self) -> Result<Snapshot, String> {
        if self.version == 0 || self.packs.is_empty() {
            return Err("empty or unversioned risk bundle".into());
        }
        let mut ids = HashSet::new();
        let mut packs = Vec::new();
        let re = |s: String| {
            regex::RegexBuilder::new(&s)
                .size_limit(256 * 1024)
                .build()
                .map_err(|e| e.to_string())
        };
        for p in self.packs {
            if p.version == 0
                || p.pack_id.is_empty()
                || !ids.insert(p.pack_id.clone())
                || p.risk_rules.is_empty()
            {
                return Err("invalid or duplicate risk pack".into());
            }
            let mut rules = Vec::new();
            for rule in p.risk_rules {
                let id = format!("{}.{}", p.pack_id, rule.id);
                if rule.id.is_empty()
                    || !ids.insert(id.clone())
                    || (rule.tool.is_none() && rule.pattern.is_none())
                    || rule
                        .pointer
                        .as_ref()
                        .is_some_and(|s| !s.starts_with('/') || rule.pattern.is_none())
                {
                    return Err(format!("invalid risk signature {id}"));
                }
                rules.push(Signature {
                    id,
                    severity: rule.severity,
                    tool: rule.tool.map(re).transpose()?,
                    pointer: rule.pointer,
                    pattern: rule.pattern.map(re).transpose()?,
                });
            }
            packs.push(CompiledPack {
                surface: p.surface,
                agents: p.agent_types,
                keywords: p.prefilter.iter().map(|s| s.to_ascii_lowercase()).collect(),
                exceptions: p
                    .safe_exceptions
                    .into_iter()
                    .map(re)
                    .collect::<Result<_, _>>()?,
                rules,
            });
        }
        Ok(Snapshot {
            version: self.version,
            packs,
        })
    }
}

static COMMUNITY: LazyLock<Snapshot> = LazyLock::new(|| {
    serde_json::from_str::<Bundle>(include_str!("risk.json"))
        .expect("community risk bundle")
        .compile()
        .expect("community risk rules")
});

#[derive(Default)]
pub struct RiskDb(ArcSwap<Snapshot>);
impl RiskDb {
    pub fn version(&self) -> u64 {
        self.0.load().version
    }
    pub fn install(&self, next: Snapshot) -> bool {
        let mut current = self.0.load_full();
        let new = Arc::new(next);
        loop {
            if current.version >= new.version {
                return false;
            }
            let prev = self.0.compare_and_swap(&current, new.clone());
            if Arc::ptr_eq(&prev, &current) {
                return true;
            }
            current = Arc::clone(&prev);
        }
    }

    pub fn check(
        &self,
        agent: AgentType,
        call: &ToolCallRef,
        shell: Option<&str>,
    ) -> Option<(Severity, String)> {
        let snapshot = self.0.load();
        let extra = &snapshot.packs;
        let args = call.input.to_string();
        let lower =
            format!("{} {} {}", call.name, args, shell.unwrap_or_default()).to_ascii_lowercase();
        let mut best: Option<&Signature> = None;
        for pack in COMMUNITY.packs.iter().chain(extra) {
            if agent != AgentType::All && !pack.agents.is_empty() && !pack.agents.contains(&agent) {
                continue;
            }
            if !pack.keywords.is_empty() && !pack.keywords.iter().any(|k| lower.contains(k)) {
                continue;
            }
            let text = match pack.surface {
                Surface::Shell => match shell {
                    Some(s) => s,
                    None => continue,
                },
                // API and browser packs can also describe client-side tools.
                Surface::Mcp | Surface::Browser if shell.is_some() => continue,
                Surface::Mcp | Surface::Browser | Surface::Data => &args,
            };
            if pack.exceptions.iter().any(|r| r.is_match(text)) {
                continue;
            }
            for rule in &pack.rules {
                if rule.tool.as_ref().is_some_and(|t| !t.is_match(&call.name)) {
                    continue;
                }
                if let Some(pattern) = &rule.pattern {
                    let owned;
                    let value = match &rule.pointer {
                        Some(path) => match call.input.pointer(path) {
                            Some(Value::String(s)) => s.as_str(),
                            Some(v) => {
                                owned = v.to_string();
                                &owned
                            }
                            None => continue,
                        },
                        None => text,
                    };
                    if !pattern.is_match(value) {
                        continue;
                    }
                }
                if best.is_none_or(|r| rule.severity > r.severity) {
                    best = Some(rule)
                }
            }
        }
        best.map(|r| (r.severity, r.id.clone()))
    }
}
