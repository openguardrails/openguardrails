//! CEL routing: decides whether a rule applies, from request identity and
//! target-specific metadata. LLM rules can also read `signals` (the System-1
//! answers the governance signals stage got, which asks the signals these
//! conditions mention) and the content facts of the gateway (`ogr_core::facts`)
//! (`input_tokens`, `turns`, `has_image`, `has_audio`, `has_tools`,
//! `in_tool_loop`, `language`, `last_user_text`, the conversation facts),
//! computed only when a rule reads them, and call the text functions of
//! `ogr_signals::cel` (`bm25`, `ngram`, `keyword_count`, `keyword_density`,
//! `stems`).
//!
//! Variables per target (target-specific variables are isolated):
//! - all: `headers`, `virtual_key` (id), `virtual_key_name`, `team`, `team_name`,
//!   `customer`, `customer_name`, `user`
//! - `llm`: `model`, `provider`, `params`, `signals`, content facts
//! - `mcp`: `mcp_client`, `mcp_tool`, `mcp_arguments`
//! - `agent_tool`: `tool_name`, `tool_input`, `agent`, `session`, `cwd`, `surface`

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::config::Target;

/// Compiled CEL expression.
pub struct CelProgram {
    source: String,
    program: cel::Program,
    /// Text functions the expression calls, compiled with it.
    lexicon: Option<std::sync::Arc<ogr_signals::cel::Lexicon>>,
}

impl std::fmt::Debug for CelProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CelProgram({})", self.source)
    }
}

impl CelProgram {
    pub fn compile(source: &str) -> Result<Self, String> {
        let src = if source.trim().is_empty() {
            "true"
        } else {
            source
        };
        let program = cel::Program::compile(src).map_err(|e| format!("invalid CEL: {e}"))?;
        Ok(Self {
            source: src.to_string(),
            lexicon: ogr_signals::cel::Lexicon::compile(&program),
            program,
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluate to a boolean. Non-boolean results and evaluation errors
    /// (e.g. referencing a variable another target owns) are errors.
    pub fn matches(&self, vars: &CelVars) -> Result<bool, String> {
        if self.source == "true" {
            return Ok(true);
        }
        let mut ctx = cel::Context::default();
        for (k, v) in &vars.0 {
            ctx.add_variable(k.as_str(), v.clone())
                .map_err(|e| format!("binding {k}: {e}"))?;
        }
        if let Some(l) = &self.lexicon {
            l.register(&mut ctx);
        }
        match self.program.execute(&ctx) {
            Ok(cel::Value::Bool(b)) => Ok(b),
            Ok(other) => Err(format!("CEL expression returned {other:?}, not a bool")),
            Err(e) => Err(format!("CEL evaluation failed: {e}")),
        }
    }
}

/// Identity fields shared by every target.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub headers: HashMap<String, String>,
    pub virtual_key: Option<String>,
    pub team: Option<String>,
    pub customer: Option<String>,
    pub user: Option<String>,
    pub virtual_key_name: Option<String>,
    pub team_name: Option<String>,
    pub customer_name: Option<String>,
}

/// Variables bound for one evaluation.
#[derive(Debug, Clone, Default)]
pub struct CelVars(pub Map<String, Value>);

impl CelVars {
    fn base(id: &Identity) -> Self {
        let mut m = Map::new();
        m.insert("headers".into(), json!(id.headers));
        m.insert(
            "virtual_key".into(),
            json!(id.virtual_key.clone().unwrap_or_default()),
        );
        m.insert("team".into(), json!(id.team.clone().unwrap_or_default()));
        m.insert(
            "customer".into(),
            json!(id.customer.clone().unwrap_or_default()),
        );
        m.insert("user".into(), json!(id.user.clone().unwrap_or_default()));
        m.insert(
            "virtual_key_name".into(),
            json!(id.virtual_key_name.clone().unwrap_or_default()),
        );
        m.insert(
            "team_name".into(),
            json!(id.team_name.clone().unwrap_or_default()),
        );
        m.insert(
            "customer_name".into(),
            json!(id.customer_name.clone().unwrap_or_default()),
        );
        Self(m)
    }

    pub fn llm(id: &Identity, provider: &str, model: &str, params: &Map<String, Value>) -> Self {
        let mut v = Self::base(id);
        v.0.insert("provider".into(), json!(provider));
        v.0.insert("model".into(), json!(model));
        v.0.insert("params".into(), Value::Object(params.clone()));
        v
    }

    pub fn mcp(id: &Identity, client: &str, tool: &str, arguments: &Value) -> Self {
        let mut v = Self::base(id);
        v.0.insert("mcp_client".into(), json!(client));
        v.0.insert("mcp_tool".into(), json!(tool));
        v.0.insert("mcp_arguments".into(), object_or_empty(arguments));
        v
    }

    pub fn agent_tool(id: &Identity, call: &AgentCallMeta) -> Self {
        let mut v = Self::base(id);
        v.0.insert("tool_name".into(), json!(call.tool_name));
        v.0.insert("tool_input".into(), object_or_empty(&call.tool_input));
        v.0.insert("agent".into(), json!(call.agent));
        v.0.insert("session".into(), json!(call.session));
        v.0.insert("cwd".into(), json!(call.cwd));
        v.0.insert("surface".into(), json!(call.surface));
        v
    }

    pub fn target_hint(&self) -> Target {
        if self.0.contains_key("mcp_tool") {
            Target::Mcp
        } else if self.0.contains_key("tool_name") {
            Target::AgentTool
        } else {
            Target::Llm
        }
    }
}

fn object_or_empty(v: &Value) -> Value {
    match v {
        Value::Object(_) => v.clone(),
        _ => Value::Object(Map::new()),
    }
}

/// Metadata of an agent tool call (hooks / SDK).
#[derive(Debug, Clone, Default)]
pub struct AgentCallMeta {
    pub surface: String,
    pub agent: String,
    pub session: String,
    pub cwd: String,
    pub tool_name: String,
    pub tool_input: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> Identity {
        Identity {
            headers: HashMap::from([("x-environment".into(), "production".into())]),
            team: Some("team-platform".into()),
            ..Default::default()
        }
    }

    #[test]
    fn bifrost_examples() {
        let params = Map::from_iter([("temperature".to_string(), json!(0.2))]);
        let llm = CelVars::llm(&id(), "openai", "gpt-4o-mini", &params);
        let ok = |e: &str, v: &CelVars| CelProgram::compile(e).unwrap().matches(v).unwrap();
        assert!(ok("true", &llm));
        assert!(ok(r#"model.startsWith("gpt-4")"#, &llm));
        assert!(ok(
            r#"provider == "openai" && ("x-environment" in headers) && headers["x-environment"] == "production""#,
            &llm
        ));
        assert!(ok(r#"team == "team-platform""#, &llm));
        assert!(ok("params.temperature < 0.5", &llm));
        assert!(!ok(r#"user == "bob""#, &llm));

        let mcp = CelVars::mcp(
            &id(),
            "github",
            "create_issue",
            &json!({"amount": 1500, "title": "x"}),
        );
        assert!(ok(
            r#"mcp_client == "github" && mcp_tool == "create_issue""#,
            &mcp
        ));
        assert!(ok(
            r#"("amount" in mcp_arguments) && mcp_arguments["amount"] > 1000"#,
            &mcp
        ));
        // Target isolation: an MCP rule cannot reference `model`.
        assert!(
            CelProgram::compile(r#"model == "x""#)
                .unwrap()
                .matches(&mcp)
                .is_err()
        );
    }

    #[test]
    fn agent_tool_vars() {
        let call = AgentCallMeta {
            surface: "claude-code".into(),
            agent: "claude-code".into(),
            session: "s1".into(),
            cwd: "/repo".into(),
            tool_name: "Bash".into(),
            tool_input: json!({"command": "git push --force"}),
        };
        let v = CelVars::agent_tool(&id(), &call);
        let p = CelProgram::compile(
            r#"tool_name == "Bash" && tool_input.command.contains("push") && cwd.startsWith("/repo") && session == "s1""#,
        )
        .unwrap();
        assert!(p.matches(&v).unwrap());
        assert_eq!(v.target_hint(), Target::AgentTool);
        assert!(CelProgram::compile("(((").is_err());
    }
}

#[cfg(test)]
mod name_var_tests {
    use super::*;

    #[test]
    fn text_functions() {
        let mut v = CelVars::base(&Identity::default());
        v.0.insert(
            "last_user_text".into(),
            json!("Please refund my invoice, refund now"),
        );
        let ok = |e: &str| CelProgram::compile(e).unwrap().matches(&v).unwrap();
        assert!(ok(
            r#"bm25(last_user_text, ["refund", "weather"], 0.1) == ["refund"]"#
        ));
        assert!(ok(r#"keyword_count(last_user_text, ["refund"]) == 2"#));
        assert!(ok(r#""invoic" in stems(last_user_text)"#));
        assert!(!ok(r#"ngram(last_user_text, ["weather"], 0.5).size() > 0"#));
        // Keywords that are not literals compile on the call.
        assert!(ok(
            r#"keyword_density(last_user_text, [team + "refund"]) > 0.0"#
        ));
    }

    #[test]
    fn virtual_key_name_is_bound() {
        let id = Identity {
            virtual_key: Some("a2849f04".into()),
            virtual_key_name: Some("voicego".into()),
            ..Default::default()
        };
        let v = CelVars::base(&id);
        assert_eq!(v.0["virtual_key_name"], json!("voicego"));
        assert_eq!(v.0["virtual_key"], json!("a2849f04"));
    }
}
