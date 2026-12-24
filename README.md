# OpenGuardrails

**Open-source guardrails that keep humans in control of AI agents.**

**Write a policy once. Enforce it across your agents, tools, and workflows.**

[Documentation](https://openguardrails.com/docs/) · [Quickstart](https://openguardrails.com/docs/quickstart/) · [API reference](https://openguardrails.com/docs/api/) · [Roadmap](ROADMAP.md)

Agents rarely set out to do damage. They finish the task and go one step too far.

| Step | What you get |
| --- | --- |
| **Test** · [Coming next](ROADMAP.md#test-your-agent) | See how your own agent goes too far, in an isolated environment, before it happens on real work. |
| **Observe** | See what your agent does and which policies it trips. Start guardrails in `detect_only` to record without blocking. |
| **Enforce** | Block the call and tell the agent why, redact the content, or hold a tool call until a person approves it once. |

## One policy, every path

A support agent can issue refunds through a built-in tool or an MCP server. Set a
$500 limit in [one policy](#a-policy) and apply it to both paths. When a refund
exceeds the limit, the agent gets an explanation and can continue helping the customer.

![The no-big-refunds policy applies to both LLM and MCP tool calls alongside redaction and injection policies](docs/screenshots/guardrails.png)

*All console screenshots use sample data.*

| Control | What you can do |
| --- | --- |
| [Guardrails](https://openguardrails.com/docs/policies/) | Redact secrets before they reach a model and check prompts, responses and tool results for unsafe content. |
| [Permissions](https://openguardrails.com/docs/permissions/) | Allow, deny or require one-time approval for tool calls from any connected agent. Set separate rules for agent proposals and MCP execution. |
| [Sandboxes](https://openguardrails.com/docs/sandboxes/) · Experimental | Limit resources and execution time for commands in local microVMs or Kubernetes with Kata. |
| [Edge](https://openguardrails.com/docs/edge/) | Control which AI apps and MCP servers can connect on enrolled devices and route selected traffic through the gateway. |
| [Gateway](#the-gateways) | Put the same policies in front of model providers, MCP servers and other agents. |

### Explore the console

<details>
<summary><strong>Permissions</strong> · Review a $420 refund and a package release</summary>

A separate permission rule requires approval above $250. The $420 refund is within
the $500 limit, but a reviewer must approve the call before it runs.

![One-time approval and denial options for an MCP refund and a Claude Code package release](docs/screenshots/permissions-approvals.png)

</details>

<details>
<summary><strong>Gateway</strong> · Compare traffic and cost across model providers</summary>

![Model catalog showing models, request counts and costs by provider over 24 hours](docs/screenshots/model-catalog.png)

</details>

<details>
<summary><strong>Sandboxes</strong> · Monitor local microVMs and Kubernetes workloads</summary>

![Sandbox instances with their runtime, resource limits, activity and expiry times](docs/screenshots/sandboxes.png)

</details>

<details>
<summary><strong>Edge</strong> · Review AI applications across enrolled devices</summary>

![Edge application inventory showing versions, device counts and approval status](docs/screenshots/edge-control-applications.png)

</details>

## How policies work

- **One policy model.** What to detect, where it applies, what to do about it.
- **Every step of an agent.** `input`, `output`, `tool_call`, `tool_result`,
  `mcp_tool_call`, `mcp_tool_result`.
- **Four actions.** `hard_block`, `soft_block` (the agent reads why and goes on),
  `redact` (with values put back in the answer when you want), and `detect_only`.
- **Policies from templates, or your own.** A new policy starts from a template or from
  scratch. For personal and coding agents: secrets vault, privacy vault (your own phone,
  SSN or any text swapped for stand-ins before the model sees it, and put back in the
  answer) and separate LLM and MCP permission policies on first start. For customer service agents: injection and topic restriction. Make as many
  policies from a template as you need.
- **Per key, team, customer or user.** A policy's `scope` names whose traffic it applies
  to, so each of a user's teams can have its own policies; plus sampling and a CEL
  condition.
- **Findings to review.** Every block, exception, ask and Ngila answer is kept with the
  original text, what the local detector said and what Ngila said, so a person can mark
  false positives and false negatives, in batches, and fix the lists.
- **A model made for it, by default.** A policy is judged by the
  [ngila-judge](https://ngila.ai/models) model unless you say otherwise: prompt injection,
  jailbreaks, harmful content, PII, hallucination, and your own rules in plain words.
  Regexes, 70+ secret formats, personal data and a catalog of destructive agent actions
  run in-process first; Ngila is asked only about what they flag. Point Ngila's base URL
  at another model to swap it.
- **Apache-2.0**, self-hosted.

> [OpenGuardrails 7.0.1](https://github.com/openguardrails/openguardrails/releases/tag/v7.0.1) · Docs: https://openguardrails.com/docs (for agents: https://openguardrails.com/llms.txt).

## A policy

```json
{
  "name": "no-big-refunds",
  "apply_to": ["tool_call", "mcp_tool_call"],
  "rule": "Refunds over 500 USD are not allowed.",
  "action": "soft_block"
}
```

The Ngila model reads every tool call against the rule; the agent is told why one that
breaks it did not run. A policy that names nothing to detect asks the model about prompt injection,
jailbreaks and harmful content:

```json
{"name": "safe-input", "apply_to": ["input", "tool_result"], "action": "hard_block"}
```

Detectors that need no model have names:

```json
{
  "name": "no-secrets-to-the-model",
  "apply_to": ["input", "tool_result", "mcp_tool_result"],
  "detect": "secrets",
  "action": "redact",
  "redact": {"strategy": "replace", "restore": true}
}
```

API keys and tokens in a prompt or in what a tool returned are replaced by placeholders
before the model sees them, and put back in the model's answer.

| Field | Values |
|---|---|
| `apply_to` | `input`, `output`, `tool_call`, `tool_result`, `mcp_tool_call`, `mcp_tool_result` |
| `detect` | default: the Ngila model. What it looks for: `prompt_injection`, `jailbreak`, `harmful` (the three asked by default), `pii`, `hallucination`, `refusal`, e.g. `"detect": ["pii", "jailbreak"]`. Local detectors: `secrets`, `privacy`, `regex`, `agent_action` (tool permissions), `prompt` (a rule judged by a model you choose) |
| `rule` | a rule in plain words for the Ngila model |
| `action` | `hard_block`, `soft_block`, `redact`, `detect_only` |
| `redact.strategy` | `replace` (`[EMAIL]`), `mask` (`[EMAIL:******]`), `hash` (`[EMAIL:8c7dd922ad47494f]`) |
| `redact.restore` | with `replace`: numbered placeholders (`[EMAIL-1]`) whose values are put back in what comes after |
| `redact.mode` | `runtime` (the live content), `logs_only`, `runtime+reversible_logs` (live content redacted; who may read the logs can reveal the values) |
| `when` | a CEL condition: `user`, `team`, `model`, `tool_name`, `mcp_client`, … |
| also | `sampling_rate`, `timeout_ms`, `threshold`, `max_turns_to_send` |

## Use it your way

The guardrails are one engine (`guardrails/`, the `ogr-guardrails` crate) with one call:
say what you see, get back what to do. Everything below is a way to make that call for you.

| You have | Use | Status |
|---|---|---|
| Claude Code or Codex | **Agent plugin**: [hooks](integrations/hooks/README.md) check every tool call, tool result and prompt | available |
| Several models or providers, or models you host | **LLM Gateway**: one OpenAI-compatible endpoint, policies on every request and answer | available |
| MCP servers | **MCP Gateway**: policies on every tool call and result | available |
| Agents that talk to agents | **Agent Gateway** (A2A) | available |
| Laptops with desktop agents (Cursor, Codex, …) | [**Edge**](edge/): manage AI apps and MCP servers, and route selected traffic through the gateway | [Build from source](edge/package/) for Linux or Apple Silicon macOS |
| An agent you wrote | **API**: `POST /api/guardrails/evaluate`; in Rust, the `ogr-guardrails` crate in your process | available |
| | **SDKs** for Python and TypeScript | planned |
| A gateway already (Bifrost, Higress, LiteLLM, …) | **Gateway plugins** that call the guardrails from it | planned |
| A sandbox for agent code | [Managed offline sandbox instances and CLI](sandbox/README.md) | experimental, Gateway attestation planned |

## Quick start

Run the gateway and console on [localhost:8080](http://127.0.0.1:8080/).
Use a new data volume when migrating from an earlier product generation.
Read the [migration guide](https://openguardrails.com/docs/migration/) before moving traffic.

```bash
docker run -d --name openguardrails -p 127.0.0.1:8080:8080 \
  -v ogr-data:/app/data openguardrails/openguardrails:7.0.1
docker exec openguardrails ogr status
```

For Linux and macOS (x64 and arm64), download a [release archive](https://github.com/openguardrails/openguardrails/releases/tag/v7.0.1)
or use the [npm launcher](https://www.npmjs.com/package/openguardrails/v/7.0.1). It verifies and installs the Rust gateway and CLI.

```bash
OGR_VERSION=v7.0.1 npx -y openguardrails@7.0.1 --host 127.0.0.1
```

To build the Docker image yourself, run these commands from a source checkout.

```bash
docker build -t openguardrails .
docker run -p 127.0.0.1:8080:8080 -v ogr-data:/app/data openguardrails
```

### Set up ngila-judge

Open the [Ngila Console](https://console.ngila.ai/home) and sign in with Google to create an account.
Go to [API Keys](https://console.ngila.ai/keys), select **Create key**, and copy the key when it is shown.
Set `NGILA_API_KEY` in the gateway process environment. Follow the [ngila-judge setup guide](https://openguardrails.com/docs/decision-models/)
to configure `ngila/ngila-judge` and try a typed question.

Write a policy:

```bash
curl -X POST http://localhost:8080/api/guardrails/policies -H 'content-type: application/json' -d '{
  "name": "no-secrets-to-the-model",
  "apply_to": ["input", "tool_result", "mcp_tool_result"],
  "detect": "secrets",
  "action": "redact",
  "redact": {"restore": true}
}'
```

Then enforce it wherever your agent runs.

**From a coding agent** (Claude Code, Codex):

```bash
ogr hooks install claude-code               # or codex
```

**From your own agent**, one call per step:

```bash
curl -X POST http://localhost:8080/api/guardrails/evaluate -H 'content-type: application/json' -d '{
  "apply_to": "input",
  "content": "deploy with AKIAQ4XJ7NWL2ZK5TB3M"
}'
# → {"action": "redact", "updated_content": "deploy with [AWS_ACCESS_TOKEN-1]",
#    "restore": {"AWS_ACCESS_TOKEN-1": "AKIAQ4XJ7NWL2ZK5TB3M"}, ...}
```

Send `updated_content` to the model, and replace `[AWS_ACCESS_TOKEN-1]` in its answer with the
value from `restore`. The caller keeps this restore mapping for the current exchange.

**Through the gateway**, where the same policy runs on every request and the values are put
back in the answer for you:

```bash
ogr init --start --provider openai          # idempotent, prints JSON

curl http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model": "openai/gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'
```

**Using a coding agent to set this up?** Point it at [`skills/openguardrails/SKILL.md`](skills/openguardrails/SKILL.md)
and it can install, configure and operate OpenGuardrails through `ogr` and the API.

## What the actions do

| Action | On a model request or answer | On a tool call or result |
|---|---|---|
| `hard_block` | the request fails (HTTP 446, `guardrail_violation`) | withhold the proposal, prevent MCP forwarding or withhold the result |
| `soft_block` | an ordinary answer that says why, in the model's place | return feedback so the agent can adapt |
| `redact` | what was found is replaced; with `restore`, put back in the answer | the arguments or the result are rewritten |
| `detect_only` | recorded in the logs | recorded in the logs |

When several policies match, the most severe action wins.

### Tool permissions

Open **Permissions** to manage policies, approve pending tool calls and
review past decisions. The API exposes `/api/permissions/policies`,
`/api/permissions/approvals` and `/api/permissions/decisions`.
**Guardrails** manages content checks and their findings.

| Gateway | Policy points | Default permission policy |
| --- | --- | --- |
| LLM | `input`, `output`, `tool_call`, `tool_result` | `agent-action` checks proposals before the agent receives them |
| MCP | `mcp_tool_call`, `mcp_tool_result` | `mcp-permissions` checks execution before forwarding to the server |

Within a permission policy, `deny` wins over `ask`, which wins over `allow`.
An allow exempts a call from built-in review in that policy only.
If AI review is disabled, unavailable or inconclusive, an authenticated
reviewer can approve that call once under **Permissions → Approvals**. Without approval
the gateway blocks the call. Set `approval_timeout_ms` to 0 to skip the wait.

```json
{
  "name": "agent-action",
  "apply_to": ["tool_call"],
  "detect": {
    "type": "permissions",
    "deny": ["Bash(git push --force*)", "fs.write(private/**)"],
    "ask": ["Bash(npm publish *)"],
    "allow": ["fs.write(src/**)"]
  }
}
```

Use `mcp_tool_call` with patterns like `mcp:github.delete_*` for remote execution.
See [the permissions guide](https://openguardrails.com/docs/permissions/).

## The gateways

The LLM, MCP and Agent gateways are how the guardrails reach traffic you do not want to
change code for. They are a gateway in their own right, written in Rust:

- One OpenAI-compatible API for 23 built-in providers: OpenAI, Azure, Anthropic, Gemini, Bedrock, Groq,
  DeepSeek, Mistral, xAI, OpenRouter, Together, Fireworks, Ollama, vLLM, and more.
- Drop-in endpoints for the OpenAI, Anthropic and Google GenAI SDKs: change only the base URL.
- Fallbacks across models and providers, weighted keys, retries with backoff, semantic cache.
- **Governance**: virtual keys with budgets and rate limits, teams, access profiles.
- **Observability**: logs with what each policy found, metrics, and the Console for humans.
- **Built for agents**: the `ogr` CLI (non-interactive, JSON output, stable exit codes), the full OpenAPI
  spec at `GET /openapi.json`, a ready-made skill, and the docs as `llms.txt`.

The guardrails cost little there: the gateway ranks #1 of 7 AI gateways for both non-streaming
and SSE streaming throughput on identical hardware and workload.

### Performance

The gateway handled **50,382 requests/s** at 1.2 ms median latency in our non-streaming test, on four CPU
cores with a local mock upstream. It ranked first of seven gateways for both non-streaming and SSE streaming
throughput. See the [results and test conditions](docs/benchmarks/README.md).

## Develop

```bash
cargo run -p ogr-http -- --port 8080 --log-style pretty
curl localhost:8080/health
```

| Path | Crate | Purpose |
|---|---|---|
| `core/` | `ogr-core` | The gateway's request lifecycle, fallbacks, key selection, plugin pipeline |
| `core/schemas/` | `ogr-schemas` | Unified request/response types |
| `core/providers/` | `ogr-providers` | Provider implementations |
| `core/mcp/` | `ogr-mcp` | MCP client and gateway |
| `framework/` | `ogr-framework` | Config, config store, log store, vector store |
| `guardrails/` | `ogr-guardrails` | **The guardrails**: policies, detectors, redaction, the evaluate call. No gateway inside |
| `plugins/guardrails/` | `ogr-guardrails-gateway` | The guardrails as the gateway's LLM and MCP plugin, with storage and the management API |
| `plugins/` | `ogr-*` | Governance, logging, cache, prompts, webhooks, … |
| `integrations/hooks/` | | Claude Code and Codex hooks |
| `edge/` | `ogr-edge` | Edge: the endpoint agent |
| `transports/ogr-http/` | `ogr-http` | HTTP gateway (serves the Console UI) |
| `cli/` | `ogr` | CLI for agents and humans |
| `ui/` | | Console (Vite + React), embedded into `ogr-http` from `ui/dist` |

Console: `make ui && cargo build -p ogr-http`, then open http://localhost:8080/. For UI development, run the gateway,
then `cd ui && OGR_PORT=8080 npm run dev`. See `ui/README.md`.

Releases: `make dist` builds a local release archive in `target/dist/`. On `v*` tags, `.github/workflows/release.yml`
publishes the archives, Docker Hub and GHCR images, and the npm launcher (`npx/`). Other install paths are `scripts/install.sh` and
`helm-charts/openguardrails`.

## Built by Ngila

[Ngila](https://ngila.ai) is an AI alignment company. Our mission is to keep humans in control as AI becomes
more autonomous.

- **OpenGuardrails** enforces what humans decide.
- **[ngila-judge](https://ngila.ai/models)** is the default model for decisions that need context. You can point a
  policy at another model.
- **[OpenAgentLaw](https://github.com/openguardrails/OpenAgentLaw)** is an open law for what AI agents may and may
  not do. It is an early draft, shaped in public, and is not yet built in as a policy set.
- **[OpenGuardrailsBench](https://github.com/openguardrails/OpenGuardrailsBench)** compares judge models. We build
  one of the models it ranks, so the cases, predictions and errors are published.

## License

Apache-2.0, every feature included: there are no paid editions or license keys.

You may self-host OpenGuardrails, offer it to your customers, modify it and rebrand it (replace the logo
and the name).

Portions derived from [Bifrost](https://github.com/maximhq/bifrost) (Apache-2.0).
