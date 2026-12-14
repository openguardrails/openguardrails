# Agent hooks: Claude Code and Codex CLI

These hooks make a coding agent ask the OpenGuardrails gateway before and after every tool call. The gateway
evaluates the call against your policies and answers in the agent's own hook format.

```
agent hook ──POST native payload──▶ /api/guardrails/hooks/{claude-code|codex} ──▶ native hook response
```

| Decision   | Claude Code `PreToolUse`                                   | Codex `PreToolUse`                                       |
|------------|------------------------------------------------------------|----------------------------------------------------------|
| allow      | `permissionDecision: allow` (only when a rule matched)     | no output (proceed)                                      |
| redact     | `allow` + `updatedInput`                                   | `allow` + `updatedInput`                                 |
| ask        | `permissionDecision: ask` (Claude Code prompts the user)   | approvals queue, waits up to 120s; still pending → `deny` |
| soft_block  | `deny` + `permissionDecisionReason` (the agent adapts)     | `deny` + reason                                          |
| hard_block  | `deny` + reason + `continue: false` (stops the agent)      | `deny` + reason                                          |

`PostToolUse`: redact rewrites the result (Claude Code `updatedToolOutput`); a deny returns `decision: block`
with the reason, and a hard block also adds `continue: false`. `UserPromptSubmit`: any deny or redaction blocks
the prompt with a reason. When no rule matches, the hook answers `{}`, so the agent's own permission settings
still apply. Pass `?allow=explicit` to always answer `allow`, or `?allow=passthrough` to never answer it.

If the gateway is unreachable, the hook fails open. For the script, set `OGR_FAIL_CLOSED=1` to block instead.

## 1. Write a policy

The hooks enforce the same policies as every other way to use OpenGuardrails; the ones that apply to
`tool_call`, `tool_result` (and `mcp_tool_call`, `mcp_tool_result` for MCP tools, `input` for prompts) are
the ones a coding agent meets:

```bash
curl -X POST http://localhost:8080/api/guardrails/policies -H 'content-type: application/json' -d '{
  "name": "agent-actions",
  "apply_to": ["tool_call", "mcp_tool_call"],
  "detect": {"type": "agent_action",
    "allow":      ["Bash(git push --force-with-lease origin feature/*)"],
    "hard_block": ["Write(/etc/**)", "mcp:*.delete_*"],
    "soft_block": ["Bash(git push --force*)"],
    "ask":        ["Bash(curl *)", "WebFetch(*)", "mcp:github.create_*", "mcp:stripe.*"]}
}'
# Everything else runs. `allow` holds exceptions, looked at first; asks (and the built-in
# destructive-action catalog) are answered by Ngila, and without Ngila they are hard-blocked.

curl -X POST http://localhost:8080/api/guardrails/policies -H 'content-type: application/json' -d '{
  "name": "no-secrets-in-tools",
  "apply_to": ["tool_call", "tool_result"],
  "detect": "secrets",
  "action": "redact"
}'
```

`baseline: true` (the default) merges the built-in pack of destructive commands, sensitive paths, credential
files and outbound tools (`GET /api/guardrails/templates/agent-action-baseline`). The `agent_action` detector
says allow, ask or deny by itself, so that policy has no `action`.

## 2. Claude Code

Claude Code supports HTTP hooks, so no script is needed. Merge `claude-code/settings.http.json` into
`~/.claude/settings.json` (user scope) or `.claude/settings.json` (project scope). If the gateway is not on
`localhost:8080`, change the URLs.

If you prefer a command hook, install the script and use `claude-code/settings.command.json` instead:

```bash
mkdir -p ~/.ogr/hooks && cp ogr-hook.sh ~/.ogr/hooks/ && chmod +x ~/.ogr/hooks/ogr-hook.sh
```

Check the setup with `/hooks` in Claude Code, then try a denied command (for example `git push --force`).

## 3. Codex CLI

Codex hooks (`PreToolUse`, `PermissionRequest`, `PostToolUse`, `UserPromptSubmit`) run commands only, so
install the script:

```bash
mkdir -p ~/.ogr/hooks && cp ogr-hook.sh ~/.ogr/hooks/ && chmod +x ~/.ogr/hooks/ogr-hook.sh
cp codex/hooks.json ~/.codex/hooks.json        # or merge codex/config.toml.example into ~/.codex/config.toml
```

Then review and trust the hooks with `/hooks` in the Codex TUI. Codex runs only trusted hooks and re-asks
whenever a hook changes.

Codex limitations and how we handle them:

- Codex `PreToolUse` cannot answer `ask`. The gateway resolves permission checks before
  returning a verdict. For calls requiring manual approval, the default wait is 30 seconds.
  Use **Permissions → Approvals** or the authenticated API from another terminal.
  Set `ID` to the pending ticket ID and use `false` to deny.

  ```bash
  curl -H "Authorization: Bearer $OGR_ADMIN_API_KEY" http://localhost:8080/api/permissions/approvals
  curl -X PUT -H "Authorization: Bearer $OGR_ADMIN_API_KEY" -H 'Content-Type: application/json' \
    "http://localhost:8080/api/permissions/approvals/$ID" -d '{"approve":true}'
  ```

  Each ticket can be used once. Calls that time out are denied.
- Hosted tools such as `WebSearch` do not trigger hooks. Route Codex model traffic through the gateway
  (`model_providers` in `config.toml.example`) so `llm` rules see the conversation.
- Under cloud orchestration a hook error or timeout can let the tool run. For hard guarantees, deploy the
  hooks as managed hooks (`requirements.toml`) and set `OGR_FAIL_CLOSED=1`.

## Script environment

| Variable           | Default                  | Meaning                                                           |
|--------------------|--------------------------|-------------------------------------------------------------------|
| `OGR_URL`          | `http://localhost:8080`  | Gateway base URL                                                  |
| `OGR_API_KEY`      | (unset)                  | Sent as `Authorization: Bearer …`                                 |
| `OGR_HOOK_QUERY`   | (unset)                  | Extra query string, e.g. `allow=passthrough` or `approval=none`   |
| `OGR_FAIL_CLOSED`  | `0`                      | `1` = exit 2 (block) when the gateway is unreachable              |
| `OGR_HOOK_TIMEOUT` | `150`                    | curl max time in seconds                                          |

## Generic integrations (SDKs, other agents)

`POST /api/guardrails/evaluate` takes a surface-neutral body and returns the raw decision:

```bash
curl -X POST http://localhost:8080/api/guardrails/evaluate -H 'content-type: application/json' -d '{
  "surface": "sdk", "phase": "tool_call",
  "tool_name": "Bash", "tool_input": {"command": "git push --force origin main"},
  "session": "s-123", "cwd": "/repo", "approval": "agent"}'
# → {"decision":"soft_block","reason":"Bash matched deny rule `Bash(git push --force*)`","results":[...],"latency_ms":0}
```

`phase` is one of `tool_call`, `tool_result` (with `tool_response`), `input` (with `content` or `messages`) or
`output`. `approval` is one of `agent` (return `ask`), `queue` (create an approval; add `"wait": true` to block
until it is decided) or `none` (no approver, so tools get `soft_block` and LLM phases get `hard_block`).
