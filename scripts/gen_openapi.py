#!/usr/bin/env python3
"""Generate docs/openapi/openapi.json for the OpenGuardrails gateway.

The spec describes exactly the routes ogr-http registers:
* routes are scraped from transports/ogr-http/src/handlers/**/*.rs (`.route("path", get(..).post(..))`);
* operations that exist in Bifrost's OpenAPI (references/bifrost, at the reviewed OpenAPI revision)
  are reused with branding replaced;
* OpenGuardrails-only operations get the hand-written entries in EXTRA below;
* anything else gets a minimal generated entry so `ogr api list` still finds it.

Usage: python3 scripts/gen_openapi.py [--check]
"""
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SOURCES = [ROOT / "transports/ogr-http/src/handlers", ROOT / "transports/ogr-http/src/adaptive_routing",
           ROOT / "transports/ogr-http/src/cluster"]
BIFROST = ROOT / "references/bifrost"
OUT = ROOT / "docs/openapi/openapi.json"
METHODS = ("get", "post", "put", "patch", "delete")


def upstream_spec():
    """Reuse the reviewed API surface, independently of the commit triage cursor."""
    if not BIFROST.exists():
        return {"paths": {}, "components": {}}
    lock = json.loads((ROOT / "upstream/bifrost.lock").read_text())

    def read(revision):
        path = f"{revision['commit']}:docs/openapi/openapi.json"
        return json.loads(subprocess.check_output(["git", "-C", str(BIFROST), "show", path]))

    spec = read(lock.get("openapi_base", lock["base"]))
    if "openapi_base" in lock:
        # Only MCP client credentials were extended. The other new operations and
        # parameters (relay grants, log filters, etc.) remain in the backlog.
        current = read(lock["base"])
        spec["components"]["schemas"]["MCPClientConfig"] = current["components"]["schemas"]["MCPClientConfig"]
        for path, method in [("/api/mcp/client", "post"), ("/api/mcp/client/{id}", "put")]:
            spec["paths"][path][method] = current["paths"][path][method]
    return spec


def scrape_routes():
    routes = {}
    for f in sorted(f for d in SOURCES for f in d.rglob("*.rs")):
        if f.name.endswith("_tests.rs"):
            continue
        src = f.read_text()
        # drop #[cfg(test)] modules
        src = src.split("#[cfg(test)]")[0]
        for m in re.finditer(r'\.route\(\s*"([^"]+)"\s*,', src):
            path = m.group(1)
            # the handler expression runs until the matching close paren
            depth, i = 1, m.end()
            while i < len(src) and depth:
                depth += {"(": 1, ")": -1}.get(src[i], 0)
                i += 1
            expr = src[m.end():i]
            methods = set(re.findall(r"\b(get|post|put|patch|delete|any)\(", expr))
            if "any" in methods:
                continue  # catch-alls are not API operations
            if not methods or not path.startswith("/") or "{*" in path:
                continue
            routes.setdefault(path, set()).update(methods)
    return routes


# Bifrost marks paid features; every OpenGuardrails feature is Apache-2.0.
ENTERPRISE_NOTE = re.compile(
    r"<Note>\s*This endpoint is available in \[Bifrost Enterprise\]\([^)]*\) only\.\s*</Note>\s*")


def rebrand(v):
    if isinstance(v, dict):
        return {k: rebrand(x) for k, x in v.items()
                if not (k == "metadata" and x == {"tag": "Enterprise"})}
    if isinstance(v, list):
        return [rebrand(x) for x in v]
    if isinstance(v, str):
        v = ENTERPRISE_NOTE.sub("", v)
        for a, b in [
            ("OSS only. True while", "True while"),
            (" Always false on Bifrost Enterprise.", ""),
            (" `project`, `access_profile` and the legacy `user` are Enterprise only.", ""),
            (" Enterprise additionally matches", " It also matches"),
            ("serves the Enterprise tool-group handler", "serves the tool-group handler"),
            (" Enterprise only; always null in the open-source build, which has no user directory.", ""),
            (" (Enterprise only)", ""),
            ("; loadbalancing and circuit-breaker appear only in Bifrost Enterprise.", "."),
            ("Bifrost Enterprise", "OpenGuardrails"),
            ("is_bifrost_error", "is_ogr_error"),
            ("x-bf-", "x-ogr-"),
            ("x-bifrost-", "x-ogr-"),
            ("sk-bf-", "sk-ogr-"),
            ("BIFROST_", "OGR_"),
            ("Bifrost", "OpenGuardrails"),
            ("bifrost", "ogr"),
            ("docs.getbifrost.ai", "openguardrails.com/docs"),
        ]:
            v = v.replace(a, b)
    return v


def op(summary, tag, desc="", body=None, params=None, resp=None):
    o = {"operationId": None, "summary": summary, "tags": [tag]}
    if desc:
        o["description"] = desc
    if params:
        o["parameters"] = params
    if body is not None:
        o["requestBody"] = {"required": True, "content": {"application/json": {"schema": body}}}
    o["responses"] = {"200": {"description": "OK", "content": {"application/json": {"schema": resp or {"type": "object"}}}}}
    return o


ID = {"name": "id", "in": "path", "required": True, "schema": {"type": "string"}}
PROVIDER = {"name": "provider", "in": "path", "required": True, "schema": {"type": "string"}}

RULE = {
    "type": "object",
    "description": "Guardrail rule (HTTP API uses camelCase).",
    "properties": {
        "name": {"type": "string"},
        "description": {"type": "string"},
        "enabled": {"type": "boolean"},
        "target": {"type": "string", "enum": ["llm", "mcp", "agent_tool"]},
        "celExpression": {"type": "string", "description": "CEL selecting traffic; `true` = all."},
        "applyTo": {"type": "string", "enum": ["input", "output", "both"]},
        "selectedGuardrailProfiles": {"type": "array", "items": {"type": "string"}, "description": "Ordered `<provider_name>:<profile id>` refs."},
        "samplingRate": {"type": "integer", "minimum": 0, "maximum": 100},
        "timeout": {"type": "integer", "description": "Seconds (values >= 1000 are read as ms)."},
        "outputMode": {"type": "string", "enum": ["enforce", "monitor"]},
        "onAsk": {"type": "string", "enum": ["human", "system_one", "soft_block"],
                  "description": "How a local `ask` is resolved: `system_one` escalates it to the rule's system-one profile (its System-1 model answers allow / ask / deny; model unavailable → ask a human), `human` asks a person, `soft_block` never asks."},
        "sendAllConversationTurns": {"type": "boolean"},
        "maxTurnsToSend": {"type": "integer"},
        "evaluationMode": {"type": "string", "enum": ["bundled", "per_turn"]},
    },
    "required": ["name", "celExpression", "applyTo"],
}
PROFILE = {
    "type": "object",
    "description": "Guardrail profile. provider_name: regex | secrets | prompt-guardrail | agent-action | system-one "
                   "(a gateway System-1 decision model: config {model, detectors, policies, threshold, timeout_ms}; detectors "
                   "prompt_injection, jailbreak, harmful, secrets, pii, and on LLM output hallucination and refusal, asked about "
                   "the request and the answer; a `fact_check` signal answered other than FACT_CHECK_NEEDED skips hallucination).",
    "properties": {
        "provider_name": {"type": "string"},
        "policy_name": {"type": "string"},
        "enabled": {"type": "boolean"},
        "timeout": {"type": "integer"},
        "config": {"type": "object"},
    },
    "required": ["provider_name", "policy_name"],
}
APPLY_POINTS = ["input", "output", "tool_call", "tool_result", "mcp_tool_call", "mcp_tool_result"]
POLICY = {
    "type": "object",
    "description": "A guardrail policy: what to detect, where, and what to do about it. Written once, enforced by "
                   "everything that calls the guardrails: the gateway, the MCP gateway, agent hooks, SDKs.",
    "properties": {
        "name": {"type": "string", "description": "Identifies the policy; saving the same name replaces it."},
        "template": {"type": "string", "enum": ["secrets_vault", "privacy_vault", "agent_action",
                     "customer_service_injection", "topic_restriction"],
                     "description": "The template it was made from (`GET /api/guardrails/policy-templates`). A template "
                     "backs any number of policies, each with its own `scope`. Kept when a policy is saved without it."},
        "description": {"type": "string"},
        "enabled": {"type": "boolean", "default": True},
        "apply_to": {"type": "array", "items": {"type": "string", "enum": APPLY_POINTS}, "default": ["input"],
                     "description": "What the policy looks at."},
        "scope": {"type": "object", "description": "Whose traffic it applies to. Every list that is not empty must match; "
                  "within a list, any entry does. Left out: everyone. An agent's virtual key brings its owner: the key's "
                  "team, customer and user.", "properties": {
            "virtual_keys": {"type": "array", "items": {"type": "string"}, "description": "Virtual key ids."},
            "teams": {"type": "array", "items": {"type": "string"}, "description": "Team ids."},
            "customers": {"type": "array", "items": {"type": "string"}, "description": "Customer ids."},
            "users": {"type": "array", "items": {"type": "string"}, "description": "User ids."}}},
        "when": {"type": "string", "description": "CEL condition on who asks and what about (`user`, `team`, `model`, "
                 "`tool_name`, `mcp_client`, …), on top of `scope`. Default: always."},
        "detect": {"description": "What to look for. Default: the Ngila System One model, asked about `prompt_injection`, "
                   "`jailbreak` and `harmful`. A name or a list of what the model looks for (`prompt_injection`, `jailbreak`, "
                   "`harmful`, `pii`, `hallucination`, `refusal`); or a local detector, by name or as an object with `type` "
                   "and its settings (`secrets`, `privacy`, `my_data`, `regex`, `agent_action`, `prompt`). An object without "
                   "`type` is the Ngila model's settings. `my_data` takes `entries`: the user's own values (`{kind, value, "
                   "fake, label}`, kinds from `GET /api/guardrails/my-data/kinds`; `custom` needs a `fake`), swapped for "
                   "their stand-ins with `action: redact` and put back with `redact.restore`; findings keep only the "
                   "stand-ins. For tool permissions use `permissions` (legacy alias `agent_action`) with `tool_call` "
                   "or `mcp_tool_call` and no outer action. Within a policy, `deny` precedes `ask`, then `allow`, then "
                   "built-in risk checks. `ngila` controls AI review. `approval_timeout_ms` controls how long to wait "
                   "for an authenticated reviewer when needed. Without approval the call is blocked.",
                   "oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}, {"type": "object"}]},
        "rule": {"type": "string", "description": "A rule in plain words the Ngila model judges."},
        "action": {"type": "string", "enum": ["hard_block", "soft_block", "redact", "detect_only"],
                   "description": "What a detection becomes. `hard_block` stops; `soft_block` refuses and says why, so the "
                   "agent goes on; `redact` replaces what was found; `detect_only` records it. Left out, the detector "
                   "decides."},
        "redact": {"type": "object", "description": "For `action: redact`.", "properties": {
            "strategy": {"type": "string", "enum": ["replace", "mask", "hash"], "default": "replace"},
            "restore": {"type": "boolean", "description": "With `replace`: numbered placeholders (`[EMAIL-1]`) whose values "
                        "are put back in what comes after (the model's answer). The gateway does it; other callers get the "
                        "mapping in the evaluate response's `restore`."},
            "mode": {"type": "string", "enum": ["runtime", "logs_only", "runtime+reversible_logs"], "default": "runtime",
                     "description": "`runtime` rewrites the live content; `logs_only` only the logs; "
                     "`runtime+reversible_logs` rewrites the live content and keeps placeholders in the logs that who may "
                     "read them can reveal."}}},
        "sampling_rate": {"type": "integer", "minimum": 0, "maximum": 100},
        "timeout_ms": {"type": "integer", "description": "After it the check is skipped (fail open)."},
        "threshold": {"type": "number", "minimum": 0, "maximum": 1, "description": "How sure the `ngila` detector must be."},
        "max_turns_to_send": {"type": "integer", "description": "Latest conversation turns read on `input` (default all)."},
        "on_ask": {"type": "string", "enum": ["human", "system_one", "soft_block"]},
    },
    "required": ["name"],
}
NAME = {"name": "name", "in": "path", "required": True, "schema": {"type": "string"}}
FINDING_FILTERS = [{"name": n, "in": "query", "required": False, "schema": {"type": t}, "description": d} for n, t, d in [
    ("reviewed", "boolean", "true: reviewed only; false: not yet reviewed"),
    ("decision", "string", "Comma-separated final decisions (allow, redact, soft_block, hard_block)"),
    ("policy", "string", "A policy name"),
    ("surface", "string", "Comma-separated surfaces (gateway, claude-code, codex, sdk, edge, …)"),
    ("handled_by", "string", "Comma-separated: user_block, user_allow (an exception let it through), user_ask, builtin "
                             "(OpenGuardrails' own detectors), ngila (Ngila gave an answer)"),
    ("from", "integer", "Unix ms, inclusive"),
    ("to", "integer", "Unix ms, exclusive"),
    ("q", "string", "Text in the content, the results or the note"),
    ("limit", "integer", "Page size (default 50, at most 1000)"),
    ("offset", "integer", "Page start")]]
EVAL_REQ = {
    "type": "object",
    "properties": {
        "apply_to": {"type": "string", "enum": APPLY_POINTS, "default": "tool_call",
                     "description": "What is being looked at (`phase` is accepted as its former name)."},
        "surface": {"type": "string", "description": "Who calls: claude-code | codex | sdk | cli | …"},
        "content": {"type": "string", "description": "`input`: the prompt. `output`: the model's text."},
        "messages": {"type": "array", "items": {"type": "object"}, "description": "`input` / `output`: the conversation."},
        "model": {"type": "string", "description": "`provider/model`, for policy conditions."},
        "tool_name": {"type": "string"},
        "tool_input": {},
        "tool_result": {"description": "What the tool returned (`tool_result`, `mcp_tool_result`)."},
        "mcp_server": {"type": "string", "description": "The MCP server of the tool, when `tool_name` is not `mcp__server__tool`."},
        "session": {"type": "string"},
        "cwd": {"type": "string"},
        "user": {"type": "string"},
        "team": {"type": "string"},
        "approval": {"type": "string", "enum": ["agent", "queue", "none"], "description": "Who answers an ask."},
        "wait": {"type": "boolean"},
    },
}
EVAL_RESP = {
    "type": "object",
    "properties": {
        "action": {"type": "string", "enum": ["allow", "redact", "ask", "soft_block", "hard_block"],
                   "description": "What to do."},
        "decision": {"type": "string", "enum": ["allow", "redact", "ask", "soft_block", "hard_block"],
                     "description": "The same as `action` (its former name)."},
        "reason": {"type": "string"},
        "results": {"type": "array", "items": {"type": "object"}, "description": "What each matching policy found."},
        "approval_id": {"type": "string"},
        "updated_input": {"description": "`redact` on a tool call: the arguments to use."},
        "updated_output": {"description": "`redact` on a tool result or a conversation: what to pass on."},
        "updated_content": {"type": "string", "description": "`redact` on `content`: the text to use."},
        "restore": {"type": "object", "additionalProperties": {"type": "string"},
                    "description": "Placeholder → original value. Replace `[placeholder]` in what comes after (the "
                    "model's answer) to put the values back. Nothing is kept server-side."},
        "latency_ms": {"type": "integer"},
    },
}

EXTRA = {
    ("get", "/api/edge/config"): op("Get the Edge fleet policy", "Edge"),
    ("put", "/api/edge/config"): op("Replace the Edge fleet policy", "Edge", desc="Requires dashboard authentication to be enabled.", body={"type": "object"}),
    ("get", "/api/edge/ca"): op("Get the Edge CA certificate", "Edge"),
    ("post", "/api/edge/ca"): op("Generate (or rotate) the Edge CA", "Edge", desc="The private key never leaves the gateway. Requires dashboard authentication to be enabled.",
        body={"type": "object", "properties": {"rotate": {"type": "boolean"}}}),
    ("get", "/api/edge/ca/certificate"): op("Download the Edge CA certificate (PEM)", "Edge"),
    ("get", "/api/edge/enrollment-tokens"): op("List Edge enrollment tokens", "Edge"),
    ("post", "/api/edge/enrollment-tokens"): op("Create an Edge enrollment token (returned once)", "Edge", desc="Requires dashboard authentication to be enabled.",
        body={"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "virtual_key": {"type": "string"},
            "max_uses": {"type": "integer"}, "expires_in_seconds": {"type": "integer"}}}),
    ("delete", "/api/edge/enrollment-tokens/{id}"): op("Delete an Edge enrollment token", "Edge", params=[ID]),
    ("get", "/api/edge/devices"): op("List Edge devices", "Edge"),
    ("delete", "/api/edge/devices/{id}"): op("Revoke an Edge device", "Edge", params=[ID]),
    ("get", "/api/edge/apps"): op("AI apps seen on the fleet, with their approval", "Edge"),
    ("get", "/api/edge/mcp-servers"): op("MCP servers configured on the fleet, deduplicated, with their approval", "Edge"),
    ("post", "/api/edge/approvals"): op("Approve or deny apps or MCP servers (pending clears a decision)", "Edge",
        body={"type": "object", "required": ["kind", "keys", "status"], "properties": {"kind": {"type": "string", "enum": ["app", "mcp"]},
            "keys": {"type": "array", "items": {"type": "string"}}, "status": {"type": "string", "enum": ["pending", "approved", "denied"]}, "note": {"type": "string"}}}),
    ("post", "/edge/v1/inventory"): op("Report the calling device's apps and MCP servers (device token)", "Edge", body={"type": "object"}),
    ("get", "/edge/v1/usage"): op("The calling device's key budget and top models and apps in the current budget window (device token)", "Edge"),
    ("post", "/edge/v1/mcp/inspect"): op("Pass one side of a device's MCP tool call through the guardrails and log it (device token)", "Edge", body={"type": "object"}),
    ("post", "/edge/v1/inspect"): op("Check a prompt typed into a chat app (ChatGPT, Claude, Antigravity) against the guardrails (device token)", "Edge", body={"type": "object"}),
    ("get", "/edge/v1/models"): op("The models the calling device's key may use, for the model pickers of captured apps (device token)", "Edge"),
    ("post", "/edge/v1/enroll"): op("Enroll a device (enrollment token in the body)", "Edge", body={"type": "object"}),
    ("get", "/edge/v1/config"): op("Policy for the calling device (device token)", "Edge"),
    ("post", "/edge/v1/sign"): op("Sign a leaf certificate for an intercepted host (device token)", "Edge", body={"type": "object"}),
    ("get", "/api/guardrails/rules"): op("List guardrail rules", "Guardrails"),
    ("post", "/api/guardrails/rules"): op("Create a guardrail rule", "Guardrails", body=RULE),
    ("get", "/api/guardrails/rules/{id}"): op("Get a guardrail rule", "Guardrails", params=[ID]),
    ("put", "/api/guardrails/rules/{id}"): op("Replace a guardrail rule (full body)", "Guardrails", params=[ID], body=RULE),
    ("delete", "/api/guardrails/rules/{id}"): op("Delete a guardrail rule", "Guardrails", params=[ID]),
    ("post", "/api/guardrails/rules/{id}/test"): op("Evaluate sample content against one rule", "Guardrails", params=[ID],
        body={"type": "object", "properties": {"content": {"type": "string"}, "phase": {"type": "string"}, "tool_name": {"type": "string"}, "tool_input": {}}}),
    ("get", "/api/guardrails/providers"): op("List guardrail profiles", "Guardrails"),
    ("post", "/api/guardrails/providers"): op("Create a guardrail profile", "Guardrails", body=PROFILE),
    ("get", "/api/guardrails/providers/{id}"): op("Get a guardrail profile", "Guardrails", params=[ID]),
    ("put", "/api/guardrails/providers/{id}"): op("Update a guardrail profile", "Guardrails", params=[ID], body=PROFILE),
    ("delete", "/api/guardrails/providers/{id}"): op("Delete a guardrail profile", "Guardrails", params=[ID]),
    ("get", "/api/guardrails"): op("List guardrail profiles grouped by provider (Bifrost-compatible)", "Guardrails"),
    ("post", "/api/guardrails/evaluate"): op("Evaluate what an agent sends, receives or does against the policies", "Guardrails",
        desc="The guardrails' one call, for agent plugins, SDKs and other gateways: say what you see (`apply_to` and the "
             "content), get back what to do (`action`). Stateless.", body=EVAL_REQ, resp=EVAL_RESP),
    ("get", "/api/guardrails/policies"): op("List guardrail policies", "Guardrails",
        resp={"type": "object", "properties": {"policies": {"type": "array", "items": POLICY}, "count": {"type": "integer"}}}),
    ("post", "/api/guardrails/policies"): op("Create or replace a guardrail policy (by name)", "Guardrails",
        desc="201 when the policy is new, 200 when it replaced one. 400 names what is not valid.", body=POLICY, resp=POLICY),
    ("get", "/api/guardrails/policies/{name}"): op("Get a guardrail policy", "Guardrails", params=[NAME], resp=POLICY),
    ("put", "/api/guardrails/policies/{name}"): op("Create or replace the guardrail policy of this name", "Guardrails",
        params=[NAME], body=POLICY, resp=POLICY),
    ("delete", "/api/guardrails/policies/{name}"): op("Delete a guardrail policy", "Guardrails", params=[NAME]),
    ("post", "/api/guardrails/hooks/{surface}"): op("Native agent hook endpoint (claude-code | codex)", "Guardrails",
        desc="Takes the agent's native hook payload and returns its native hook output.",
        params=[{"name": "surface", "in": "path", "required": True, "schema": {"type": "string", "enum": ["claude-code", "codex"]}}], body={"type": "object"}),
    ("get", "/api/guardrails/policy-templates"): op("List the policy templates", "Guardrails",
        desc="What a new policy can start from: `[{id, group, policy}]`. `group` is `personal_agent` (secrets_vault, "
             "privacy_vault, agent_action: one policy from each is created at first start) or `customer_service` "
             "(customer_service_injection, topic_restriction). `policy` is how a new one starts; save it under any free "
             "name with its `template` and a `scope`. The first-start policies are ordinary policies, created once: "
             "deleted, they stay deleted.",
        resp={"type": "array", "items": {"type": "object", "properties": {
            "id": {"type": "string"}, "group": {"type": "string", "enum": ["personal_agent", "customer_service"]},
            "policy": POLICY}}}),
    ("get", "/api/guardrails/my-data/kinds"): op("List the kinds of personal data a privacy vault takes", "Guardrails",
        desc="Each: `id`, `entity` (what a detection is called), `default_fake` (the stand-in used when an entry gives none; "
             "null for `custom`, which needs one), `number` (found however it is written, digit by digit).",
        resp={"type": "array", "items": {"type": "object", "properties": {
            "id": {"type": "string"}, "entity": {"type": "string"}, "default_fake": {"type": ["string", "null"]},
            "number": {"type": "boolean"}}}}),
    ("get", "/api/guardrails/agent-action/catalog"): op("List the destructive-action catalog of agent-action policies", "Guardrails",
        desc="The built-in ask list. Each entry: `id`, `severity` (critical | high | medium | low), `description`, `patterns`. "
             "Critical and high actions are asks: Ngila answers them in place of a person, and without Ngila they are "
             "hard-blocked; medium and low are allowed (logged with `log_low`). The policy's `allow` exceptions come first."),
    ("get", "/api/guardrails/findings"): op("List guardrail findings (what the guardrails flagged), newest first", "Guardrails",
        desc="One finding per evaluation that did not end in `allow` or in which a detector detected something, on every "
             "surface (gateway, MCP, agent hooks, evaluate, edge). Each holds the original text (before redaction, at most "
             "16 KB, `truncated`), `spans` located in it, the local detectors' results (`local`), Ngila's (`ngila`: "
             "`status` judged | unsure | unavailable | not_configured, `escalation` when it judged a local flag), the final "
             "`decision`, `handled_by` (user_block | user_allow | user_ask | builtin | ngila), and the `review`. "
             "Exceptions that let an action through and Ngila's allows are findings too: that is where false "
             "negatives show. Each local detection says whether the user's configuration (`source: user`, with the "
             "`pattern`) or OpenGuardrails (`source: builtin`) decided. Returns `{findings, count}`.",
        params=FINDING_FILTERS),
    ("get", "/api/guardrails/findings/{id}"): op("Get a guardrail finding", "Guardrails", params=[ID]),
    ("post", "/api/guardrails/findings/review"): op("Review guardrail findings in a batch", "Guardrails",
        desc="Sets the verdict on the local detectors (`local`) and on Ngila (`ngila`) for every id: `correct`, "
             "`false_positive`, `false_negative`, or `null` to clear. A mistake in the user's own lists is fixed in the policy. A field left out stays as it is. A finding with both verdicts and the note cleared is "
             "unreviewed again. Returns `{updated}`.",
        body={"type": "object", "required": ["ids"], "properties": {
            "ids": {"type": "array", "items": {"type": "integer"}},
            "local": {"type": ["string", "null"], "enum": ["correct", "false_positive", "false_negative", None]},
            "ngila": {"type": ["string", "null"], "enum": ["correct", "false_positive", "false_negative", None]},
            "note": {"type": ["string", "null"]}}}),
    ("get", "/api/guardrails/findings/export"): op("Export guardrail findings as JSON lines", "Guardrails",
        desc="The same filters as the list; without `limit`, every match. Reviewed findings are labelled data for "
             "evaluating or training Ngila.", params=FINDING_FILTERS),
    ("get", "/api/guardrails/findings/settings"): op("Get the findings settings (`retention_days`)", "Guardrails"),
    ("put", "/api/guardrails/findings/settings"): op("Set the findings settings", "Guardrails",
        desc="`retention_days`: days findings are kept (0 keeps them).",
        body={"type": "object",
              "properties": {"retention_days": {"type": "integer", "minimum": 0, "maximum": 3650}}}),
    ("get", "/api/guardrails/templates/{name}"): op("Get a built-in template (pii | secrets-rules)", "Guardrails",
        params=[{"name": "name", "in": "path", "required": True, "schema": {"type": "string"}}]),
    ("get", "/api/guardrails/{provider}"): op("List profiles of one provider type (Bifrost-compatible)", "Guardrails", params=[PROVIDER]),
    ("post", "/api/guardrails/{provider}"): op("Create a profile of one provider type (Bifrost-compatible)", "Guardrails", params=[PROVIDER], body={"type": "object"}),
    ("put", "/api/guardrails/{provider}"): op("Update a profile (id in body, Bifrost-compatible)", "Guardrails", params=[PROVIDER], body={"type": "object"}),
    ("delete", "/api/guardrails/{provider}"): op("Delete a profile (id in body, Bifrost-compatible)", "Guardrails", params=[PROVIDER]),
    ("post", "/api/guardrails/{provider}/verify"): op("Verify a profile configuration", "Guardrails", params=[PROVIDER], body={"type": "object"}),
    ("get", "/api/async-jobs"): op("List async inference jobs", "Async Inference",
        desc="Live (not expired) jobs, newest first. Results are omitted; fetch one job for its result.",
        params=[{"name": n, "in": "query", "schema": {"type": t}} for n, t in
                [("status", "string"), ("request_type", "string"), ("virtual_key_id", "string"), ("limit", "integer"), ("offset", "integer")]],
        resp={"type": "object", "properties": {"jobs": {"type": "array", "items": {"type": "object"}}, "count": {"type": "integer"},
              "total_count": {"type": "integer"}, "limit": {"type": "integer"}, "offset": {"type": "integer"}}}),
    ("get", "/api/async-jobs/{id}"): op("Get an async inference job (with result or error)", "Async Inference", params=[ID]),
    ("delete", "/api/async-jobs/{id}"): op("Delete an async inference job", "Async Inference", params=[ID]),
    ("get", "/openapi.json"): op("This OpenAPI document", "Meta"),
    ("get", "/metrics"): op("Prometheus metrics (text format)", "Observability"),
    ("get", "/health"): op("Health check", "Meta"),
    ("get", "/api/pricing/status"): op("Datasheet sync status (source, rows, last sync, last error)", "Models"),
    ("put", "/api/models/catalog"): op(
        "Set editorial attributes on catalog models", "Models",
        desc="Body: [{model, provider, additional_attributes: {k: v}}]; an empty map clears. 204 on success; "
             "400 when a (model, provider) has no datasheet row.",
        body={"type": "array", "items": {"type": "object"}}),
}


def prune_components(spec):
    """Keep only component entries reachable from the paths."""
    comps = spec.get("components", {})
    keep = set()
    stack = [spec["paths"]]
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            ref = node.get("$ref")
            if isinstance(ref, str) and ref.startswith("#/components/") and ref not in keep:
                keep.add(ref)
                _, _, kind, name = ref.split("/", 3)
                target = comps.get(kind, {}).get(name)
                if target is not None:
                    stack.append(target)
            stack.extend(node.values())
        elif isinstance(node, list):
            stack.extend(node)
    for kind in list(comps):
        comps[kind] = {n: v for n, v in comps[kind].items() if f"#/components/{kind}/{n}" in keep}
        if not comps[kind]:
            del comps[kind]


# Bifrost operation docs that describe behavior OpenGuardrails does not have.
DESCRIPTION_OVERRIDES = {
    ("put", "/api/providers/{provider}"): (
        "Updates a provider's configuration. Only the top-level blocks present in the body are "
        "changed (`keys`, `network_config`, `custom_provider_config`, …); an explicit `null` clears "
        "a block. Secrets sent back in their redacted form keep the stored value. Provider and key "
        "changes reload the gateway immediately."
    ),
}


SPAN_DESC = ("`span` (OpenGuardrails extension, TypeSafe System One `span`) marks the substrings of the "
             "state that match the instructions; answered with `spans`.")
SPAN_SCHEMA = {
    "type": "array",
    "description": "Span answers (OpenGuardrails extension): each `path` is a JSON pointer to a string in the state, `start`/`end` are character offsets.",
    "items": {"type": "object", "required": ["path", "start", "end", "text"], "properties": {
        "path": {"type": "string"}, "start": {"type": "integer"}, "end": {"type": "integer"},
        "text": {"type": "string"}, "confidence": {"type": "number"}}},
}


def decision_extensions(spec):
    """OpenGuardrails additions to Bifrost's decision schemas: the `span` type."""
    schemas = spec.get("components", {}).get("schemas", {})
    for name, field in [("DecisionQuestion", "type"), ("DecisionMapQuestion", "kind"), ("DecisionMapAnswer", "kind")]:
        prop = schemas.get(name, {}).get("properties", {}).get(field)
        if prop and "span" not in prop.get("enum", []):
            prop["enum"] = prop["enum"] + ["span"]
            prop["description"] = prop.get("description", "") + " " + SPAN_DESC
    answer = schemas.get("DecisionAnswer", {}).get("properties")
    if answer is not None:
        answer["spans"] = SPAN_SCHEMA


# ------------------------------------------------------------------ governance (org, RBAC, identity)
def _p(name):
    return {"name": name, "in": "path", "required": True, "schema": {"type": "string"}}


def _obj(props, required=None):
    o = {"type": "object", "properties": props}
    if required:
        o["required"] = required
    return o


S, B, I, ARR = {"type": "string"}, {"type": "boolean"}, {"type": "integer"}, {"type": "array", "items": {"type": "string"}}
BUDGET_LINE = _obj({"max_limit": {"type": "number"}, "reset_duration": {"type": "string", "enum": ["1h", "1d", "1w", "1M", "1Q", "1Y"]},
                    "reset_config": {"type": "object", "description": "{quarter_start_month} for 1Q"}}, ["max_limit", "reset_duration"])
RATE = _obj({"token_max_limit": I, "token_reset_duration": S, "request_max_limit": I, "request_reset_duration": S})
USER_BODY = _obj({"email": S, "name": S, "role_id": S, "password": {"type": "string", "description": "Local sign-in password (min 8)"},
                  "team_ids": ARR, "business_unit_ids": ARR, "is_service_account": B, "active": {"type": "boolean", "description": "false signs the user out"}})
PROFILE_BODY = _obj({
    "name": S, "description": S, "is_active": B, "allow_all_providers": B, "calendar_aligned": B,
    "provider_configs": {"type": "array", "items": _obj({"provider_name": S, "all_models_allowed": B, "allowed_models": ARR,
                                                           "blacklisted_models": ARR, "budgets": {"type": "array", "items": BUDGET_LINE},
                                                           "rate_limit": RATE, "model_budgets": {"type": "array", "items": {"type": "object"}}})},
    "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE,
    "mcp_configs": {"type": "array", "items": _obj({"mcp_client_id": S, "tools_to_execute": ARR})},
    "virtual_mcps": {"type": "array", "items": {"type": "object"}}, "relay_grants": {"type": "array", "items": _obj({"relay_name": S})},
    "auto_rotation_interval": {"type": "string", "description": "e.g. 30d or 12h (1h–365d); empty turns rotation off"}, "next_rotation_at": S})
ROLE_BODY = _obj({"name": S, "description": S,
                  "dac": {"type": "string", "enum": ["own-data", "team-data", "business-unit-data", "customer-data", "all-data"]},
                  "entity_dac": {"type": "object", "description": "Per-resource scope override, e.g. {\"Logs\": \"team-data\"}"},
                  "permissions": {"type": "array", "items": _obj({"resource": S, "operation": S})},
                  "permission_ids": {"type": "array", "items": I}})
OVERRIDE = _obj({"amount": {"type": "number"}, "mode": {"type": "string", "enum": ["cycles", "forever"]}, "cycles": I}, ["amount"])
RULE_ID = _obj({"attribute": S, "value": {"type": "string", "description": "exact (case-insensitive), * or a pattern with ${*}"},
                "attributeType": {"type": "string", "enum": ["user", "group"]}})
IDENTITY_BODY = _obj({
    "enabled": {"type": "boolean", "description": "OIDC single sign-on"},
    "provider": {"type": "string", "enum": ["okta", "entra", "keycloak", "zitadel", "google", "auth0", "generic"]},
    "default_role_id": {"type": ["string", "null"], "description": "Role for users signing in for the first time; null refuses users an admin has not added"},
    "scim_enabled": {"type": "boolean", "description": "Inbound SCIM 2.0 at /scim/v2"},
    "trusted_networks": {"type": "array", "items": _obj({"cidr": S, "description": S})},
    "config": _obj({"clientId": S, "clientSecret": {"type": "string", "description": "send \"<redacted>\" to keep the stored value"},
                    "audience": S, "issuerUrl": S, "tenantId": S, "cloud": S, "serverUrl": S, "realm": S, "domain": S, "scopes": S,
                    "teamIdsField": S, "rolesField": S, "userIdField": S, "redirectUri": S,
                    "attributeRoleMappings": {"type": "array", "items": RULE_ID},
                    "roleResolutionStrategy": {"type": "string", "enum": ["highestPermissionCount", "order"]},
                    "attributeTeamMappings": {"type": "array", "items": RULE_ID},
                    "attributeBusinessUnitMappings": {"type": "array", "items": RULE_ID},
                    "attributeAccessProfileMappings": {"type": "array", "items": RULE_ID},
                    "claimsSyncMode": {"type": "string", "enum": ["both", "scim"]}, "minSessionDuration": S,
                    "claimScimAttributes": {"type": "object"}})})
UID, BID, TID, CID, AID, RID, VID = _p("user_id"), _p("bu_id"), _p("team_id"), _p("customer_id"), _p("id"), _p("role_id"), _p("vk_id")
G, AP, RB, ID_TAG, SC = "Governance: users", "Governance: access profiles", "Governance: RBAC", "Governance: identity", "SCIM 2.0"
DAC = "Lists are filtered by the caller's data access scope; out-of-scope ids answer 404."

GOVERNANCE_EXTRA = {
    ("get", "/api/governance/users"): op("List users", G, DAC + " Query: search, role_id, team_id, business_unit_id, limit (≤500, default 20), offset."),
    ("post", "/api/governance/users"): op("Create a user", G, "409 on a duplicate email (case-insensitive).", body=USER_BODY),
    ("get", "/api/governance/users/me"): op("The signed-in user (or the user being viewed as)", G),
    ("get", "/api/governance/users/me/permissions"): op("The caller's permissions", G,
        "{permissions: {Resource: {Operation: bool}}, role_dac, entity_dac, is_local_admin}. Needs no permission."),
    ("get", "/api/governance/users/me/limits"): op("The caller's budgets and rate limits", G, "Personal access profiles and every team, business unit and customer above them."),
    ("get", "/api/governance/users/me/vk-creation-policy"): op("What creating a virtual key does for the caller", G,
        "Members without VirtualKeys CreateStandalone get a key of their own, governed by their access profile."),
    ("post", "/api/governance/users/view-as"): op("Start viewing as a user (audited)", G,
        "Then send header X-OGR-View-As: <user id> (alias X-Bifrost-View-As) on GET requests. Needs Users ViewAs; refused for API keys; read-only.",
        body=_obj({"user_id": S}, ["user_id"])),
    ("get", "/api/governance/users/email/{email}"): op("Find a user by email", G, params=[_p("email")]),
    ("get", "/api/governance/users/{user_id}"): op("Get a user", G, params=[UID]),
    ("put", "/api/governance/users/{user_id}"): op("Update a user", G, params=[UID], body=USER_BODY),
    ("delete", "/api/governance/users/{user_id}"): op("Delete a user (keys, profiles, memberships, sessions)", G, params=[UID]),
    ("put", "/api/governance/users/{user_id}/role"): op("Set a user's role", G, "Role-granted access profiles follow.", params=[UID], body=_obj({"role_id": S})),
    ("get", "/api/governance/users/{user_id}/teams"): op("A user's teams ({id, name, source, synced})", G, params=[UID]),
    ("put", "/api/governance/users/{user_id}/teams"): op("Replace a user's manual team memberships", G, params=[UID], body=_obj({"team_ids": ARR})),
    ("get", "/api/governance/users/{user_id}/business-units"): op("A user's business units", G, params=[UID]),
    ("put", "/api/governance/users/{user_id}/business-units"): op("Replace a user's manual business-unit memberships", G, params=[UID], body=_obj({"business_unit_ids": ARR})),
    ("get", "/api/governance/users/{user_id}/customers"): op("Customers a user reaches, and through which team or business unit", G, params=[UID]),
    ("get", "/api/governance/users/{user_id}/virtual-keys"): op("Virtual keys a user owns", G, params=[UID]),
    ("get", "/api/governance/users/{user_id}/limits"): op("A user's budgets and rate limits", G, params=[UID]),
    ("get", "/api/governance/users/{user_id}/access-profiles"): op("A user's access-profile copies with live counters", AP, params=[UID]),
    ("post", "/api/governance/users/{user_id}/access-profiles"): op("Assign an access profile to a user", AP,
        "The user gets their own copy and counters; a user without a key is issued one.", params=[UID],
        body=_obj({"access_profile_id": S, "access_profile_name": S})),
    ("delete", "/api/governance/users/{user_id}/access-profiles/{copy_id}"): op("Remove a user's access profile", AP,
        "409 when it comes from the user's role or an identity-provider mapping. Removing the last one removes the user's keys.", params=[UID, _p("copy_id")]),
    ("put", "/api/governance/users/{user_id}/access-profiles/{copy_id}/budgets/{budget_id}/override"): op("Raise a user's profile budget temporarily", AP,
        params=[UID, _p("copy_id"), _p("budget_id")], body=OVERRIDE),
    ("delete", "/api/governance/users/{user_id}/access-profiles/{copy_id}/budgets/{budget_id}/override"): op("Clear a budget override", AP,
        params=[UID, _p("copy_id"), _p("budget_id")]),
    ("get", "/api/governance/teams/{team_id}/members"): op("Team members", G, params=[TID]),
    ("post", "/api/governance/teams/{team_id}/members"): op("Add a team member", G, params=[TID], body=_obj({"user_id": S}, ["user_id"])),
    ("delete", "/api/governance/teams/{team_id}/members/{user_id}"): op("Remove a team member", G, params=[TID, UID]),
    ("get", "/api/governance/teams/{team_id}/customers"): op("Customers a team serves", G, params=[TID]),
    ("post", "/api/governance/teams/{team_id}/customers"): op("Link a team to a customer", G, params=[TID], body=_obj({"customer_id": S}, ["customer_id"])),
    ("delete", "/api/governance/teams/{team_id}/customers/{customer_id}"): op("Unlink a team from a customer", G, params=[TID, CID]),
    ("get", "/api/governance/business-units"): op("List business units", G, DAC + " Query: search, customer_id, limit, offset."),
    ("post", "/api/governance/business-units"): op("Create a business unit", G, body=_obj({"name": S, "customer_ids": ARR,
        "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE, "calendar_aligned": B}, ["name"])),
    ("get", "/api/governance/business-units/{bu_id}"): op("Get a business unit", G, params=[BID]),
    ("put", "/api/governance/business-units/{bu_id}"): op("Update a business unit", G,
        "Names cannot change. 409 when sending budgets or a rate limit while an access profile governs it.", params=[BID],
        body=_obj({"customer_ids": ARR, "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE, "calendar_aligned": B, "reset_budget_usage": B})),
    ("delete", "/api/governance/business-units/{bu_id}"): op("Delete a business unit (memberships, profile, limits; keys become unowned)", G, params=[BID]),
    ("get", "/api/governance/business-units/{bu_id}/users"): op("Business-unit members", G, params=[BID]),
    ("post", "/api/governance/business-units/{bu_id}/users"): op("Add a business-unit member", G, params=[BID], body=_obj({"user_id": S}, ["user_id"])),
    ("delete", "/api/governance/business-units/{bu_id}/users/{user_id}"): op("Remove a business-unit member", G, params=[BID, UID]),
    ("get", "/api/governance/business-units/{bu_id}/customers"): op("Customers a business unit serves", G, params=[BID]),
    ("post", "/api/governance/business-units/{bu_id}/customers"): op("Link a business unit to a customer", G, params=[BID], body=_obj({"customer_id": S}, ["customer_id"])),
    ("delete", "/api/governance/business-units/{bu_id}/customers/{customer_id}"): op("Unlink a business unit from a customer", G, params=[BID, CID]),
    ("get", "/api/governance/virtual-keys/{vk_id}/users"): op("The user who owns a virtual key", G, params=[VID]),
    ("post", "/api/governance/virtual-keys/{vk_id}/users"): op("Make a user the key's owner", G, "A key has one owner: any team, business unit or customer owner is cleared.",
        params=[VID], body=_obj({"user_ids": ARR, "preserve_usage": B}, ["user_ids"])),
    ("delete", "/api/governance/virtual-keys/{vk_id}/users/{user_id}"): op("Remove a key's user owner", G, params=[VID, UID]),
    ("get", "/api/governance/api-keys"): op("List personal API keys", G, "Values are never returned after creation."),
    ("post", "/api/governance/api-keys"): op("Create a personal API key (ogr-ak-…, returned once)", G,
        "Acts as its user (Authorization: Bearer ogr-ak-…). The local admin passes user_id.", body=_obj({"name": S, "user_id": S, "expires_at": S})),
    ("delete", "/api/governance/api-keys/{id}"): op("Delete a personal API key", G, params=[AID]),
    ("get", "/api/governance/audit-logs"): op("Audit events (newest first)", G, "Query: action, resource_id, limit, offset."),
    ("get", "/api/governance/access-profiles"): op("List access profiles", AP, "Query: search, is_active, limit, offset."),
    ("post", "/api/governance/access-profiles"): op("Create an access profile", AP, "409 on a duplicate name.", body=PROFILE_BODY),
    ("get", "/api/governance/access-profiles/{id}"): op("Get an access profile (id or name)", AP, params=[AID]),
    ("put", "/api/governance/access-profiles/{id}"): op("Update an access profile", AP,
        "Changes the template only; push them to holders with propagate.", params=[AID], body=PROFILE_BODY),
    ("delete", "/api/governance/access-profiles/{id}"): op("Delete an access profile (409 while held)", AP, params=[AID]),
    ("put", "/api/governance/access-profiles/{id}/activate"): op("Activate a profile and its copies", AP, params=[AID]),
    ("put", "/api/governance/access-profiles/{id}/deactivate"): op("Deactivate a profile and its copies", AP, params=[AID]),
    ("post", "/api/governance/access-profiles/{id}/clone"): op("Clone an access profile", AP, params=[AID], body=_obj({"name": S, "description": S})),
    ("post", "/api/governance/access-profiles/{id}/propagate"): op("Push template fields to holders' copies", AP,
        "Usage carries over where the reset window matches unless reset_usage.", params=[AID],
        body=_obj({"fields": {"type": "array", "items": {"type": "string", "enum": ["provider_configs", "budgets", "rate_limit", "virtual_mcps",
            "mcp_configs", "mcp_servers", "mcp_tool_overrides", "relay_grants"]}}, "user_ids": ARR, "dry_run": B, "reset_usage": B}, ["fields"])),
    ("post", "/api/governance/access-profiles/{id}/roles"): op("Grant a profile through roles", AP, params=[AID],
        body=_obj({"role_ids": ARR, "apply_to_existing": B}, ["role_ids"])),
    ("delete", "/api/governance/access-profiles/{id}/roles/{role_id}"): op("Stop granting a profile through a role", AP, params=[AID, RID]),
    ("get", "/api/governance/access-profiles/{id}/versions"): op("A profile's version history (newest first)", AP, params=[AID]),
    ("get", "/api/governance/rbac/roles"): op("List roles", RB),
    ("post", "/api/governance/rbac/roles"): op("Create a role", RB, body=ROLE_BODY),
    ("get", "/api/governance/rbac/roles/{id}"): op("Get a role", RB, params=[AID]),
    ("put", "/api/governance/rbac/roles/{id}"): op("Update a role", RB, "System roles cannot be renamed; you cannot remove RBAC Update from your own role.",
        params=[AID], body=ROLE_BODY),
    ("delete", "/api/governance/rbac/roles/{id}"): op("Delete a custom role (409 while assigned)", RB, params=[AID]),
    ("get", "/api/governance/rbac/roles/{id}/permissions"): op("A role's permissions", RB, params=[AID]),
    ("put", "/api/governance/rbac/roles/{id}/permissions"): op("Replace a role's permissions", RB, params=[AID],
        body=_obj({"permissions": {"type": "array", "items": _obj({"resource": S, "operation": S})}, "permission_ids": {"type": "array", "items": I}})),
    ("post", "/api/governance/rbac/roles/{id}/duplicate"): op("Duplicate a role", RB, params=[AID], body=_obj({"name": S})),
    ("get", "/api/governance/rbac/resources"): op("Resources, their operations and DAC support", RB),
    ("get", "/api/governance/rbac/operations"): op("Operations", RB),
    ("get", "/api/governance/rbac/permissions"): op("Every permission with its id, and the DAC scopes", RB),
    ("get", "/api/governance/identity"): op("Identity provider configuration (secrets redacted)", ID_TAG,
        "Includes the OIDC callback URL and the SCIM base URL to give the identity provider."),
    ("put", "/api/governance/identity"): op("Save the identity provider configuration and mapping rules", ID_TAG, body=IDENTITY_BODY),
    ("post", "/api/governance/identity/verify"): op("Check the provider (discovery and JWKS)", ID_TAG, body=IDENTITY_BODY),
    ("post", "/api/governance/identity/scim-token"): op("Issue the SCIM bearer token (returned once; replaces the old one)", ID_TAG),
    ("post", "/api/governance/identity/preview"): op("Preview what the current rules change for existing users", ID_TAG,
        "Up to 50 users; pass user_id to check one person.", body=_obj({"user_id": S, "keep_missing": B})),
    ("post", "/api/governance/identity/reconcile"): op("Apply the current rules to existing synced users", ID_TAG,
        "Uses the data stored at the last sign-in or SCIM push. 409 when rules_version (from preview) is stale.",
        body=_obj({"keep_missing": B, "rules_version": S})),
    ("get", "/api/session/oidc/status"): op("Whether single sign-on is enabled (public)", ID_TAG),
    ("get", "/api/session/oidc/login"): op("Start single sign-on (redirects to the identity provider)", ID_TAG,
        "Query: redirect (a path to return to).", params=[{"name": "redirect", "in": "query", "schema": S}]),
    ("get", "/api/session/oidc/callback"): op("Single sign-on callback (the identity provider redirects here)", ID_TAG),
}
for _seg, _tag in [("teams", "team"), ("business-units", "business unit"), ("customers", "customer")]:
    _base = f"/api/governance/{_seg}/{{id}}/access-profile"
    GOVERNANCE_EXTRA.update({
        ("get", _base): op(f"The access profile governing a {_tag}", AP, params=[AID]),
        ("post", _base): op(f"Attach an access profile to a {_tag}", AP,
            "409 entity_has_legacy_limits when it still has its own budgets or rate limit: migrate first.", params=[AID],
            body=_obj({"access_profile_id": S, "access_profile_name": S})),
        ("delete", _base): op(f"Detach a {_tag}'s access profile", AP, "Query virtual_keys=delete|preserve (default preserve).", params=[AID]),
        ("post", _base + "/migrate"): op(f"Move a {_tag}'s legacy budgets and rate limit onto a new access profile", AP,
            "Current spend carries over.", params=[AID],
            body=_obj({"dry_run": B, "access_profile_name": S, "providers": {"description": "'all' (default), 'none' or a list of provider names"}})),
        ("put", _base + "/budgets/{budget_id}/override"): op(f"Raise a {_tag} profile budget temporarily", AP, params=[AID, _p("budget_id")], body=OVERRIDE),
        ("delete", _base + "/budgets/{budget_id}/override"): op("Clear a budget override", AP, params=[AID, _p("budget_id")]),
    })
SCIM_USER = _obj({"userName": S, "name": {"type": "object"}, "displayName": S, "emails": {"type": "array", "items": {"type": "object"}},
                  "active": B, "externalId": S, "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User": {"type": "object"}})
SCIM_DESC = "Authorization: Bearer <SCIM token>. Writes re-evaluate the user's role, memberships and access profiles."
for _path, _ops in {
    "/scim/v2/ServiceProviderConfig": {"get": "SCIM service provider configuration"},
    "/scim/v2/ResourceTypes": {"get": "SCIM resource types"},
    "/scim/v2/Schemas": {"get": "SCIM schemas"},
    "/scim/v2/Users": {"get": "List SCIM users (filter: userName|externalId|emails.value eq \"…\")", "post": "Provision a user"},
    "/scim/v2/Users/{id}": {"get": "Get a SCIM user", "put": "Replace a user", "patch": "Patch a user (active:false deprovisions)", "delete": "Delete a user"},
    "/scim/v2/Groups": {"get": "List SCIM groups (filter: displayName|externalId eq \"…\")", "post": "Create a group"},
    "/scim/v2/Groups/{id}": {"get": "Get a group", "put": "Replace a group", "patch": "Patch a group's members", "delete": "Delete a group"},
}.items():
    for _m, _s in _ops.items():
        GOVERNANCE_EXTRA[(_m, _path)] = op(_s, SC, SCIM_DESC, params=[AID] if "{id}" in _path else None,
                                           body=SCIM_USER if _m in ("post", "put") and "Users" in _path else ({"type": "object"} if _m in ("post", "put", "patch") else None))
# Projects (transports/ogr-http/src/handlers/projects.rs).
PJ, PID, MID = "Governance: projects", _p("project_id"), _p("member_id")
PROJECT_BODY = _obj({
    "name": {"type": "string", "description": "Globally unique; what x-ogr-project-name names"}, "description": S,
    "is_active": B, "expires_at": {"type": ["string", "null"], "description": "RFC3339; null never expires"},
    "membership_mode": {"type": "string", "enum": ["explicit", "open"], "description": "explicit (default): only the roster; open: every caller"},
    "access_rule": {"type": "string", "enum": ["intersect", "union"], "description": "Required on create. intersect narrows the caller (Restrict), union extends (Extend)"},
    "accounting_mode": {"type": "string", "enum": ["both", "project_only", "principal_only"], "description": "Whose budgets are charged (default both)"},
    "split_policy": {"type": "string", "enum": ["none", "equal"], "description": "equal gives every member an equal slice of every cap"},
    "calendar_aligned": B,
    "disable_content_logging": {"type": ["boolean", "null"], "description": "null inherits; true keeps content out of logs; false stores it"},
    "provider_configs": {"type": "array", "items": _obj({
        "provider_name": S, "all_models_allowed": B,
        "allowed_models": {"type": "array", "items": S, "description": "[\"*\"] = all; regex:<RE2> matches the whole name, case-insensitively"},
        "blacklisted_models": ARR, "key_ids": {"type": "array", "items": S, "description": "[\"*\"] (default) = all keys; [] = none"},
        "weight": {"type": "number"}, "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE,
        "model_budgets": {"type": "array", "items": _obj({"model": S, "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE})}},
        ["provider_name"])},
    "budgets": {"type": "array", "items": BUDGET_LINE}, "rate_limit": RATE,
    "mcp_configs": {"type": "array", "items": _obj({"mcp_client_id": S, "mcp_client_name": S, "tools_to_execute": ARR})},
    "virtual_mcps": {"type": "array", "items": _obj({"virtual_mcp_id": S, "virtual_mcp_name": S})},
    "relay_grants": {"type": "array", "items": _obj({"relay_name": S})},
    "reset_budget_usage": {"type": "boolean", "description": "Update only: clear spend on the budgets the body restates by id"}})
PROJECT_USE = ("A request opts in with header x-ogr-project-id or x-ogr-project-name (Bifrost's x-bf-project-* too). "
               "Unknown or not admitting the caller: 403 access_blocked. ")
GOVERNANCE_EXTRA.update({
    ("get", "/api/governance/projects"): op("List projects", PJ,
        DAC + " A user also sees projects they belong to. Query: search, is_active, limit (≤100, default 25), offset or page."),
    ("post", "/api/governance/projects"): op("Create a project", PJ,
        PROJECT_USE + "409 on a duplicate name. Members are added separately.", body=PROJECT_BODY),
    ("get", "/api/governance/projects/{project_id}"): op("Get a project (id or name) with live counters", PJ, params=[PID]),
    ("put", "/api/governance/projects/{project_id}"): op("Update a project", PJ,
        "Read-then-patch: omitted fields stay, null clears. Budget lines are matched by id.", params=[PID], body=PROJECT_BODY),
    ("delete", "/api/governance/projects/{project_id}"): op("Delete a project (members, budgets and spend; logs keep the attribution)", PJ, params=[PID]),
    ("get", "/api/governance/projects/{project_id}/members"): op("A project's roster with each member's caps", PJ,
        "Limited to the members the caller's data scope covers.", params=[PID]),
    ("post", "/api/governance/projects/{project_id}/members"): op("Add members", PJ,
        "Users one by one, or a team's current roster. Under an equal split every slice is redivided (synchronously).", params=[PID],
        body=_obj({"members": {"type": "array", "items": _obj({"user_id": S}, ["user_id"])}, "user_ids": ARR, "user_id": S,
                   "team_id": {"type": "string", "description": "Snapshot the team's current members"}})),
    ("put", "/api/governance/projects/{project_id}/members/{member_id}"): op("Cap one member by hand", PJ,
        "Only under split_policy none (409 otherwise). The body is the member's complete statement of caps. member_id may be the user id.",
        params=[PID, MID], body=_obj({
            "budget_shares": {"type": "array", "items": _obj({"source_budget_id": S, "share_value": {"type": "number"},
                                                               "share_type": {"type": "string", "enum": ["percent", "amount"]}})},
            "rate_limit_shares": {"type": "array", "items": _obj({"source_rate_limit_id": S, "token_share": {"type": "number"},
                                                                   "token_share_type": {"type": "string", "enum": ["percent", "amount"]},
                                                                   "request_share": {"type": "number"},
                                                                   "request_share_type": {"type": "string", "enum": ["percent", "amount"]}})}})),
    ("delete", "/api/governance/projects/{project_id}/members/{member_id}"): op("Remove a member (and their caps)", PJ, params=[PID, MID]),
    ("get", "/api/governance/users/{user_id}/projects"): op("Projects a user belongs to", PJ, params=[UID]),
})
CLUSTER_TAG = "Cluster"
CLUSTER_DESC = ("Clustering: this node's view of the mesh. Without clustering "
                "configured the answers report `enabled: false`, `cluster_health: STANDALONE`.")
_NODE = _obj({"node_id": S, "region": S, "address": S, "state": {"type": "string", "enum": ["joining", "alive", "suspect", "dead", "left"]},
              "version": S, "capabilities": {"type": "array", "items": S}, "last_seen": {"type": ["string", "null"]},
              "rtt_ms": {"type": ["integer", "null"]}, "is_self": B, "is_leader": B, "is_regional_leader": B,
              "last_error": {"type": ["string", "null"]}})
_CLUSTER_STATUS = _obj({"enabled": B, "mode": S, "node_id": S, "region": S, "version": S,
                        "cluster_health": {"type": "string", "enum": ["HEALTHY", "DEGRADED", "NOT_HEALTHY", "STANDALONE"]},
                        "members": {"type": "integer"}, "healthy_members": {"type": "integer"}, "leader": S,
                        "regional_leader": {"type": ["string", "null"]}, "is_leader": B, "reason": S})
GOVERNANCE_EXTRA.update({
    ("get", "/api/cluster/status"): op("Cluster health and leaders", CLUSTER_TAG, CLUSTER_DESC, resp=_CLUSTER_STATUS),
    ("get", "/api/cluster/nodes"): op("Cluster topology: every known node", CLUSTER_TAG, CLUSTER_DESC,
        resp=_obj({"nodes": {"type": "array", "items": _NODE}, "seeds": {"type": "array", "items": S}, "status": _CLUSTER_STATUS})),
    ("get", "/api/cluster/diagnostics"): op("Replication, usage sharing, discovery, leader tasks and recent events", CLUSTER_TAG,
        "Counters since start, the last anti-entropy round, the last probe (`last_run`) and up to 200 recent events."),
    ("post", "/api/cluster/diagnostics"): op("Probe every peer now", CLUSTER_TAG,
        "Sends a signed no-op to each peer that advertises `ack:v1` and reports reachability, round-trip time and whether "
        "its replicated config matches this node's (digest). Changes nothing. 409 when clustering is not running."),
    ("get", "/api/cluster/config"): op("The cluster_config block and the values in effect", CLUSTER_TAG,
        "From config.json (restart to change); the secret is redacted."),
})
EXTRA.update(GOVERNANCE_EXTRA)

# First run (builder or enterprise) and the built-in Ngila provider.
_NGILA_KEY = _obj({"provider": S, "model": S, "model_name": S, "ready": B,
                   "key_source": {"type": "string", "enum": ["env", "pasted", "none"]}, "console_url": S})
EXTRA.update({
    ("post", "/api/session/setup"): op(
        "First run: builder or enterprise", "Session",
        "`builder`: dashboard login and inference auth off (a builder's own machine). `enterprise`: sets the first "
        "admin (username, password of at least 8 characters), turns dashboard auth and enforce_auth_on_inference on, "
        "and signs the admin in (session cookie). Open while dashboard auth is off; afterwards it needs an admin "
        "credential. `GET /api/session/is-auth-enabled` reports `deployment_mode` and `setup_required`.",
        body=_obj({"mode": {"type": "string", "enum": ["builder", "enterprise"]}, "username": S, "password": S}, ["mode"]),
        resp=_obj({"deployment_mode": S, "token": S})),
    ("get", "/api/providers/ngila/api-key"): op(
        "Ngila API key status", "Providers",
        "The built-in Ngila provider serves Ngila-Judge (`ngila/ngila-judge`), which routing and guardrails ask by "
        "default; it cannot be deleted. key_source: env (env.NGILA_API_KEY), pasted, none. Get a key at console_url "
        "(Google sign-in).", resp=_NGILA_KEY),
    ("put", "/api/providers/ngila/api-key"): op(
        "Set the Ngila API key", "Providers", "An empty value goes back to env.NGILA_API_KEY.",
        body=_obj({"value": S}, ["value"]), resp=_NGILA_KEY),
})

# ------------------------------------------------------------------ branding
BRANDING_STATE = {"type": "object", "properties": {
    "enabled": {"type": "boolean", "description": "A custom logo or icon is set."},
    "has_logo": {"type": "boolean"}, "has_icon": {"type": "boolean"},
    "logo_url": {"type": "string", "description": "Content-versioned image URL; absent when the default is in use."},
    "icon_url": {"type": "string"}, "updated_at": {"type": "string"}}}
BRANDING_IMAGE = ("Base64 image data or a data: URI (PNG, JPEG, WebP, GIF or SVG, at most 512 KB). "
                  "Omit to keep the stored image; an empty string restores the default.")
EXTRA.update({
    ("get", "/api/branding"): op("Get the console branding", "Branding",
        "White-labeling: the custom logo and icon, if any. Public (the login page reads it).", resp=BRANDING_STATE),
    ("put", "/api/branding"): op("Set a custom logo and/or icon", "Branding", "Needs Settings:Update.",
        body={"type": "object", "properties": {"logo": {"type": "string", "description": BRANDING_IMAGE},
              "logo_mime": {"type": "string", "description": "Image type when `logo` is plain base64."},
              "icon": {"type": "string", "description": BRANDING_IMAGE},
              "icon_mime": {"type": "string", "description": "Image type when `icon` is plain base64."}}},
        resp=BRANDING_STATE),
    ("delete", "/api/branding"): op("Restore the default logo and icon", "Branding", "Needs Settings:Update.", resp=BRANDING_STATE),
    ("get", "/api/branding/{slot}"): op("Get the custom logo or icon image", "Branding",
        "Public. Served with its image type; cached for a year when `v` names the current version.",
        params=[{"name": "slot", "in": "path", "required": True, "schema": {"type": "string", "enum": ["logo", "icon"]}},
                {"name": "v", "in": "query", "schema": {"type": "string"}}]),
})

# ------------------------------------------------------------------ adaptive routing
AR = "Adaptive Routing"
AR_SETTINGS = _obj({
    "direction_selection_enabled": {"type": "boolean", "description": "Adaptive Provider Selection (default on)"},
    "route_selection_enabled": {"type": "boolean", "description": "Adaptive Key Selection (default on); off = key weights"},
    "append_fallbacks_to_pinned": {"type": "boolean", "description": "Add healthy providers as fallbacks to requests that name one"},
    "reroute_failed_directions": {"type": "boolean", "description": "Redirect requests whose named provider fails for the model"},
    "reroute_target": {"type": "string", "enum": ["pool", "fallbacks"], "description": "pool = best healthy provider; fallbacks = first own fallback not failing"},
    "prune_failed_fallbacks": {"type": "boolean", "description": "Drop failing providers from a request's own fallbacks"},
    "history_enabled": {"type": "boolean", "description": "Record health over time and incidents"},
    "history_retention_days": {"type": "integer", "minimum": 1, "maximum": 30},
    "snapshot_persist_interval_seconds": {"type": "integer", "minimum": 5, "maximum": 86400},
}, ["history_retention_days", "snapshot_persist_interval_seconds"])
AR_WINDOW = [{"name": n, "in": "query", "required": False, "schema": {"type": t}, "description": d} for n, t, d in [
    ("from", "integer", "Window start, unix ms (default: 1 hour before `to`; incidents: 24 hours)"),
    ("to", "integer", "Window end, unix ms (default: now)"),
    ("provider", "string", "Only this provider"), ("model", "string", "Only this model")]]
HOLD = _obj({"provider": S, "key_id": S, "key_name": S, "model": {"type": ["string", "null"], "description": "null: every model of the key"},
             "reason": {"type": "string", "enum": ["credential", "quota", "model_access", "model_gone", "region_blocked", "rate_limit"]},
             "message": S, "since": I, "until": {"type": "integer", "description": "Next check (unix ms)"}, "checks": I, "rung": I,
             "wait_ms": I, "probing": B, "provider_hint": B, "from_peer": B})
EXTRA.update({
    ("get", "/api/adaptive-routing/config"): op("Adaptive routing settings", AR, resp=AR_SETTINGS),
    ("put", "/api/adaptive-routing/config"): op("Replace the adaptive routing settings", AR,
        "Send every field: a switch left out is turned off; the two numbers are required (400 when missing or out of range). "
        "Read first and send everything back with your change. Saved settings take precedence over config.json `load_balancer_config`.",
        body=AR_SETTINGS, resp=AR_SETTINGS),
    ("get", "/api/adaptive-routing/state"): op("Providers per model and their keys, now", AR,
        "State (healthy, degraded, failed; keys also recovering, unknown), score out of 100, traffic share and hold of every key that serves each model this node routed.",
        resp=_obj({"node": _obj({"id": S, "region": {"type": ["string", "null"]}}), "generated_at": I,
                   "providers": {"type": "array", "items": {"type": "object"}}, "holds": {"type": "array", "items": HOLD}})),
    ("get", "/api/adaptive-routing/holds"): op("Held keys", AR, "Keys a provider refused, out of rotation until a check serves.",
        resp=_obj({"holds": {"type": "array", "items": HOLD}})),
    ("post", "/api/adaptive-routing/conditions/clear"): op("Release held keys", AR,
        "`provider` + `key_id`: every hold of the key; add `model` for that model only (a whole-key hold, such as a rejected "
        "credential, is released only by naming the key without a model). No body: release every hold. Released keys recover with a reduced share.",
        body=_obj({"provider": S, "key_id": S, "model": S}), resp=_obj({"released": I, "message": S})),
    ("get", "/api/adaptive-routing/dashboard"): op("Adaptive routing figures and health over time", AR,
        "Figures for the window (incidents, requests saved, failed by cause, chosen by adaptive routing) and one row per provider·model "
        "with its keys, each split into `buckets` stretches with the worst state, held marks and sample coverage.",
        params=AR_WINDOW + [{"name": "buckets", "in": "query", "required": False, "schema": I},
                            {"name": "held_only", "in": "query", "required": False, "schema": B}]),
    ("get", "/api/adaptive-routing/score"): op("Routing score over time of a provider or key", AR,
        "Per-minute score out of 100 with its error, latency and load penalties and recovery boost. Needs provider and model; key_id for a key.",
        params=AR_WINDOW + [{"name": "key_id", "in": "query", "required": False, "schema": S}]),
    ("get", "/api/adaptive-routing/incidents"): op("Adaptive routing incidents", AR,
        "Problems adaptive routing saw (provider·model, key on a model, key on every model), with status needs_attention, mitigated, "
        "recovering, resolved, waiting_for_traffic or no_longer_observed. Filters: status, reason, scope, worst_state, q; sort: attention (default), newest, oldest, longest, shortest.",
        params=AR_WINDOW + [{"name": n, "in": "query", "required": False, "schema": S} for n in ("status", "reason", "scope", "worst_state", "q", "sort")]),
    ("get", "/api/adaptive-routing/incidents/{id}"): op("An adaptive routing incident", AR,
        "Overview, held key, figures, recent changes (key edits, removals, settings), nodes, events, what would help and the settings in effect.",
        params=[ID]),
})

def operation_id(method, path):
    words = [w for w in re.split(r"[/{}\-_.:]+", path) if w and w not in ("api", "v1", "v1beta")]
    return method + "".join(w[:1].upper() + w[1:] for w in words)


# Catch-all data-plane routes (registered with `any(..)` and `{*rest}`), documented
# under their Bifrost path.
DATA_PLANE = {
    "/relay/{endpoint}/{path}": {"get", "post", "put", "patch", "delete"},
}


def drop_setup_token(spec):
    """Bifrost gates the first admin account behind a setup token and asks for the
    current password to re-enable auth; OGR has neither (the first-run setup page
    sets the first admin password)."""
    schemas = spec.get("components", {}).get("schemas", {})
    req = schemas.get("UpdateConfigRequest", {})
    for part in req.get("properties", {}).get("auth_config", {}).get("allOf", []):
        for k in ("setup_token", "current_password"):
            part.get("properties", {}).pop(k, None)
    req.get("example", {}).get("auth_config", {}).pop("setup_token", None)
    schemas.get("IsAuthEnabledResponse", {}).get("properties", {}).pop("setup_token_configured", None)
    put = spec["paths"].get("/api/config", {}).get("put", {})
    put.get("responses", {}).pop("403", None)


def drop_warp(v):
    """Bifrost's log endpoints document Warp topic filters; OGR has no Warp."""
    if isinstance(v, dict):
        return {k: drop_warp(x) for k, x in v.items()
                if k != "topic_ids" and not (k == "topics" and isinstance(x, dict) and "Warp" in json.dumps(x))}
    if isinstance(v, list):
        return [drop_warp(x) for x in v if not (isinstance(x, dict) and x.get("name") == "topic_ids")]
    if isinstance(v, str) and "arp" in v:
        for old, new in WARP_PROSE:
            v = v.replace(old, new)
        assert "Warp" not in v and "warp_" not in v, v
    return v


WARP_PROSE = [
    (" such as log cost recalculation or Warp log indexing", " such as log cost recalculation"),
    ("Administrators only: the same callers that may manage Warp backfills.", "Administrators only."),
    ("`logs_recalculate_cost` or `warp_log_embedding_backfill`", "`logs_recalculate_cost`"),
]


# ------------------------------------------------------------------ signals
SIG_TAG = "Signals"
SIG_DESC = ("A signal is a named System-1 question about a request (predicate, choice, set or score). Routing rules read "
            "its answer as `signals.<name>` (choice: the chosen key, `<name>_p` its probability; predicate: a bool, "
            "`<name>_p` = P(true); score: the expected level index; set: the list of selected labels, `<name>_p` a map of "
            "every answered label's probability, so rules write `\"tools\" in signals.needs` or `signals.needs_p[\"tools\"] >= 0.4`). "
            "A set asks each label as its own predicate question (`signal:<name>:<label>`) in the same decision request, "
            "so every label has an independent probability: the labels whose probability reaches `threshold` are "
            "selected, the most probable first, at most `max_selected`; none selected is an empty list. A label the "
            "model did not answer (or below `min_confidence`) is unknown and absent from `<name>_p`; with no label "
            "selected and one unknown, the signal is unknown. Only signals that a routing rule or model router "
            "in the request's scope mentions are asked, in one decision request per (model, input window); input-phase "
            "system-one guardrails on the same model and messages ride on that call. Calls fail open: an error, a "
            "timeout or an answer below `min_confidence` leaves the signal absent (`has(signals.x)` is false). "
            "`complexity_tier` aliases the `complexity` signal when it exists.")
SIGNAL = {
    "type": "object",
    "properties": {
        "name": {"type": "string", "pattern": "^[a-z][a-z0-9_]*$", "maxLength": 64,
                 "description": "The CEL field name (`signals.<name>`); unique, never changes, must not end in `_p`."},
        "description": {"type": "string"},
        "question": {"type": "object", "properties": {
            "type": {"type": "string", "enum": ["predicate", "choice", "set", "score"]},
            "instructions": {"type": "string", "description": "The question, in plain language."},
            "choices": {"type": "array", "items": _obj({"key": S, "description": S}, ["key"]), "description": "choice: 2-20 options; set: 2-20 labels (each one predicate question of the call)."},
            "levels": {"type": "array", "items": _obj({"label": S, "description": S}), "description": "score: 2-10 levels, lowest first."},
            "criteria": _obj({"true": S, "false": S}),
        }, "required": ["type", "instructions"]},
        "min_confidence": {"type": "number", "minimum": 0, "maximum": 1, "description": "Below it the signal is unknown (default 0)."},
        "threshold": {"type": "number", "minimum": 0, "maximum": 1, "description": "predicate: P(true) >= threshold is true. set: a label is selected when its own probability reaches it. Default 0.5."},
        "max_selected": {"type": ["integer", "null"], "minimum": 1, "description": "set only: at most this many labels, the most probable first (default: no cap)."},
        "input": _obj({"turns": {"type": "integer", "minimum": 1, "maximum": 10, "description": "Latest user turns (and the assistant turns between them) the model sees; default 1."},
                       "include_system": {"type": "boolean"},
                       "media": {"type": "boolean", "description": "Also send the window's images and audio (default false). Ngila / TypeSafe get inline images and audio as assets (remote image URLs are not sent); other decision providers get image_url and audio input_file parts. Video is not sent."},
                       "scan": {"type": "boolean", "description": "A guard question: reads the user text as sent (not `client_config.routing_input`) and, past 8,192 tokens, in overlapping 8k-token scan windows (tail, head, then the middle; up to 32k tokens; one call per window, 4 in flight). Each signal keeps its most alarming window (a set: each label its own) and the scan stops at the first top answer. Default true for the jailbreak, pii and safety presets, else false."}}),
        "model": {"type": ["string", "null"], "description": "`provider/model`; null = the gateway's System-1 model (`client_config.system_one.default_model`, default `ngila/ngila-judge`)."},
        "timeout_ms": {"type": ["integer", "null"], "minimum": 100, "maximum": 60000, "description": "Per call; null = 5000 for ngila, 1500 otherwise."},
        "session": {"type": "string", "enum": ["turn", "sticky", "max"],
                    "description": "How the answer carries across a session's human turns: `turn` asks on every human turn, `sticky` "
                                   "answers once per session, `max` keeps the highest value the session reached (score level, choice "
                                   "position, true over false; a set: each label at its highest probability, selected again). Default `max` for score signals and the `complexity` preset, else `turn`. "
                                   "A tool loop always reuses the answers of the human turn it continues; a session is the complexity "
                                   "router's (session id header, per agent) and is forgotten after 24 h of inactivity. "
                                   "`x-ogr-signals-session: off` on a request asks afresh."},
        "stage": {"type": "string", "enum": ["request", "response"],
                  "description": "`request` (default): asked about the request before routing. `response`: asked about the model's answer "
                                 "(the latest user turn, tool results after it, the answer and its tool calls), after the upstream call, by the "
                                 "answer side (`ogr-looper`), one call per model with the escalate check and the system-one guardrail's answer "
                                 "questions; published in `signals.<name>` for output guardrail conditions and in the log's `ogr_signals` with "
                                 "`stage: response`. Requires `input.scan` and `input.media` false and `session: turn`. The `refusal` preset is a "
                                 "response signal. Lazy like the request stage: asked only when an output guardrail reads it (a rule condition or "
                                 "a detector) or with `always_ask`, and only about the answer that is served (an escalation's rejected answers "
                                 "get the check alone)."},
        "always_ask": {"type": "boolean", "default": False,
                       "description": "Response stage only: ask about every served answer even when no output guardrail reads the signal, "
                                      "for the log's `ogr_signals` (one System-1 call per answer)."},
        "enabled": {"type": "boolean"},
        "preset": {"type": "string", "description": "The preset it was created from."},
        "created_at": S, "updated_at": S,
    },
    "required": ["name", "question"],
}
SIGNAL_RESULT = _obj({
    "name": S, "known": B, "value": {"description": "Absent when unknown: a choice key, a bool, a number, or a set's selected labels."},
    "probabilities": {"type": "object", "additionalProperties": {"type": "number"}, "description": "set: every label's probability."},
    "probability": {"type": "number"}, "confidence": {"type": "number"}, "latency_ms": I, "model": S,
    "error": {"type": "string", "description": "The call failed (fail open)."},
    "reason": {"type": "string", "description": "Why the answer is unknown (e.g. below min_confidence)."},
})
SAMPLE = {"text": {"type": "string", "description": "The latest user message."},
          "messages": {"type": "array", "items": _obj({"role": S, "content": S}), "description": "A conversation instead of text."}}
SYSTEM_ONE_INFO = _obj({"default_model": S, "provider": S, "provider_ready": {"type": "boolean", "description": "Whether the System-1 model's provider is configured with a key (or needs none). Until then signals, system-one guardrails and decision routers fail open; get a Ngila API key at https://ngila.ai."}, "signup_url": S})
NAME = {"name": "name", "in": "path", "required": True, "schema": {"type": "string"}}
ANSWER_SAMPLE = {"type": "string", "description": "response-stage signals: the model's answer to judge (at most 64 KiB)."}
EXTRA.update({
    ("get", "/api/routing/signals"): op("List signals", SIG_TAG, SIG_DESC,
        resp=_obj({"signals": {"type": "array", "items": SIGNAL}, "count": I, "system_one": SYSTEM_ONE_INFO})),
    ("post", "/api/routing/signals"): op("Create a signal", SIG_TAG,
        "Send a whole signal, or `{\"preset\": \"<id>\", ...overrides}` to start from a preset. 409 when the name exists.",
        body={**SIGNAL, "required": [], "properties": {**SIGNAL["properties"], "preset": {"type": "string", "enum": ["complexity", "domain", "needs_reasoning", "needs_tools", "needs", "sensitive_data", "language", "reask", "jailbreak", "pii", "safety", "subject", "fact_check", "user_feedback", "turn_relation", "modality", "refusal"]}}},
        resp=_obj({"message": S, "signal": SIGNAL})),
    ("get", "/api/routing/signals/presets"): op("Signal presets", SIG_TAG,
        "Ready-made signals: complexity (the decision classifier's SIMPLE/MEDIUM/COMPLEX), domain, needs_reasoning, needs_tools, needs (a set: deliberation, tools, verification, long_output, creativity), sensitive_data, language, reask (the user retries or corrects the last answer; reads 3 turns), jailbreak, pii and safety (the system-one guardrail detectors' wording, so they merge with those questions; they scan long input). "
        "Ported from vLLM Semantic Router word for word: subject (14 subjects), fact_check, user_feedback, turn_relation, modality, refusal (asked on the previous answer). "
        "`upstream` names a preset's vLLM Semantic Router counterpart and maps its options (`keys`: upstream option -> OGR value). "
        "When the System-1 model is one vLLM Semantic Router calibrated, `threshold` / `min_confidence` are its calibrated values.",
        resp=_obj({"presets": {"type": "array", "items": _obj({"id": S, "description": S, "signal": SIGNAL,
                                                               "upstream": _obj({"preset": S, "stage": {"type": "string", "enum": ["request", "response"]},
                                                                                 "keys": {"type": "object", "description": "Upstream option -> OGR choice key or predicate value."},
                                                                                 "note": S})})}})),
    ("get", "/api/routing/signals/{name}"): op("Get a signal", SIG_TAG, params=[NAME], resp=_obj({"signal": SIGNAL})),
    ("get", "/api/routing/model-routers/presets"): op("Model router presets", "Routing",
        "One-click routers for POST /api/routing/model-routers `{\"preset\": \"<id>\", ...overrides}`: `escalate` (a cheap model "
        "answers first; the System-1 model checks the answer and the next candidate answers when the check fails), `targets` "
        "(the System-1 model picks a candidate by its description) and `multi_factor` (quality, cost, latency and load). "
        "A router created from a preset is off until its routing is enabled; add its candidates with PUT …/targets.",
        resp=_obj({"presets": {"type": "array", "items": _obj({"id": S, "name": S, "description": S, "classifier": S,
                                                               "system_one": {"type": "object"}, "multi_factor": {"type": "object"},
                                                               "escalate": {"type": "object"}})}})),
    ("put", "/api/routing/signals/{name}"): op("Update a signal", SIG_TAG,
        "Fields sent replace the stored ones; the name cannot change.", params=[NAME], body=SIGNAL, resp=_obj({"message": S, "signal": SIGNAL})),
    ("delete", "/api/routing/signals/{name}"): op("Delete a signal", SIG_TAG,
        "409 while a routing rule or model router reads it (the message names them).", params=[NAME]),
    ("post", "/api/routing/signals/{name}/test"): op("Ask a saved signal about a sample", SIG_TAG,
        "For tuning a question: nothing is published, logged or charged. A response-stage signal needs `answer` (400 without it).",
        params=[NAME], body=_obj({**SAMPLE, "answer": ANSWER_SAMPLE}), resp=SIGNAL_RESULT),
    ("post", "/api/routing/signals/test"): op("Ask an unsaved signal about a sample", SIG_TAG,
        "`signal` is a signal (or `{preset}`) as it would be created; for editors.",
        body=_obj({"signal": SIGNAL, **SAMPLE, "answer": ANSWER_SAMPLE}, ["signal"]), resp=SIGNAL_RESULT),
    ("post", "/api/routing/rules/test"): op("Test the routing rules on a sample request", "Routing Rules",
        "Evaluates the routing rules for a request without sending it. Signals the rules read are asked (not charged); "
        "budgets, rate limits, model routers and the complexity classifier do not run.",
        body=_obj({"model": S, **SAMPLE, "headers": {"type": "object", "additionalProperties": S},
                   "virtual_key": {"type": "string", "description": "sk-ogr-… to evaluate as (scope chain, identity)."}}, ["model"]),
        resp=_obj({"model": S, "fallbacks": {"type": ["array", "null"], "items": S}, "matched": B, "rule_id": S, "rule_name": S,
                   "signals": {"type": "object", "description": "The CEL `signals` map."},
                   "signal_details": {"type": "object", "description": "Per signal: value, probability, confidence, latency_ms, model, error/reason."},
                   "complexity_tier": S,
                   "facts": {"type": "object", "description": "Content facts the rules read (`input_tokens`, `turns`, `has_image`, `has_audio`, "
                                                              "`has_tools`, `in_tool_loop`, `language`, `last_user_text`, `tool_definitions`, `tool_calls`, "
                                                              "`tool_results`, `failed_tool_results`, `invalid_tool_calls`, `active_tool_loop`, `assistant_turns`, `tool_choice`, `flow_tool_result`): cheap heuristics, no model. "
                                                              "Rules can also call the text functions `bm25(text, [kw], threshold)`, `ngram(text, [kw], threshold[, arity])`, "
                                                              "`keyword_count(text, [kw])`, `keyword_density(text, [kw])` and `stems(text)`."},
                   "trace": {"type": "array", "items": _obj({"engine": S, "message": S})},
                   "decision": {"type": "object", "description": "The decision trace, as request logs carry it in `log_metadata.ogr_decision`: "
                                                                 "`rules` (each rule looked at: `verdict` match | no_match | unknown | invalid, `on_unknown`, `reason`), "
                                                                 "`matched`, `rejected`, `projections`, `projection_trace`, `actions`."},
                   "projections": {"type": "object", "description": "The CEL `projections` map the rules read."},
                   "request": _obj({"messages": {"type": "array"}, "tools": {"type": ["array", "null"]}, "params": {"type": "object"},
                                    "headers": {"type": ["object", "null"], "description": "Headers the upstream call gets: `{set, append, remove}`."},
                                    "actions": {"type": ["array", "null"], "items": S},
                                    "fast_response": {"type": "string", "description": "A fast_response action answers with this text; no model is called."},
                                    "refused": _obj({"status": I, "message": S})})})),
})

# ------------------------------------------------------------------ projections and vLLM Semantic Router import
PROJ_TAG = "Projections"
PROJ_DESC = ("A projection combines signal answers, CEL values and other projections into a weighted score with named "
             "bands (`threshold_bands`: the band the score falls in; `multi_emit`: every band it falls in), or picks the "
             "winner of a partition of predicate or choice signals. Routing rules read `projections.<name>` (the score, or "
             "the winner), `projections.<band>` (bool) and `projections.<band>_p` (confidence). A projection whose inputs "
             "are unknown is absent. Only projections a rule reads are computed, after the signals they read are asked.")
PROJECTION = {
    "type": "object",
    "properties": {
        "name": {"type": "string", "pattern": "^[a-z][a-z0-9_]*$", "maxLength": 64},
        "description": S,
        "type": {"type": "string", "enum": ["score", "partition"]},
        "inputs": {"type": "array", "description": "score: weighted inputs; each names one source.", "items": _obj({
            "signal": S, "label": {"type": "string", "description": "A choice signal's answer that counts as a match."},
            "cel": {"type": "string", "description": "A CEL expression over the rule variables (bool or number)."},
            "projection": {"type": "string", "description": "Another projection (or one of its bands)."},
            "value": {"type": "string", "enum": ["binary", "probability", "raw"]},
            "weight": {"type": "number"}, "match": {"type": "number"}, "miss": {"type": "number"}})},
        "bands": {"type": "array", "items": _obj({"name": S, "gt": {"type": "number"}, "gte": {"type": "number"}, "lt": {"type": "number"}, "lte": {"type": "number"}})},
        "method": {"type": "string", "enum": ["threshold_bands", "multi_emit"]},
        "slope": {"type": "number", "description": "Sigmoid slope of a band's confidence (default 12)."},
        "members": {"type": "array", "description": "partition: signals (or {signal, label, name}).", "items": {}},
        "semantics": {"type": "string", "enum": ["exclusive", "softmax"]},
        "temperature": {"type": "number"}, "default": S,
        "enabled": B, "origin": S, "created_at": S, "updated_at": S,
        "cel": {"type": "array", "items": S, "description": "Read only: the CEL names it publishes."},
    },
    "required": ["name"],
}
EXTRA.update({
    ("get", "/api/routing/projections"): op("List projections", PROJ_TAG, PROJ_DESC,
        resp=_obj({"projections": {"type": "array", "items": PROJECTION}, "count": I})),
    ("post", "/api/routing/projections"): op("Create a projection", PROJ_TAG,
        "409 when its name or a band's name is taken, or it would make a cycle.", body=PROJECTION,
        resp=_obj({"message": S, "projection": PROJECTION})),
    ("get", "/api/routing/projections/{name}"): op("Get a projection", PROJ_TAG, params=[NAME], resp=_obj({"projection": PROJECTION})),
    ("put", "/api/routing/projections/{name}"): op("Update a projection", PROJ_TAG,
        "Fields sent replace the stored ones; the name cannot change.", params=[NAME], body=PROJECTION,
        resp=_obj({"message": S, "projection": PROJECTION})),
    ("delete", "/api/routing/projections/{name}"): op("Delete a projection", PROJ_TAG,
        "409 while a routing rule or another projection reads it.", params=[NAME]),
    ("post", "/api/routing/import/vllm-sr"): op("Import a vLLM Semantic Router config", "Routing Rules",
        "Imports a vLLM Semantic Router config (`config.yaml`, schema v0.5) as signals, projections, routing rules and model routers "
        "(OGR imports these configs; it is not a drop-in replacement). Decisions become rules in upstream's selection "
        "order from `priority_base` (tier, real match before catch-all, priority descending); `rules.on_unknown` becomes "
        "the rule's `on_unknown` (`fail_request` → `reject`); the first `modelRefs` model is the target and the rest are "
        "fallbacks; route plugins become actions; entrypoint model names guard the recipe's rules; `strategy: confidence` "
        "imports as priority order; `set` questions become set signals (one predicate per label; a label's `predicate` floor reads `<name>_p[label]`). "
        "A decision's `multi_factor`, `systemone` or `escalate` algorithm also becomes a model router (`multi_factor`, `targets`, `escalate`) "
        "whose candidates are the decision's models and whose condition is `routing_rule == \"<rule id>\"`: it refines that rule's choice. "
        "With `global.router.learning` on, a `multi_factor` or `targets` router takes `learning.mode` from the decision's adaptation mode (`apply` → enforce, `observe` → observe, `bypass` → off). "
        "`refusal` signals and signals with `stage: response` import as response-stage signals (for output guardrail conditions); "
        "`hallucination` and `response_guard` are reported with the guardrail to create. `report.losses` lists what did not import and why (`severity` info | warning | error; "
        "a rule with a condition that did not import is stored disabled). Imported objects carry `origin: "
        "\"vllm-sr:<name>@<hash>\"`; importing again under the same `name` replaces them. `dry_run` writes nothing.",
        body=_obj({"config": {"type": "string", "description": "The config.yaml text."},
                   "dry_run": B, "name": {"type": "string", "description": "Default `default`."},
                   "scope": {"type": "string", "enum": ["global", "team", "customer", "virtual_key", "user"]}, "scope_id": S,
                   "priority_base": {"type": "integer", "description": "The first rule's priority (default 1000); priorities others hold are skipped."},
                   "model_map": {"type": "object", "additionalProperties": S, "description": "vLLM Semantic Router model name → `provider/model`."}}, ["config"]),
        resp=_obj({"plan": _obj({"origin": S, "signals": {"type": "array", "items": SIGNAL}, "projections": {"type": "array", "items": PROJECTION},
                                 "rules": {"type": "array", "items": {"type": "object"}},
                                 "routers": {"type": "array", "items": {"type": "object"}, "description": "Model routers, as `GET /api/routing/model-routers/{id}` returns them, with `origin`."},
                                 "remove": _obj({"signals": {"type": "array", "items": S}, "projections": {"type": "array", "items": S}, "rules": {"type": "array", "items": S},
                                                 "routers": {"type": "array", "items": S}})}),
                   "report": _obj({"losses": {"type": "array", "items": _obj({"path": S, "item": S, "reason": S, "severity": {"type": "string", "enum": ["info", "warning", "error"]}})},
                                   "errors": I, "warnings": I, "infos": I}),
                   "text": {"type": "string", "description": "The plan and the losses for people."},
                   "applied": B})),
})
SIGNAL["properties"]["origin"] = {"type": "string", "description": "Set by imports (`vllm-sr:<name>@<hash>`)."}
RULE_P2_NOTE = (" A rule also takes `on_unknown` (`no_match` default, `match`, `reject`: what an unknown condition, such as "
                "one reading an unanswered signal, does; `reject` refuses the request with 503 when the rule is reached), "
                "`actions` (applied when the rule matches, in order: `system_prompt` {system_prompt, mode insert|replace}, "
                "`header_mutation` {add, update: [{name, value}], delete: [name]} on the upstream call, `request_params` "
                "{blocked_params, default_max_tokens, max_tokens_limit, max_n, set}, `fast_response` {message, block}: answer "
                "without a model or refuse with 400, `tools` {mode passthrough|filtered|none, allow_tools, block_tools}; a rule "
                "with actions and no targets keeps the route) and `origin`. Conditions can read `projections.<name>`.")
RULE_BASE = ("Creates a new CEL-based routing rule for intelligent request routing. Provider and model can be left empty to "
             "use the incoming request values. Only `name` and at least one target are required: `scope` defaults to `global`, "
             "`priority` to `0`, `enabled` to `true` and `chain_rule` to `false`, and an empty `cel_expression` matches every request.")
DESCRIPTION_OVERRIDES[("post", "/api/routing/rules")] = RULE_BASE + RULE_P2_NOTE
DESCRIPTION_OVERRIDES[("put", "/api/routing/rules/{id}")] = "Updates a routing rule; fields sent replace the stored ones." + RULE_P2_NOTE
DESCRIPTION_OVERRIDES.update({
    ("post", "/api/routing/model-routers"): (
        "Creates a model router. Without `classifier` it is a `decision` router on the gateway's System-1 model "
        "(`client_config.system_one.default_model`), which also fills a decision router's missing model. "
        "`classifier: \"signal\"` with `signal: \"<name>\"` reads a choice signal instead of classifying: its targets "
        "are keyed by the signal's choice `key` instead of `tier`. Targets are set with PUT …/targets; a new router is off. "
        "Three classifiers choose among candidates (targets without tier, key or weight; vLLM Semantic Router's selectors): "
        "`targets` asks the System-1 model one choice question over the candidates' descriptions (block `system_one` "
        "{model, instructions, min_confidence, timeout_ms}; the question is the router's own signal `router_<id>`, asked on the "
        "request's signals call); `multi_factor` scores each candidate on its user-set `quality`, the catalog cost of the request, "
        "the adaptive-routing latency and the router's in-flight load, no model call (block `multi_factor` {weights {quality, "
        "latency, cost, load}, slo {max_latency_ms, max_cost, max_inflight}, quality_min, on_no_candidates cheapest|first|fail "
        "(fail: 503), expected_output_tokens}); `escalate` sends the request to the first candidate and, when the System-1 "
        "model's check of the answer fails, to the next (block `escalate` {accept {answer_check: {gte}} | {refusal: false}, "
        "order listed|cost, on_error last_attempt|fail, model, timeout_ms}; candidates the virtual key may not use are skipped; "
        "a streamed request is held back and the served answer sent as a simulated stream; earlier answers are charged; the "
        "log carries `ogr_escalate`). `targets` and `multi_factor` publish every candidate's score in `ogr_route_scores` for "
        "the session switch margin. `{\"preset\": \"escalate\"|\"targets\"|\"multi_factor\", ...overrides}` starts from a "
        "preset (GET …/presets). A router's `routing.cel_expression` reads what a rule reads, plus `routing_rule`: the id of "
        "the routing rule that routed the request (`\"\"` when none did), so a router can refine one rule's choice "
        "(`routing_rule == \"<rule id>\"`, as the vLLM Semantic Router import does). `origin` marks an imported router."
    ),
    ("put", "/api/routing/model-routers/{router_id}/targets"): (
        "Replaces the router's targets: `[{tier, provider, model, key_id, weight, fallbacks}]`, or `[{key, …}]` for a "
        "`signal` router (one group per choice key). Weights per tier (or key) sum to 1. `targets`, `multi_factor` and "
        "`escalate` routers take 1-20 candidates `[{provider, model, key_id, description, quality (0-1), fallbacks}]`, each "
        "route once, in order (an escalation's order when `order` is listed)."
    ),
    ("put", "/api/config"): (
        "Updates `client_config`, `framework_config` and `auth_config` (merge). `client_config.system_one.default_model` "
        "(`provider/model`, default `ngila/ngila-judge`) is the gateway's System-1 model: signals without a model, "
        "system-one guardrails without a model and new decision routers use it. "
        "`client_config.routing_input` `{skip_user_messages_matching: [RE2], strip_blocks: [{start, end}]}` decides which "
        "user text routing reads (vLLM Semantic Router's `routing_input`): matching user messages are skipped and the blocks "
        "cut; 400 names the invalid field. Empty lists turn it off. "
        "`client_config.responses_store` `{enabled (false), ttl_seconds (2592000; 60..31536000)}` stores Responses API "
        "answers for a local `previous_response_id`. "
        "`client_config.session_routing` `{enabled (false), switch_margin (0.05), stay_bias (0.1), idle_timeout_seconds (300)}`: "
        "within a session a new turn moves to another route only when its score (published by a scoring selector) beats "
        "the current one by switch_margin + stay_bias. "
        "`client_config.context_admission` `{enabled (false), margin (0.3)}` skips routes whose catalog context window "
        "cannot hold the estimated input plus the requested output (the margin bands the input estimate only: the output is "
        "exact); none fits → 400 `context_length_exceeded`."
    ),
})

# Responses store (vLLM Semantic Router's responsestore): local previous_response_id.
RS_TAG = "Responses"
STORED_RESPONSE = {"type": "object", "description": "The stored Responses API response object (`id`, `model`, `status`, `output`, `usage`…)."}
INPUT_ITEM = {"type": "object", "description": "A Responses API input item (`{type: \"message\", role, content}`, function calls…)."}
EXTRA.update({
    ("get", "/v1/responses/{id}"): op(
        "Get a stored response", RS_TAG,
        "A response the gateway stored (`client_config.responses_store.enabled`), for the credential that created it. "
        "404 when unknown, expired, another credential's, or the store is off.",
        params=[ID], resp=STORED_RESPONSE),
    ("delete", "/v1/responses/{id}"): op(
        "Delete a stored response", RS_TAG,
        "Forgets it: continuing it (or a response after it) with `previous_response_id` is then 404.",
        params=[ID], resp=_obj({"id": S, "object": S, "deleted": B})),
    ("get", "/v1/responses/{id}/input_items"): op(
        "List a stored response's input items", RS_TAG,
        "The input the response answered (without the history the gateway rebuilt), in OpenAI's shape: each item has an "
        "`id` (its own, else one derived from the response id), messages are `type: message` with `status` and their "
        "content as `input_text` parts (`output_text` for assistant turns). Newest first unless `order=asc`.",
        params=[ID,
                {"name": "order", "in": "query", "schema": {"type": "string", "enum": ["asc", "desc"], "default": "desc"}},
                {"name": "limit", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": 100, "default": 20}},
                {"name": "after", "in": "query", "schema": {"type": "string"}, "description": "An item id: list the items after it."}],
        resp=_obj({"object": S, "data": {"type": "array", "items": INPUT_ITEM},
                                "first_id": {"type": ["string", "null"]}, "last_id": {"type": ["string", "null"]}, "has_more": B})),
    ("get", "/api/responses/store"): op(
        "Responses store status", RS_TAG,
        "Settings are `client_config.responses_store` (PUT /api/config). With it on, `POST /v1/responses` stores each "
        "completed answer (unless `store: false`) and `previous_response_id` rebuilds the conversation from the stored "
        "chain, so it continues on any provider or model; a chain carrying provider-signed reasoning stays on its provider.",
        resp=_obj({"enabled": B, "ttl_seconds": I, "stored": I, "expired": I})),
    ("delete", "/api/responses/store"): op(
        "Forget all stored responses", RS_TAG, resp=_obj({"deleted": I})),
})

# Router learning (vLLM Semantic Router's router learning).
LEARN_TAG = "Router Learning"
LEARNING_BLOCK = {
    "type": "object",
    "description": ("Router learning over a rule's targets (two or more) or a `targets` / `multi_factor` router's candidates: "
                    "a Beta posterior per candidate route, seeded by the candidate's `quality` (0.5 when unset) and updated by "
                    "outcomes, and Thompson sampling. Off by default."),
    "properties": {
        "mode": {"type": "string", "enum": ["off", "observe", "enforce"],
                 "description": "observe: score and log what it would pick (`log_metadata.ogr_learning`), change nothing; "
                                "enforce: route to the sampled winner. Outcomes are counted in both."},
        "min_samples": {"type": "number", "description": "Outcomes (after forgetting) the subject needs before enforce switches (default 10); before that it keeps the base route (`warming_up`)."},
        "prior_weight": {"type": "number", "description": "Weight of the quality seed in the prior (default 2)."},
        "half_life_hours": {"type": "number", "description": "Hours after which an outcome counts half (default 168; 0: never forget)."},
        "cost_weight": {"type": "number", "description": "Weight of the price penalty, relative to the dearest candidate (default 0.04)."},
        "auto_outcomes": {"type": "boolean", "description": "On a session's next human turn, a `user_feedback` (SAT → success, WRONG_ANSWER / WANT_DIFFERENT → failure), `turn_relation` (reask → failure) or `reask` answer becomes the previous request's outcome (default true). Only when those signals are asked anyway, unless `ask_feedback`."},
        "ask_feedback": {"type": "boolean", "description": "Ask the feedback signals on the next turn for learning's sake (a System-1 call learning adds; default false)."},
    },
}
OUTCOME = _obj({
    "log_id": S, "subject": {"type": "string", "description": "`rule:<id>` or `router:<id>`."},
    "route": {"type": "string", "description": "The `provider/model` that served the request."},
    "value": {"type": "number", "description": "1 success, 0 failure, or the score."},
    "outcome": {"type": "string", "enum": ["success", "failure", "score"]},
    "reason": S, "source": {"type": "string", "enum": ["api", "user_feedback", "turn_relation"]},
    "counted": {"type": "boolean", "description": "Whether it moved the counts (the route is a candidate and the subject learns)."},
    "created_at": S})
LEARNING_SUBJECT = _obj({
    "subject": S, "kind": {"type": "string", "enum": ["rule", "router"]}, "id": S, "name": S,
    "learning": LEARNING_BLOCK,
    "samples": {"type": "number", "description": "Outcomes held, after forgetting."},
    "warm": {"type": "boolean", "description": "Whether samples reach min_samples (enforce switches)."},
    "arms": {"type": "array", "items": _obj({
        "route": S, "candidate": B, "successes": {"type": "number"}, "failures": {"type": "number"},
        "samples": {"type": "number"}, "posterior_mean": {"type": "number"}, "updated_at": {"type": ["string", "null"]}})},
})
SUBJECT = {"name": "subject", "in": "path", "required": True, "schema": {"type": "string"},
           "description": "`rule:<id>` or `router:<id>`."}
LOG_ID = {"name": "log_id", "in": "path", "required": True, "schema": {"type": "string"}}
EXTRA.update({
    ("post", "/api/routing/outcomes"): op(
        "Record a request's outcome", LEARN_TAG,
        "The outcome of a request, against its request log id, for router learning: `outcome` success | failure, or "
        "`score` 0..1 (adds `score` successes and `1 - score` failures). The subject is the rule or model router that "
        "routed it (`log_metadata.ogr_learning`, else the log's model router, else its rule), the arm the route that served "
        "it (`route`, when sent, must be that route: else 409). One outcome per log id: the same one again answers "
        "`duplicate: true`, another is 409. Any node of a cluster takes it: logs are node-local, so a "
        "node without the log runs the request on its peers and the one that holds it records the outcome (the response "
        "header `x-ogr-cluster-node` names it). 404 when no node holds the log (logs are written a few seconds after the "
        "request); 422 when no rule or router "
        "routed the request. The counts reach the other nodes over the cluster.",
        body=_obj({"log_id": S, "outcome": {"type": "string", "enum": ["success", "failure"]},
                   "score": {"type": "number", "minimum": 0, "maximum": 1},
                   "reason": {"type": "string", "maxLength": 1000}, "route": S}, ["log_id"]),
        resp=_obj({"outcome": OUTCOME, "duplicate": B})),
    ("get", "/api/routing/outcomes"): op(
        "List outcomes", LEARN_TAG, "This node's outcomes (each is stored where its log is), newest first, of one `subject` or all, or the one of `log_id`.",
        params=[{"name": "subject", "in": "query", "schema": {"type": "string"}},
                {"name": "log_id", "in": "query", "schema": {"type": "string"}},
                {"name": "limit", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 100}}],
        resp=_obj({"outcomes": {"type": "array", "items": OUTCOME}, "count": I})),
    ("get", "/api/routing/outcomes/{log_id}"): op(
        "Get a request's outcome", LEARN_TAG, "From whichever node of a cluster holds it. 404 when the request has none.", params=[LOG_ID],
        resp=_obj({"outcome": OUTCOME})),
    ("get", "/api/routing/learning"): op(
        "List router learning subjects", LEARN_TAG,
        "Every routing rule with two or more targets and every `targets` / `multi_factor` model router with two or more "
        "candidates, with its `learning` block and each candidate's counts and posterior mean. `live`: whether one learns.",
        resp=_obj({"live": B, "count": I, "subjects": {"type": "array", "items": LEARNING_SUBJECT}})),
    ("get", "/api/routing/learning/{subject}"): op(
        "Get a router learning subject", LEARN_TAG, "With its 20 latest outcomes.", params=[SUBJECT],
        resp=LEARNING_SUBJECT),
    ("put", "/api/routing/learning/{subject}"): op(
        "Change a subject's learning", LEARN_TAG,
        "Fields sent replace those of the rule's or router's `learning` block (e.g. `{\"mode\": \"enforce\"}`).",
        params=[SUBJECT], body=LEARNING_BLOCK, resp=LEARNING_SUBJECT),
    ("delete", "/api/routing/learning/{subject}"): op(
        "Forget a subject's counts", LEARN_TAG, "On every node; outcomes stay recorded.", params=[SUBJECT],
        resp=_obj({"message": S, "subject": S, "arms": I})),
})
LEARNING_NOTE = (" `learning` {mode off|observe|enforce, min_samples, prior_weight, half_life_hours, cost_weight, "
                 "auto_outcomes, ask_feedback} turns on router learning over its {} (see Router Learning).")
for k in [("post", "/api/routing/rules"), ("put", "/api/routing/rules/{id}")]:
    DESCRIPTION_OVERRIDES[k] += LEARNING_NOTE.replace("{}", "targets (two or more)")
DESCRIPTION_OVERRIDES[("post", "/api/routing/model-routers")] += LEARNING_NOTE.replace(
    "{}", "candidates (`targets` and `multi_factor` routers)")
DESCRIPTION_OVERRIDES[("put", "/api/routing/model-routers/{router_id}")] = (
    "Updates a router; an omitted name, description or learning is kept, a body with any classifier setting replaces "
    "the whole config; targets and routing are left as they are." + LEARNING_NOTE.replace(
        "{}", "candidates (`targets` and `multi_factor` routers)"))


SB = "Sandboxes"
SB_TEMPLATE = _obj({"name": S, "image": S, "cpus": I, "memory_mib": I})
SB_SETTINGS = _obj({"max_instances": I, "lifetime_minutes": I, "idle_minutes": I})
EXTRA.update({
    ("get", "/api/sandboxes"): op("List visible instances, templates, runtime availability and isolation settings", SB),
    ("post", "/api/sandboxes"): op("Start an offline sandbox", SB, "Poll the overview for readiness.",
        body=_obj({"template": S, "runtime": {"type": "string", "enum": ["local", "kata"]}})),
    ("put", "/api/sandboxes/settings"): op("Set capacity and expiry in minutes", SB, "Zero disables idle expiry.", body=SB_SETTINGS),
    ("put", "/api/sandboxes/templates/{name}"): op("Save a pinned template", SB, body=SB_TEMPLATE, params=[NAME]),
    ("delete", "/api/sandboxes/templates/{name}"): op("Remove a template", SB, params=[NAME]),
    ("get", "/api/sandboxes/runtimes/{kind}/check"): op("Check runtime prerequisites", SB, params=[_p("kind")]),
    ("delete", "/api/sandboxes/instances/{id}"): op("Destroy a sandbox and its ephemeral data", SB, params=[ID]),
    ("post", "/api/sandboxes/instances/{id}/exec"): op("Execute a command inside your sandbox", SB,
        "Evaluates Permissions and Guardrails on the call and Guardrails on the result.", body=_obj({"command": S}), params=[ID]),
})


def scoped_guardrail_operations():
    """Mirror scoped_routes in handlers/guardrails.rs, whose paths use format!()."""
    legacy = "/api/guardrails"
    policies = {key: spec for key, spec in EXTRA.items()
                if key[1] in (legacy + "/policies", legacy + "/policies/{name}")}
    policies["patch", legacy + "/policies/{name}"] = op(
        "Rename and replace a guardrail policy", "Guardrails", params=[NAME], body=POLICY, resp=POLICY)
    ops = dict(policies)
    for suffix, method in [("", "get"), ("/{id}", "get"), ("/review", "post"), ("/export", "get")]:
        path = legacy + "/findings" + suffix
        ops[method, path] = EXTRA[method, path]
    for prefix, tag, label, records in [
        (legacy + "/content", "Guardrails", "content", "findings"),
        ("/api/permissions", "Permissions", "permission", "decisions"),
    ]:
        for (method, path), base in policies.items():
            spec = dict(base, tags=[tag], summary=base["summary"].replace("guardrail", label))
            spec["description"] = (base.get("description", "") + " Only " + label +
                                   " policies are accessible here. Names are shared across modules.").strip()
            ops[method, prefix + path[len(legacy):]] = spec
        rows = prefix + "/" + records
        ops["get", rows] = op("List " + label + " " + records, tag,
            desc="Newest first. Filters apply before counting and pagination. Requires Logs.View.",
            params=FINDING_FILTERS, resp={"type": "object", "properties": {
                records: {"type": "array", "items": {"type": "object"}}, "count": {"type": "integer"}}})
        ops["get", rows + "/{id}"] = op("Get a " + label + " " + records[:-1], tag, params=[ID])
        ops["post", rows + "/review"] = dict(EXTRA["post", legacy + "/findings/review"],
            summary="Review " + label + " " + records + " in a batch", tags=[tag])
        ops["get", rows + "/export"] = op("Export " + label + " " + records + " as JSON lines", tag,
            params=FINDING_FILTERS)
        ops["get", rows + "/export"]["responses"]["200"]["content"] = {
            "application/x-ndjson": {"schema": {"type": "string"}}}
    for prefix, tag in [(legacy, "Guardrails"), ("/api/permissions", "Permissions")]:
        ops["get", prefix + "/approvals"] = op("List pending tool approvals", tag,
            desc="Returns enabled and pending. Requires authenticated reviewer access to see requests.")
        ops["put", prefix + "/approvals/{id}"] = op("Approve once or deny a pending tool call", tag,
            desc="Requires an authenticated reviewer. Expired or reused tickets return 410.", params=[ID],
            body={"type": "object", "required": ["approve"], "properties": {"approve": {"type": "boolean"}}})
    return ops


def main():
    routes = scrape_routes()
    for (method, path), spec in scoped_guardrail_operations().items():
        routes.setdefault(path, set()).add(method)
        EXTRA[method, path] = spec
    for path, methods in DATA_PLANE.items():
        routes.setdefault(path, set()).update(methods)
    # Routes registered from format!() strings (entity access profiles).
    for (method, path) in GOVERNANCE_EXTRA:
        if "/access-profile" in path and "{id}" in path and "/access-profiles" not in path:
            routes.setdefault(path, set()).add(method)
    bifrost = upstream_spec()
    spec = {
        "openapi": "3.1.0",
        "info": {
            "title": "OpenGuardrails Gateway API",
            "version": re.search(r'(?m)^version = "([^"]+)"', (ROOT / "Cargo.toml").read_text()).group(1),
            "description": (
                "Management and inference API of the OpenGuardrails gateway (ogr-http). "
                "Agents: prefer the `ogr` CLI (`ogr api list|describe|call`) or call these endpoints directly; "
                "never drive the web dashboard. Docs: https://openguardrails.com/llms.txt"
            ),
            "license": {"name": "Apache-2.0"},
        },
        "servers": [{"url": "http://localhost:8080"}],
        "paths": {},
        "components": rebrand(bifrost.get("components", {})),
    }
    reused = generated = 0
    for path in sorted(routes):
        item = {}
        for method in sorted(routes[path]):
            o = EXTRA.get((method, path))
            if o is None:
                o = bifrost.get("paths", {}).get(path, {}).get(method)
                if o is not None:
                    o = rebrand(o)
                    reused += 1
            if o is None:
                o = op(f"{method.upper()} {path}", path.split("/")[2] if path.startswith("/api/") else "Inference")
                generated += 1
            o = dict(o)
            if (method, path) in DESCRIPTION_OVERRIDES:
                o["description"] = DESCRIPTION_OVERRIDES[(method, path)]
            o["operationId"] = o.get("operationId") or operation_id(method, path)
            item[method] = o
        spec["paths"][path] = item
    prune_components(spec)  # unused Warp schemas go first
    spec = drop_warp(spec)
    prune_components(spec)
    decision_extensions(spec)
    drop_setup_token(spec)
    text = json.dumps(spec, separators=(",", ":")) + "\n"
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text() != text:
            sys.exit("docs/openapi/openapi.json is stale: run python3 scripts/gen_openapi.py")
        return
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text)
    print(f"{len(spec['paths'])} paths, {reused} ops from Bifrost spec, {generated} generated -> {OUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
