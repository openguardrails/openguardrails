//! `ogr launch <agent>`: run a coding agent with its model traffic routed
//! through the gateway, without touching the agent's own config files.

use anyhow::{Result, bail};

use crate::config::GatewayContext;

pub const AGENTS: &[(&str, &str)] = &[
    ("claude", "Claude Code (Anthropic Messages via /anthropic)"),
    ("codex", "OpenAI Codex CLI (Responses API via /openai/v1)"),
    ("opencode", "OpenCode (OpenAI-compatible via /openai/v1)"),
    ("hermes", "Nous Hermes Agent (OpenAI-compatible via /v1)"),
    ("openclaw", "OpenClaw (OpenAI-compatible via /v1)"),
];

pub struct Plan {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Build the command line and environment for `agent`.
pub fn plan(
    agent: &str,
    ctx: &GatewayContext,
    model: Option<&str>,
    extra: &[String],
) -> Result<Plan> {
    let key = ctx
        .virtual_key
        .clone()
        .unwrap_or_else(|| "ogr-no-virtual-key".into());
    let url = &ctx.url;
    let mut env = vec![("OGR_URL".to_string(), url.clone())];
    let mut args = Vec::new();
    let program = match agent {
        "claude" => {
            env.push(("ANTHROPIC_BASE_URL".into(), format!("{url}/anthropic")));
            env.push(("ANTHROPIC_AUTH_TOKEN".into(), key));
            if let Some(m) = model {
                env.push(("ANTHROPIC_MODEL".into(), m.into()));
            }
            "claude"
        }
        "codex" => {
            env.push(("OGR_VIRTUAL_KEY".into(), key));
            for kv in [
                "model_provider=\"ogr\"".to_string(),
                "model_providers.ogr.name=\"OpenGuardrails\"".to_string(),
                format!("model_providers.ogr.base_url=\"{url}/openai/v1\""),
                "model_providers.ogr.env_key=\"OGR_VIRTUAL_KEY\"".to_string(),
                "model_providers.ogr.wire_api=\"responses\"".to_string(),
            ] {
                args.push("-c".into());
                args.push(kv);
            }
            if let Some(m) = model {
                args.push("-m".into());
                args.push(m.into());
            }
            "codex"
        }
        "opencode" | "hermes" | "openclaw" => {
            let base = if agent == "opencode" {
                format!("{url}/openai/v1")
            } else {
                format!("{url}/v1")
            };
            env.push(("OPENAI_BASE_URL".into(), base.clone()));
            env.push(("OPENAI_API_BASE".into(), base));
            env.push(("OPENAI_API_KEY".into(), key));
            if let Some(m) = model {
                env.push(("OPENAI_MODEL".into(), m.into()));
            }
            agent
        }
        other => bail!(
            "unknown agent '{other}' (supported: {})",
            AGENTS
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    args.extend(extra.iter().cloned());
    Ok(Plan {
        program: program.into(),
        args,
        env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_plan_points_at_responses() {
        let ctx = GatewayContext {
            url: "http://h:8080".into(),
            virtual_key: Some("sk-ogr-x".into()),
            management_token: None,
        };
        let p = plan(
            "codex",
            &ctx,
            Some("vllm/qwen"),
            &["exec".into(), "hi".into()],
        )
        .unwrap();
        assert_eq!(p.program, "codex");
        assert!(
            p.args
                .iter()
                .any(|a| a == "model_providers.ogr.base_url=\"http://h:8080/openai/v1\"")
        );
        assert!(p.args.ends_with(&["exec".to_string(), "hi".to_string()]));
        assert!(
            p.env
                .contains(&("OGR_VIRTUAL_KEY".into(), "sk-ogr-x".into()))
        );
    }

    #[test]
    fn claude_plan_uses_anthropic_route() {
        let ctx = GatewayContext {
            url: "http://h:8080".into(),
            ..Default::default()
        };
        let p = plan("claude", &ctx, None, &[]).unwrap();
        assert!(p.env.contains(&(
            "ANTHROPIC_BASE_URL".into(),
            "http://h:8080/anthropic".into()
        )));
    }
}
