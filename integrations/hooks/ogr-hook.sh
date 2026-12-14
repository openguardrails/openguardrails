#!/bin/sh
# OpenGuardrails agent hook: forwards a coding agent's hook payload (stdin) to
# the gateway and prints the agent-native hook response (stdout).
#
#   ogr-hook.sh claude-code     # Claude Code PreToolUse / PostToolUse / UserPromptSubmit
#   ogr-hook.sh codex           # Codex PreToolUse / PermissionRequest / PostToolUse / UserPromptSubmit
#
# Environment:
#   OGR_URL          gateway base URL (default http://localhost:8080)
#   OGR_API_KEY      optional bearer token sent as Authorization
#   OGR_HOOK_QUERY   optional query string, e.g. "allow=passthrough" or "approval=none"
#   OGR_FAIL_CLOSED  1 = block the tool when the gateway is unreachable (default: fail open)
#   OGR_HOOK_TIMEOUT curl max time in seconds (default 150; covers the 120s approval window)
#
# Requires only POSIX sh and curl.

agent="${1:-claude-code}"
url="${OGR_URL:-http://localhost:8080}"
url="${url%/}/api/guardrails/hooks/${agent}"
if [ -n "${OGR_HOOK_QUERY:-}" ]; then
  url="${url}?${OGR_HOOK_QUERY}"
fi

payload=$(cat)

if [ -n "${OGR_API_KEY:-}" ]; then
  out=$(printf '%s' "$payload" | curl -sS -f --max-time "${OGR_HOOK_TIMEOUT:-150}" \
    -H 'content-type: application/json' \
    -H "authorization: Bearer ${OGR_API_KEY}" \
    --data-binary @- "$url" 2>/dev/null)
else
  out=$(printf '%s' "$payload" | curl -sS -f --max-time "${OGR_HOOK_TIMEOUT:-150}" \
    -H 'content-type: application/json' \
    --data-binary @- "$url" 2>/dev/null)
fi
status=$?

if [ $status -ne 0 ] || [ -z "$out" ]; then
  if [ "${OGR_FAIL_CLOSED:-0}" = "1" ]; then
    # Exit code 2 blocks the event in both Claude Code and Codex; stderr is the reason.
    echo "OpenGuardrails gateway unreachable at ${OGR_URL:-http://localhost:8080}; blocking (OGR_FAIL_CLOSED=1)." >&2
    exit 2
  fi
  # Fail open: no opinion.
  echo '{}'
  exit 0
fi

printf '%s\n' "$out"
exit 0
