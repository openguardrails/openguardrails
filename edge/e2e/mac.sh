#!/usr/bin/env bash
# macOS capture test. Intercepts only curl talking to api.openai.com, for about
# a minute; other programs are relayed, the trust store is not changed, and
# everything is undone on exit.
#   sudo edge/e2e/mac.sh <ogr-http> <ogr-edge>
set -uo pipefail
abs() { echo "$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"; }
# CHECK=1 (no root): start the gateway, enroll and sync, then stop before capture.
[ "$(id -u)" = 0 ] || [ -n "${CHECK:-}" ] || { echo "run with sudo"; exit 1; }
HTTP=$(abs "$1"); EDGE=$(abs "$2"); HERE=$(cd "$(dirname "$0")" && pwd)
U=${SUDO_USER:-$(id -un)}
# Root's own TMPDIR is closed to the user the gateway runs as.
T=$(mktemp -d /private/tmp/ogr-mac.XXXXXX); chmod 755 "$T"; PASS=0; FAIL=0; PIDS=(0)
cleanup() {
  pkill -TERM -f "$EDGE run" 2>/dev/null; sleep 1; pkill -9 -f "$EDGE run" 2>/dev/null
  for p in "${PIDS[@]:1}"; do kill -9 "$p" 2>/dev/null; done
  pkill -9 -f "app-dir $T/app" 2>/dev/null
  cp "$T/edge.log" /tmp/ogr-mac-edge.log 2>/dev/null; chmod 644 /tmp/ogr-mac-edge.log 2>/dev/null
  rm -rf "$T"
}
trap cleanup EXIT
has() { case "$2" in *"$3"*) PASS=$((PASS+1)); echo "PASS $1";; *) FAIL=$((FAIL+1)); echo "FAIL $1: wanted '$3', got: ${2:0:300}";; esac; }
hasnt() { case "$2" in *"$3"*) FAIL=$((FAIL+1)); echo "FAIL $1: ${2:0:300}";; *) PASS=$((PASS+1)); echo "PASS $1";; esac; }
cd "$T"; mkdir app; PW=$(openssl rand -hex 12)
cat > app/config.json <<J
{ "auth_config": {"admin_username": "admin", "admin_password": "$PW", "is_enabled": true},
  "providers": { "anthropic": {"keys": [{"id": "k", "name": "k", "value": "GATEWAY-KEY", "models": ["*"], "weight": 1}],
    "network_config": {"base_url": "http://127.0.0.1:18098"} } } }
J
chown -R "$U" app; chmod 600 app/config.json
python3 "$HERE/vendor.py" upstream 18098 >upstream.log 2>&1 & PIDS+=($!)
as_user() { if [ "$(id -u)" = 0 ]; then sudo -u "$U" "$@"; else "$@"; fi; }
as_user "$HTTP" --app-dir "$T/app" --host 127.0.0.1 --port 18099 >gateway.log 2>&1 & PIDS+=($!)
for _ in $(seq 50); do curl -fsS --noproxy '*' 127.0.0.1:18099/health >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS --noproxy '*' 127.0.0.1:18099/health >/dev/null || { echo "the test gateway did not start:"; tail -5 gateway.log; exit 1; }
api() { curl -sS --noproxy '*' -u "admin:$PW" -H 'content-type: application/json' -X "$1" "http://127.0.0.1:18099$2" ${3:+-d "$3"}; }
api POST /api/edge/ca >/dev/null
TOK=$(api POST /api/edge/enrollment-tokens '{"name":"mac"}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
api PUT /api/edge/config '{"poll_interval_seconds":5,"domains":[{"host":"api.openai.com","only_apps":["curl"],"routes":[{"path":"/v1/messages","target":"/anthropic"}]}]}' >/dev/null
export OGR_EDGE_STATE_DIR="$T/state" RUST_LOG=ogr_edge=debug
"$EDGE" enroll --gateway http://127.0.0.1:18099 --token "$TOK" >/dev/null || { cat gateway.log; exit 1; }
"$EDGE" ca > ca.pem; chmod 644 ca.pem
if [ -n "${CHECK:-}" ]; then
  "$EDGE" status | grep -E '"(gateway|gateway_error|ca_trusted|host)"'; grep -c CERTIFICATE ca.pem
  curl -sS --noproxy '*' -H 'content-type: application/json' -d '{"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"hi"}]}' http://127.0.0.1:18099/anthropic/v1/messages | head -c 200
  echo; echo "check done"; exit 0
fi
start() {
  "$EDGE" run --assume-trusted >>edge.log 2>&1 & PIDS+=($!)
  for _ in $(seq 50); do [ "$(grep -c 'add=true' edge.log)" -gt "$1" ] && return; sleep 0.2; done
  echo "FAIL edge did not start"; tail -20 edge.log; exit 1
}
C="sudo -u $U env NO_PROXY=* curl -sS -m 20"
before=$($C -o /dev/null -w '%{http_code}' https://api.openai.com/v1/nothing 2>&1); echo "baseline without Edge: $before"
start 0; sleep 2; grep 'add=true' edge.log | sed -E 's/.*route/route/'
MSG='{"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"hi"}]}'
has "captured and sent to the gateway" "$($C --cacert ca.pem -H 'x-api-key: CLIENT' -H 'content-type: application/json' -d "$MSG" https://api.openai.com/v1/messages 2>&1)" FROM-GATEWAY-UPSTREAM
has "HTTP/1.1" "$($C --http1.1 --cacert ca.pem -H 'content-type: application/json' -d "$MSG" https://api.openai.com/v1/messages 2>&1)" FROM-GATEWAY-UPSTREAM
hasnt "client key stays here" "$(cat upstream.log)" CLIENT
has "other paths reach the real vendor (our own egress works)" "$($C --cacert ca.pem -o /dev/null -w '%{http_code}' https://api.openai.com/v1/nothing 2>&1)" "$before"
has "another program is relayed untouched" "$(sudo -u "$U" env -u https_proxy -u HTTPS_PROXY python3 -c '
import ssl,socket
s=ssl.create_default_context(cafile="/etc/ssl/cert.pem").wrap_socket(socket.create_connection(("api.openai.com",443),10),server_hostname="api.openai.com")
print("issuer",dict(x[0] for x in s.getpeercert()["issuer"]))' 2>&1)" "issuer"
has "app attributed" "$(grep ' request app=' edge.log)" "app=curl"
python3 -c 'import json;print(json.dumps({"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"x"*3000000}]}))' > big.json; chmod 644 big.json
has "3 MB request" "$($C --cacert ca.pem -H 'content-type: application/json' -d @big.json https://api.openai.com/v1/messages 2>&1)" FROM-GATEWAY-UPSTREAM
for i in $(seq 20); do $C --cacert ca.pem -H 'content-type: application/json' -d "$MSG" https://api.openai.com/v1/messages >"c.$i" 2>&1 & W[$i]=$!; done; wait "${W[@]}"
has "20 concurrent" "$(grep -l FROM-GATEWAY-UPSTREAM c.* | wc -l | tr -d ' ')" 20
n=$(grep -c 'add=true' edge.log)
pkill -9 -f "$EDGE run"; sleep 1.5
has "after kill -9 the network is back" "$($C -o /dev/null -w '%{http_code}' https://api.openai.com/v1/nothing 2>&1)" "$before"
start "$n"; sleep 1; pkill -TERM -f "$EDGE run"; sleep 2
hasnt "clean stop leaves no device" "$(ifconfig)" 198.18.79.71
has "after a clean stop the network is back" "$($C -o /dev/null -w '%{http_code}' https://api.openai.com/v1/nothing 2>&1)" "$before"
echo "passed $PASS, failed $FAIL"; [ $FAIL -eq 0 ]
