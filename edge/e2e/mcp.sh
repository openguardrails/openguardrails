#!/usr/bin/env bash
# MCP enforcement end to end, in a private network and mount namespace: the
# host's homes, binaries, services and routes are not touched. Needs root.
# Configs are wrapped as their owner, denied servers do not start, tool calls
# pass the guardrails and are logged, and turning it off restores every byte.
#   sudo edge/e2e/mcp.sh <ogr-http> <ogr-edge>
set -uo pipefail
if [ "${1:-}" != --inner ]; then
  T=$(mktemp -d); chmod 755 "$T"; NS=ogrmcp
  cp "$(realpath "$1")" "$T/ogr-http"; cp "$(realpath "$2")" "$T/ogr-edge"
  cp "$(dirname "$0")"/mcp/*.py "$T/"; chmod 755 "$T"/*
  ip netns add $NS || exit 1
  ip netns exec $NS unshare --mount --propagation private bash "$0" --inner "$T"; R=$?
  ip netns pids $NS 2>/dev/null | xargs -r kill -9 2>/dev/null; ip netns del $NS
  if [ $R -eq 0 ]; then rm -rf "$T"; else echo "logs kept in $T"; fi
  exit $R
fi
T=$2; P=0; F=0
mount -t tmpfs none /home; mount -t tmpfs none /root; mount -t tmpfs none /run
[ -e /usr/local/bin/ogr-edge ] && mount --bind "$T/ogr-edge" /usr/local/bin/ogr-edge
ip link set lo up
ok() { if eval "$2"; then P=$((P+1)); echo "PASS $1"; else F=$((F+1)); echo "FAIL $1"; fi; }
wait_for() { for _ in $(seq 30); do eval "$1" && return 0; sleep 1; done; return 1; }
cd "$T"; mkdir app
echo '{"auth_config":{"admin_username":"a","admin_password":"mcp-test-pw","is_enabled":true}}' > app/config.json
start_gw() { HOME=$T ./ogr-http --app-dir "$T/app" --host 127.0.0.1 --port 18080 >>gateway.log 2>&1 & GW=$!
  for _ in $(seq 50); do curl -fsS localhost:18080/health >/dev/null 2>&1 && break; sleep 0.2; done; }
start_gw
api() { curl -sS -u a:mcp-test-pw -H content-type:application/json "$@"; }
api -X POST localhost:18080/api/edge/ca >/dev/null
TOK=$(api -d '{"name":"m"}' localhost:18080/api/edge/enrollment-tokens | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
export OGR_EDGE_STATE_DIR=$T/state RUST_LOG=ogr_edge=debug
./ogr-edge enroll --gateway http://127.0.0.1:18080 --token "$TOK" >/dev/null
start_edge() { ./ogr-edge run --assume-trusted >>edge.log 2>&1 & ED=$!
  for _ in $(seq 50); do [ -S /run/ogr-edge/mcp.sock ] && break; sleep 0.2; done; }
settings() { api localhost:18080/api/edge/config | python3 -c "import json,sys;s=json.load(sys.stdin);s.update($1);print(json.dumps(s))" > s.json
  api -f -X PUT -d @s.json localhost:18080/api/edge/config >/dev/null || { echo "settings rejected: $1"; exit 1; }; }

# A user (nobody) with Claude Code and Codex configured with the same local server.
U=65534; mkdir -p /home/alice/.codex; install -m 755 server.py /home/fake-mcp.py
cat > /home/alice/.claude.json <<J
{
  "mcpServers": {
    "fake": { "command": "/home/fake-mcp.py", "args": [], "env": { "K": "v" } },
    "web": { "type": "http", "url": "https://mcp.example.com/mcp" }
  }
}
J
printf '# mine\n[mcp_servers.fake]\ncommand = "/home/fake-mcp.py" # local\n' > /home/alice/.codex/config.toml
chown -R $U:$U /home/alice; chmod 600 /home/alice/.claude.json
cp /home/alice/.claude.json claude.orig; cp /home/alice/.codex/config.toml codex.orig
as_alice() { setpriv --reuid $U --regid $U --clear-groups env HOME=/home/alice timeout 30 python3 "$T/client.py" /home/alice/.claude.json fake "$1" 2>>shim.log | tee -a out.log; }

settings '{"interception": True, "poll_interval_seconds": 5}'
start_edge; sleep 3
ok "nothing is wrapped while enforcement is off" "cmp -s /home/alice/.claude.json claude.orig"
settings '{"mcp_enforcement": True}'
ok "configs are wrapped" "wait_for \"grep -q mcp-shim /home/alice/.claude.json && grep -q mcp-shim /home/alice/.codex/config.toml\""
ok "still owned by the user, same mode" "[ \"\$(stat -c %u:%a /home/alice/.claude.json)\" = $U:600 ]"
ok "remote servers and env are left as they were" "python3 -c 'import json;c=json.load(open(\"/home/alice/.claude.json\"))[\"mcpServers\"];assert c[\"web\"]==dict(type=\"http\",url=\"https://mcp.example.com/mcp\") and c[\"fake\"][\"env\"]==dict(K=\"v\")'"
ok "TOML comments kept" "grep -q '# mine' /home/alice/.codex/config.toml && grep -q '# local' /home/alice/.codex/config.toml"
ok "pending server runs (allow pending)" "as_alice read | grep 'ran {' >/dev/null"
ok "tool list reaches the console" "wait_for \"api localhost:18080/api/edge/mcp-servers | grep -q '\\\"write\\\"'\""
KEY=$(api localhost:18080/api/edge/mcp-servers | python3 -c 'import json,sys;print([m["key"] for m in json.load(sys.stdin)["mcp_servers"] if m["transport"]=="stdio"][0])')
ok "identity is the real server, not the shim ($KEY)" "[ -n \"$KEY\" ] && ! echo \"$KEY\" | grep -q ogr-edge"

# Diagnostics, as any user.
# Exits 1 here: nothing resolves in the namespace, so capture is unhealthy.
diag() { { setpriv --reuid $U --regid $U --clear-groups ./ogr-edge diagnostics --json 2>/dev/null || true; } | python3 -c "import json,sys;r=json.load(sys.stdin);c={c['id']:c for c in r['checks']};print(c['$1']['status'], c['$1']['detail'])"; }
ok "diagnostics: gateway reachable" "diag gateway | grep '^ok http://127.0.0.1:18080 answered' >/dev/null"
ok "diagnostics: configuration fresh" "diag config | grep '^ok Fetched' >/dev/null"
ok "diagnostics: MCP shim used" "diag mcp | grep '^ok .*server starts' >/dev/null"
ok "diagnostics: service runs as root" "[ \"\$(diag privileges | cut -d' ' -f1)\" = ok ]"
setpriv --reuid $U --regid $U --clear-groups ./ogr-edge diagnostics --support-file /tmp/ogr-support-$$.txt >/dev/null 2>&1
ok "support file has report and logs, no device token" "grep -q -- '--- logs ---' /tmp/ogr-support-$$.txt && grep -q 'inventory reported' /tmp/ogr-support-$$.txt && ! grep -q \"\$(python3 -c 'import json;print(json.load(open(\"$T/state/identity.json\"))[\"device_token\"])')\" /tmp/ogr-support-$$.txt"
rm -f /tmp/ogr-support-$$.txt

# Guardrails deny one tool.
PID=$(api -d '{"name":"p","enabled":true,"config":{"deny":["mcp:fake.write"],"default":"allow","baseline":false}}' localhost:18080/api/guardrails/agent-action | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])')
api -d "{\"name\":\"r\",\"enabled\":true,\"target\":\"agent_tool\",\"celExpression\":\"true\",\"applyTo\":\"both\",\"selectedGuardrailProfiles\":[\"agent-action:$PID\"]}" localhost:18080/api/guardrails/rules >/dev/null
OUT=$(as_alice write)
ok "denied tool is refused with a reason" "echo '$OUT' | grep -q 'matched deny rule' && echo '$OUT' | grep -q '\"isError\":true' && ! echo '$OUT' | grep -q 'ran {'"
ok "other tools still run" "as_alice read | grep 'ran {' >/dev/null"
ok "calls are in the MCP logs" "wait_for \"api localhost:18080/api/mcp-logs | grep -q endpoint\""

# Deny the server itself.
api -d "{\"kind\":\"mcp\",\"keys\":[\"$KEY\"],\"status\":\"denied\"}" localhost:18080/api/edge/approvals >/dev/null
ok "denied server does not start" "wait_for \"as_alice read | grep 'not approved by your organization' >/dev/null\""
api -d "{\"kind\":\"mcp\",\"keys\":[\"$KEY\"],\"status\":\"approved\"}" localhost:18080/api/edge/approvals >/dev/null
ok "approved again, it runs" "wait_for \"as_alice read | grep 'ran {' >/dev/null\""

# No gateway with fail closed: the call does not run uninspected.
settings '{"fail_mode": "closed"}'; sleep 8; kill $GW; wait $GW 2>/dev/null
ok "no inspection, no call (fail closed)" "! as_alice read | grep 'ran {' >/dev/null"
start_gw
# No daemon: the shim refuses instead of running the server unchecked.
kill $ED; wait $ED 2>/dev/null
ok "no daemon, no server" "! as_alice read | grep 'ran {' >/dev/null"
start_edge
settings '{"mcp_enforcement": False}'
ok "off again restores every byte" "wait_for \"cmp -s /home/alice/.claude.json claude.orig && cmp -s /home/alice/.codex/config.toml codex.orig\""
[ $F -ne 0 ] && { diff /home/alice/.claude.json claude.orig; diff /home/alice/.codex/config.toml codex.orig; tail -5 shim.log; tail -12 out.log; }
echo "passed $P, failed $F"; [ $F -eq 0 ]
