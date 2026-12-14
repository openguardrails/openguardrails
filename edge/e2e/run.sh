#!/usr/bin/env bash
# End-to-end test of TUN capture, in private network namespaces: the host's
# routes, trust store and services are not touched. Needs root (Linux).
#   sudo edge/e2e/run.sh <ogr-http> <ogr-edge>
set -euo pipefail
HTTP=$(realpath "$1"); EDGE=$(realpath "$2"); HERE=$(cd "$(dirname "$0")" && pwd)
NS=ogre2e; VNS=ogre2ev; T=$(mktemp -d); PASS=0; FAIL=0
ns() { ip netns exec $NS "$@"; }
cleanup() {
  for n in $NS $VNS; do ip netns pids $n 2>/dev/null | xargs -r kill -9 2>/dev/null || true; done
  ip netns del $NS 2>/dev/null || true; ip netns del $VNS 2>/dev/null || true
  rm -rf "/etc/netns/$NS"
  if [ $FAIL -ne 0 ]; then echo "logs kept in $T"; else rm -rf "$T"; fi
}
trap cleanup EXIT
ok()  { PASS=$((PASS+1)); echo "PASS $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL $1: ${2:0:400}"; }
has() { case "$2" in *"$3"*) ok "$1";; *) bad "$1" "wanted '$3', got: $2";; esac; }
hasnt() { case "$2" in *"$3"*) bad "$1" "unexpected '$3' in: $2";; *) ok "$1";; esac; }

ip netns add $NS; ip netns add $VNS
ip link add ogre2e0 netns $NS type veth peer name ogre2e1 netns $VNS
ns ip link add wg9 type wireguard; ns ip addr add 10.77.0.1/24 dev wg9; ns ip link set wg9 up
ns ip addr add 10.99.0.1/24 dev ogre2e0; ns ip link set ogre2e0 up; ns ip link set lo up
for a in 2 3; do ip netns exec $VNS ip addr add 10.99.0.$a/24 dev ogre2e1; done
ip netns exec $VNS ip link set ogre2e1 up
mkdir -p /etc/netns/$NS
printf '127.0.0.1 localhost\n10.99.0.2 api.anthropic.com other.example.com chatgpt.com claude.ai cloudcode-pa.googleapis.com agentn.global.api5.cursor.sh api2.cursor.sh api.openai.com\n10.99.0.3 unrelated.example.com\n10.77.0.2 wg.example.com\n10.99.0.3 extra.example.com\n' > /etc/netns/$NS/hosts

cd "$T"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -keyout vca.key -out vca.pem -subj "/CN=Test Vendor CA" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout v.key -out v.csr -subj "/CN=v" 2>/dev/null
printf 'subjectAltName=DNS:api.anthropic.com,DNS:other.example.com,DNS:unrelated.example.com,DNS:chatgpt.com,DNS:claude.ai,DNS:cloudcode-pa.googleapis.com,DNS:agentn.global.api5.cursor.sh,DNS:api2.cursor.sh,DNS:api.openai.com' > ext
openssl x509 -req -in v.csr -CA vca.pem -CAkey vca.key -CAcreateserial -days 2 -extfile ext -out v.pem 2>/dev/null
for a in 2 3; do ip netns exec $VNS python3 "$HERE/vendor.py" tls 10.99.0.$a v.pem v.key >>vendor.log 2>&1 & done
ns python3 "$HERE/vendor.py" upstream 18090 >upstream.log 2>&1 &
mkdir app
cat > app/config.json <<'J'
{ "auth_config": {"admin_username": "admin", "admin_password": "e2e-password", "is_enabled": true},
  "providers": { "anthropic": {
    "keys": [{"id": "k", "name": "k", "value": "GATEWAY-KEY", "models": ["*"], "weight": 1}],
    "network_config": {"base_url": "http://127.0.0.1:18090"} } } }
J
ns env HOME="$T" "$HTTP" --app-dir "$T/app" --port 18080 --host 127.0.0.1 >gateway.log 2>&1 &
for _ in $(seq 50); do ns curl -fsS localhost:18080/health >/dev/null 2>&1 && break; sleep 0.2; done
api() { ns curl -sS -u admin:e2e-password -H 'content-type: application/json' -X "$1" "http://127.0.0.1:18080$2" ${3:+-d "$3"}; }
api POST /api/edge/ca >/dev/null
TOK=$(api POST /api/edge/enrollment-tokens '{"name":"e2e"}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
# Codex's managed files and the users' homes are the test's own.
mkdir -p "$T/etc-codex" "$T/homes/ann/.codex" "$T/etc-claude-code/managed-settings.d"
printf '{"permissions": {"deny": ["Bash(rm:*)"]}}' > "$T/etc-claude-code/managed-settings.d/10-acme.json"
# A Codex install for when no user has a cache. Edge runs it as nobody.
mkdir -p "$T/bin"; chmod 711 "$T"; chmod 755 "$T/bin"
printf '#!/bin/sh\n[ "$*" = "debug models --bundled" ] && [ "$(id -un)" = nobody ] && cat <<"J"\n{"models":[{"slug":"gpt-x","display_name":"GPT X","visibility":"list","priority":1,"shell_type":"default","supported_in_api":true,"support_verbosity":false,"truncation_policy":{"mode":"tokens","limit":10000},"experimental_supported_tools":[],"supported_reasoning_levels":[{"effort":"low","description":"l"},{"effort":"medium","description":"m"}],"base_instructions":"You are the bundled agent."}]}\nJ\n' > "$T/bin/codex"
chmod 755 "$T/bin/codex"
printf '# set by IT\napproval_policy = "on-request"\n' > "$T/etc-codex/managed_config.toml"
printf '{"models":[{"slug":"gpt-x","display_name":"GPT X","visibility":"list","priority":1,"shell_type":"default","supported_in_api":true,"support_verbosity":false,"truncation_policy":{"mode":"tokens","limit":10000},"experimental_supported_tools":[],"supported_reasoning_levels":[{"effort":"low","description":"l"},{"effort":"medium","description":"m"},{"effort":"high","description":"h"},{"effort":"ultra","description":"u"}],"base_instructions":"You are a coding agent."}]}' > "$T/homes/ann/.codex/models_cache.json"
E_="env OGR_EDGE_STATE_DIR=$T/state OGR_EDGE_CA_FILE=$T/vca.pem OGR_EDGE_CODEX_DIR=$T/etc-codex OGR_EDGE_CLAUDE_DIR=$T/etc-claude-code OGR_EDGE_CODEX_BIN=$T/bin/codex OGR_EDGE_HOMES_DIR=$T/homes RUST_LOG=ogr_edge=debug"
ns $E_ "$EDGE" enroll --gateway http://127.0.0.1:18080 --token "$TOK" >/dev/null
ns $E_ "$EDGE" ca > edge-ca.pem
# The opt-in ChatGPT and Claude rules.
"$EDGE" chat-app-rules > chat-apps.json
# Poll fast so policy changes are seen quickly.
api GET /api/edge/config | python3 -c 'import json,sys;c=json.load(sys.stdin);c["poll_interval_seconds"]=5;c["domains"]=c["domains"][:1]+json.load(open(sys.argv[1]))+[d for d in c["domains"] if d["host"] in ("cloudcode-pa.googleapis.com","agentn.global.api5.cursor.sh","api2.cursor.sh","api.openai.com")]+[{"host":"wg.example.com","routes":[]}];json.dump(c,open("policy.json","w"))' chat-apps.json
api PUT /api/edge/config "$(cat policy.json)" >/dev/null
start_edge() {
  ns $E_ "$EDGE" run --assume-trusted >>edge.log 2>&1 &
  for _ in $(seq 50); do ns ip route show table 20295 2>/dev/null | grep -q 10.99.0.2 && return; sleep 0.2; done
  bad "edge starts" "$(tail -5 edge.log)"; exit 1
}
start_edge
C="curl -sS -m 10 --cacert $T/edge-ca.pem"; V="curl -sS -m 10 --cacert $T/vca.pem"
MSG='{"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"hi"}]}'
post() { ns "$@" -H 'content-type: application/json' -H 'anthropic-version: 2023-06-01' -d "$MSG" https://api.anthropic.com/v1/messages 2>&1 || true; }

has   "api key request is served through the gateway" "$(post $C -H 'x-api-key: CLIENT-KEY')" FROM-GATEWAY-UPSTREAM
has   "gateway used its own key" "$(cat upstream.log)" GATEWAY-KEY
hasnt "client key never reached the upstream" "$(cat upstream.log)" CLIENT-KEY
R=$(post $C -H 'authorization: Bearer sk-ant-oat01-MINE' -H 'anthropic-beta: oauth-2025-04-20')
has   "subscription request is governed by the gateway" "$R" FROM-GATEWAY-UPSTREAM
L=$(tail -1 upstream.log)
has   "subscription token is the upstream credential" "$L" "Bearer sk-ant-oat01-MINE"
has   "beta header forwarded" "$L" "oauth-2025-04-20"
hasnt "no gateway key on a subscription request" "$L" GATEWAY-KEY
hasnt "no gateway headers leave" "$L" x-ogr-
has   "other paths go to the vendor" "$(ns $C https://api.anthropic.com/api/oauth/usage 2>&1)" VENDOR
has   "HTTP/1.1 works" "$(post $C --http1.1 -H 'x-api-key: k')" FROM-GATEWAY-UPSTREAM
has   "unmanaged host on a shared address is relayed untouched" "$(ns $V https://other.example.com/ 2>&1)" VENDOR
has   "unrelated address is not captured" "$(ns $V https://unrelated.example.com/ 2>&1)" VENDOR
has   "app key attributed" "$(grep ' request app=' edge.log)" 'app=curl'
M=""; for _ in $(seq 50); do M=$(ns $C -H 'x-api-key: k' https://api.anthropic.com/v1/models 2>&1); case "$M" in *first_id*) break;; esac; sleep 0.2; done
has   "model picker lists the gateway's models" "$M" '"id":"anthropic/claude-x"'
has   "with their names" "$M" '"display_name":"Claude X"'
hasnt "no wildcard row" "$M" 'anthropic/*'
has   "host mismatch is refused" "$(ns $C --http1.1 -H 'Host: other.example.com' https://api.anthropic.com/v1/messages 2>&1)" "does not match the connection"

# Chat apps' own APIs: the prompt passes the guardrails, then goes to the vendor.
PID=$(api POST /api/guardrails/providers '{"provider_name":"regex","policy_name":"pii","enabled":true,"config":{"patterns":[{"pattern":"[a-z]+@[a-z.]+","description":"Email address","action":"block"},{"pattern":"\\b\\d{3}-\\d{2}-\\d{4}\\b","description":"US SSN","action":"redact"}]}}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["id"])')
api POST /api/guardrails/rules "{\"name\":\"prompts\",\"enabled\":true,\"target\":\"llm\",\"celExpression\":\"true\",\"applyTo\":\"input\",\"selectedGuardrailProfiles\":[\"regex:$PID\"]}" >/dev/null
gpt() { ns $C -w ' HTTP %{http_code}' -H 'content-type: application/json' -H 'cookie: session=MINE' -d "{\"action\":\"next\",\"messages\":[{\"author\":{\"role\":\"user\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"$1\"]}}]}" https://chatgpt.com/backend-api/f/conversation 2>&1 || true; }
has   "ChatGPT prompt goes to ChatGPT" "$(gpt 'what is rust')" VENDOR
L=$(tail -1 vendor.log)
has   "with the prompt" "$L" "what is rust"
has   "and the user's own session" "$L" "session=MINE"
R=$(gpt 'hi im akshay@example.com')
has   "ChatGPT prompt with an email is refused as ChatGPT shows it" "$R" '{"detail":"regex pattern matched: Email address"}'
has   "with a 400" "$R" "HTTP 400"
hasnt "and never reaches ChatGPT" "$(cat vendor.log)" akshay@
CL='https://claude.ai/api/organizations/0f1e/chat_conversations/9a8b/completion'
R=$(ns $C -H 'content-type: application/json' -d '{"prompt":"my ssn is 123-45-6789","attachments":[],"files":[]}' "$CL" 2>&1 || true)
has   "Claude prompt with an SSN goes through" "$R" VENDOR
L=$(tail -1 vendor.log)
hasnt "redacted" "$L" 123-45-6789
has   "the rest of the prompt kept" "$L" "my ssn is"
R=$(ns $C -H 'content-type: application/json' -d '{"prompt":"mail a@b.co"}' "$CL" 2>&1 || true)
has   "Claude refusal in Claude's shape" "$R" '{"error":{"message":"regex pattern matched: Email address","type":"invalid_request_error"},"type":"error"}'
R=$(ns $C -w ' HTTP %{http_code}' -H 'content-type: application/json' -d '{"action":"next","messages":[{"author":{"role":"user"},"content":{"content_type":"text","parts":["anon x@example.com"]}}]}' https://chatgpt.com/backend-anon/f/conversation 2>&1 || true)
has   "signed-out ChatGPT is checked too" "$R" "HTTP 400"
hasnt "and never reaches ChatGPT" "$(cat vendor.log)" x@example.com
ST='{"conversation":{"mapping":[{"message":{"author":{"role":"user"},"content":{"parts":["first"]}}},{"message":{"author":{"role":"user"},"content":{"parts":["my ssn is 123-45-6789"]}}}]}}'
R=$(ns $C --data-urlencode 'model=auto' --data-urlencode "conversationState=$ST" https://chatgpt.com/unauth-mweb/conversation/updates 2>&1 || true)
has   "mobile web form goes through" "$R" VENDOR
L=$(tail -1 vendor.log)
hasnt "with the SSN redacted" "$L" 123-45-6789
has   "the form kept" "$L" "conversationState="
has   "and the rest of it" "$L" "model=auto"
has   "other ChatGPT pages are untouched" "$(ns $C https://chatgpt.com/backend-api/me 2>&1)" VENDOR
# ChatGPT's answers: under an output rule that can block, an answer is held
# and checked before ChatGPT's page gets it.
has   "without output rules, ChatGPT's answer streams as it is" "$(gpt 'ANSWER please')" "bot@vendor.co"
RID=$(api POST /api/guardrails/rules "{\"name\":\"answers\",\"enabled\":true,\"target\":\"llm\",\"celExpression\":\"true\",\"applyTo\":\"output\",\"selectedGuardrailProfiles\":[\"regex:$PID\"]}" | python3 -c 'import json,sys;print(json.load(sys.stdin)["rule"]["id"])')
sleep 7
R=$(gpt 'ANSWER please')
has   "an answer with an email is withheld" "$R" "this answer was withheld by your organization's AI policy: regex pattern matched: Email address"
has   "with a 400" "$R" "HTTP 400"
hasnt "and its text never reaches the page" "$R" "bot@vendor.co"
has   "the prompt itself went to ChatGPT, asking for an uncompressed answer" "$(tail -1 vendor.log)" '"accept-encoding": "identity"'
has   "a clean answer is passed on" "$(gpt 'what is rust')" VENDOR
api DELETE /api/guardrails/rules/$RID >/dev/null
sleep 7

# Antigravity Desktop in gateway mode: the gateway's models and answers.
cp "$(command -v curl)" antigravity
AG="https://cloudcode-pa.googleapis.com/v1internal"
ag() { ns $T/antigravity -sS -m 10 --cacert $T/edge-ca.pem -H 'content-type: application/json' -H 'authorization: Bearer ya29.MINE' -d "$2" "$AG:$1" 2>&1 || true; }
R=$(ag fetchAvailableModels '{"project":"p"}')
has   "Antigravity lists the gateway's models" "$R" '"anthropic/claude-x":{'
has   "as placeholder models" "$R" MODEL_PLACEHOLDER_M
has   "described like Google's Gemini models" "$R" PROMPT_TEMPLATER_TYPE_GEMINI
hasnt "Google's own models are gone" "$R" gemini-3-pro-high
has   "the list came from Google first (sign-in stays Google's)" "$(tail -1 vendor.log)" fetchAvailableModels
GEN='{"model":"anthropic/claude-x","project":"p","request":{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}}'
R=$(ag 'streamGenerateContent?alt=sse' "$GEN")
has   "Antigravity chat is answered by the gateway" "$R" '"text":"one '
has   "in Code Assist's envelope" "$R" 'data: {"response":{'
has   "with a trace id" "$R" '"traceId":"'
R=$(ag generateContent "$GEN")
has   "unary answer too" "$R" FROM-GATEWAY-UPSTREAM
has   "unary envelope" "$R" '{"response":{'
has   "token count" "$(ag countTokens '{"request":{"model":"models/anthropic/claude-x","contents":[{"role":"user","parts":[{"text":"hello there"}]}]}}')" totalTokens
if grep -q claude-x vendor.log; then bad "none of it reached Google" "$(grep claude-x vendor.log | head -2)"; else ok "none of it reached Google"; fi
R=$(ag streamGenerateContent '{"model":"anthropic/claude-x","request":{"contents":[{"role":"user","parts":[{"text":"mail a@b.co"}]}]}}')
has   "the gateway's guardrails apply" "$R" "Email address"
R=$(ag generateContent '{"model":"gemini-3-pro-high","request":{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}}')
has   "Google's own models still go to Google" "$R" VENDOR
has   "other apps get Google's list" "$(ns $C -H 'content-type: application/json' -d '{}' $AG:fetchAvailableModels 2>&1)" gemini-3-pro-high

# Claude Desktop's Chat in gateway mode: turns on a gateway model are answered
# by the gateway, and Edge keeps the conversation.
cp "$(command -v curl)" claude-desktop
CD="https://claude.ai/api/organizations/org1/chat_conversations"
cdr() { ns $T/claude-desktop -sS -m 10 --cacert $T/edge-ca.pem -H 'content-type: application/json' -H 'cookie: sessionKey=MINE' "$@" 2>&1 || true; }
turn() { echo "{\"prompt\":\"$1\",\"parent_message_uuid\":\"$2\",\"model\":\"${5:-claude-x}\",\"rendering_mode\":\"messages\",\"turn_message_uuids\":{\"human_message_uuid\":\"$3\",\"assistant_message_uuid\":\"$4\"},\"attachments\":[],\"files\":${6:-[]}}"; }
R=$(cdr -d "$(turn 'first question' 00000000-0000-4000-8000-000000000000 h1 a1)" $CD/c1/completion)
has   "Claude Desktop chat is answered by the gateway" "$R" '"text":"one '
has   "in claude.ai's stream" "$R" '"parent_uuid":"h1"'
has   "with claude.ai's limit event" "$R" "event: message_limit"
N=$(wc -l < upstream.log)
R=$(cdr -d "$(turn 'second question' a1 h2 a2 claude-x '["f1"]')" $CD/c1/completion)
has   "follow-up answered" "$R" '"uuid":"a2"'
L=$(tail -1 upstream.log)
has   "follow-up carries the first question" "$L" "first question"
has   "and the first answer" "$L" "one two three"
has   "and the new question" "$L" "second question"
has   "uploaded file read from claude.ai with the user's session" "$(grep '/files/f1/contents' vendor.log)" "sessionKey=MINE"
has   "and sent to the model" "$L" "served_by"
if grep -q "first question\|second question" vendor.log; then bad "no prompt reached Anthropic" "$(grep -c question vendor.log)"; else ok "no prompt reached Anthropic"; fi
N=$(wc -l < upstream.log)
R=$(cdr -d "$(turn 'second question' a1 h2 a2)" $CD/c1/completion)
has   "a resent turn gets the same answer" "$R" '"text":"one two three"'
[ "$(wc -l < upstream.log)" = "$N" ] && ok "without asking the model again" || bad "without asking the model again" "$(tail -1 upstream.log)"
R=$(cdr -d '{"message_content":"first question","recent_titles":[]}' $CD/c1/title)
has   "title made by Edge" "$R" '{"title":"first question"}'
R=$(cdr "$CD/c1?tree=True&rendering_mode=messages")
has   "conversation view shows Edge's turns" "$R" '"chat_messages":[{'
has   "both answers" "$R" "second question"
has   "on the current branch" "$R" '"current_leaf_message_uuid":"a2"'
has   "with the title" "$R" '"name":"first question"'
R=$(cdr "https://claude.ai/api/organizations/org1/chat_conversations_v2?limit=30")
has   "sidebar shows the title" "$R" '{"name":"first question","uuid":"c1"}'
has   "other rows untouched" "$R" '"name":"Theirs"'
R=$(cdr -d "$(turn 'more' a7 h8 a8)" $CD/c9/completion)
has   "unknown history asks for a new chat" "$R" "Start a new chat"
R=$(cdr -d "$(turn 'mail a@b.co' 00000000-0000-4000-8000-000000000000 h5 a5)" $CD/c5/completion)
has   "the gateway's guardrails apply" "$R" "Email address"
R=$(cdr -d "$(turn 'opus please' 00000000-0000-4000-8000-000000000000 h6 a6 claude-opus-9)" $CD/c6/completion)
has   "Anthropic's other models still go to Anthropic" "$R" VENDOR
cdr -X DELETE $CD/c1 >/dev/null
has   "deleting goes to Anthropic" "$(tail -1 vendor.log)" '"method": "DELETE"'
hasnt "and Edge forgets the chat" "$(cdr "$CD/c1")" "first question"

MSG='{"model":"claude-x","max_tokens":9,"stream":true,"messages":[{"role":"user","content":"hi"}]}'
R=$(ns $C -N -H 'x-api-key: k' -H 'content-type: application/json' -d "$MSG" -w '\nttfb=%{time_starttransfer} total=%{time_total}\n' https://api.anthropic.com/v1/messages 2>&1)
has   "stream completes" "$R" message_stop
echo "$R" | python3 -c 'import re,sys;m=re.search(r"ttfb=([\d.]+) total=([\d.]+)",sys.stdin.read());sys.exit(0 if float(m[2])-float(m[1])>0.5 else 1)' && ok "stream is not buffered" || bad "stream is not buffered" "$R"
MSG='{"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"hi"}]}'

# Cursor (and Grok Build): the agent runs on the device; each model call on
# RunInference is answered by the gateway, in Cursor's protocol.
cp "$(command -v curl)" Cursor
CU=https://agentn.global.api5.cursor.sh; CU2=https://api2.cursor.sh
cur() { python3 "$HERE/cursor.py" request "$1" > cur-$1.bin
  ns $T/Cursor -sS -m 20 --http2 --cacert $T/edge-ca.pem -H 'content-type: application/connect+proto' -H 'connect-protocol-version: 1' \
    -H 'authorization: Bearer CURSOR-SESSION' --data-binary @cur-$1.bin $CU/aiserver.v1.InferenceService/RunInference 2>&1 | python3 "$HERE/cursor.py" decode; }
N=$(wc -l < upstream.log)
R=$(cur text)
has   "Cursor's model call is answered by the gateway" "$R" "text req-0-abcd one "
has   "on an allowed gateway model" "$R" "run_ready model=claude-x"
has   "with no delta requests" "$R" "deltas=no"
has   "the call ends with the whole message" "$R" "content=one two three"
has   "then the invocation" "$R" "invocation_end req-0-abcd"
has   "and the stream" "$R" "stream-end {}"
L=$(tail -1 upstream.log)
has   "Cursor's system prompt reaches the model" "$L" "You are an AI coding assistant"
has   "with Cursor's tools" "$L" "Run a shell command"
hasnt "Cursor's session never reaches the gateway's upstream" "$(tail -n +$((N+1)) upstream.log)" CURSOR-SESSION
R=$(cur tool)
has   "a tool call goes back to Cursor to run" "$R" 'tool_call req-0-abcd toolu_1 Shell {"command": "ls"} complete'
R=$(cur result)
has   "the tool's result goes to the model" "$(tail -1 upstream.log)" TOOL-OUTPUT-a.txt
has   "and the model answers" "$R" "content=one two three"
R=$(cur guard)
has   "the gateway's guardrails apply, shown as Cursor's error" "$R" "invocation_end req-0-abcd error="
has   "with the reason" "$R" "Email address"
P=$(ns $T/Cursor -sS -m 10 --cacert $T/edge-ca.pem -H 'content-type: application/proto' -d '' $CU2/aiserver.v1.AiService/AvailableModels 2>&1 | tr -c '[:print:]' ' ')
has   "Cursor's model picker lists the gateway's models" "$P" "claude-x"
hasnt "and not Cursor's" "$P" VENDOR
has   "Cursor's other calls go to Cursor" "$(ns $T/Cursor -sS -m 10 --cacert $T/edge-ca.pem -X POST $CU/agent.v1.AgentService/WarmUp 2>&1)" VENDOR

# Codex: its picker lists the gateway's models from a managed catalog, and
# its calls on those models are answered by the gateway.
CAT="$T/etc-codex/openguardrails-models.json"
for _ in $(seq 50); do [ -s "$CAT" ] && break; sleep 0.2; done
has   "Codex's catalog lists the gateway's models" "$(cat "$CAT" 2>&1)" '"slug": "anthropic/claude-x"'
has   "built from Codex's own entry" "$(cat "$CAT" 2>&1)" "You are a coding agent."
hasnt "without OpenAI-only reasoning levels" "$(cat "$CAT" 2>&1)" ultra
has   "Codex is pointed at it" "$(cat $T/etc-codex/managed_config.toml)" "model_catalog_json = \"$CAT\""
has   "the admin's own settings stay" "$(cat $T/etc-codex/managed_config.toml)" 'approval_policy = "on-request"'
cp "$(command -v curl)" codex
R=$(ns $T/codex -sS -m 10 --cacert $T/edge-ca.pem -H 'content-type: application/json' -H 'authorization: Bearer sk-CODEX-KEY' \
  -d '{"model":"anthropic/claude-x","input":"hi from codex"}' https://api.openai.com/v1/responses 2>&1 || true)
has   "a Codex call on a catalog model is answered by the gateway" "$R" FROM-GATEWAY-UPSTREAM
hasnt "with the gateway's key, not Codex's" "$(tail -1 upstream.log)" sk-CODEX-KEY
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["apps"]={"codex-cli":"passthrough"};print(json.dumps(c))')" >/dev/null; sleep 7
[ -e "$CAT" ] && bad "Codex left alone: its catalog is taken out" "$CAT still there" || ok "Codex left alone: its catalog is taken out"
hasnt "and only Edge's key leaves the managed config" "$(cat $T/etc-codex/managed_config.toml)" model_catalog_json
has   "the admin's settings still there" "$(cat $T/etc-codex/managed_config.toml)" 'approval_policy = "on-request"'
rm "$T/homes/ann/.codex/models_cache.json"
api PUT /api/edge/config "$(cat policy.json)" >/dev/null; sleep 7
[ -s "$CAT" ] && ok "Codex managed again: the catalog is back" || bad "Codex managed again: the catalog is back" "missing"
has   "with no user's cache, built from Codex's own list (run as nobody)" "$(cat "$CAT" 2>&1)" "You are the bundled agent."

# Claude Code: its /model picker lists the gateway's models from a managed
# settings drop-in of Edge's own; an administrator's picker wins.
CCP="$T/etc-claude-code/managed-settings.d/openguardrails-edge.json"
for _ in $(seq 50); do [ -s "$CCP" ] && break; sleep 0.2; done
has   "Claude Code's picker lists the gateway's models" "$(cat "$CCP" 2>&1)" '"model": "anthropic/claude-x"'
has   "in place of its own lineup" "$(cat "$CCP" 2>&1)" '"replaceBuiltInOptions": true'
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["apps"]={"claude-code":"passthrough"};print(json.dumps(c))')" >/dev/null; sleep 7
[ -e "$CCP" ] && bad "Claude Code left alone: the picker is taken out" "$CCP still there" || ok "Claude Code left alone: the picker is taken out"
has   "the admin's drop-in stays" "$(cat $T/etc-claude-code/managed-settings.d/10-acme.json)" 'Bash(rm:*)'
printf '{"modelPicker": {"options": [{"model": "opus"}]}}' > "$T/etc-claude-code/managed-settings.json"
api PUT /api/edge/config "$(cat policy.json)" >/dev/null; sleep 7
[ -e "$CCP" ] && bad "an administrator's own picker wins" "$CCP written" || ok "an administrator's own picker wins"
rm "$T/etc-claude-code/managed-settings.json"

# Other traffic to a captured address is not ours.
has   "ping to a captured address works" "$(ns ping -c1 -W2 10.99.0.2 2>&1)" "1 received"
ip netns exec $VNS python3 -c 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.bind(("10.99.0.2",5353));d,a=s.recvfrom(99);s.sendto(b"udp-"+d,a)' &
sleep 0.5
has   "UDP to a captured address works" "$(ns python3 -c 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.settimeout(3);s.sendto(b"hi",("10.99.0.2",5353));print(s.recv(99))' 2>&1)" udp-hi
hasnt "other ports are not routed in" "$(ns ip route get 10.99.0.2 ipproto tcp dport 22)" ogr-edge0
has   "the managed port is" "$(ns ip route get 10.99.0.2 ipproto tcp dport 443)" ogr-edge0

has   "an address behind WireGuard is not captured" "$(grep WireGuard edge.log)" 10.77.0.2
hasnt "and has no route" "$(ns ip route show table 20295)" 10.77.0.2

# A 3 MB prompt: userspace TCP must not stall.
python3 -c 'import json;print(json.dumps({"model":"claude-x","max_tokens":9,"messages":[{"role":"user","content":"x"*3000000}]}))' > big.json
has   "3 MB request" "$(ns $C -H 'x-api-key: k' -H 'content-type: application/json' -d @big.json https://api.anthropic.com/v1/messages 2>&1)" FROM-GATEWAY-UPSTREAM
ns bash -c "for i in \$(seq 40); do $C -H 'x-api-key: k' -H 'content-type: application/json' -d '$MSG' https://api.anthropic.com/v1/messages >c.\$i 2>&1 & done; wait"
N=$(grep -l FROM-GATEWAY-UPSTREAM c.* | wc -l); [ "$N" = 40 ] && ok "40 concurrent" || bad "40 concurrent" "$N ok: $(head -c 300 c.1)"

# An app that does not trust our CA breaks once, then is relayed.
cp "$(command -v curl)" pinned-app
P="$T/pinned-app -sS -m 10 --cacert $T/vca.pem"
post $P -H 'x-api-key: k' >/dev/null
has   "app rejecting our CA is relayed afterwards" "$(post $P -H 'x-api-key: k')" VENDOR
has   "other apps are still intercepted" "$(post $C -H 'x-api-key: k')" FROM-GATEWAY-UPSTREAM

# Approvals: an app seen on the wire is listed, can be denied, and is told why.
sleep 7
has   "observed app is in the catalog" "$(api GET /api/edge/apps)" '"curl"'
api POST /api/edge/approvals '{"kind":"app","keys":["curl"],"status":"denied"}' >/dev/null; sleep 7
R=$(post $C -w ' HTTP %{http_code}' -H 'x-api-key: k')
has   "denied app is told why" "$R" "curl is not approved by your organization's AI policy"
has   "with a 400" "$R" "HTTP 400"
hasnt "denied app's subscription request does not pass either" "$(post $C -H 'authorization: Bearer sk-ant-oat01-MINE')" FROM-GATEWAY
hasnt "denied app not trusting our CA gets nothing" "$(post $V -H 'x-api-key: k')" VENDOR
api POST /api/edge/approvals '{"kind":"app","keys":["curl"],"status":"approved"}' >/dev/null
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["allow_pending"]=False;print(json.dumps(c))')" >/dev/null; sleep 7
has   "approved app works with pending off" "$(post $C -H 'x-api-key: k')" FROM-GATEWAY-UPSTREAM
cp "$(command -v curl)" newapp
has   "pending app is stopped with pending off" "$(ns $T/newapp -sS -m 10 --cacert $T/edge-ca.pem -H 'content-type: application/json' -d "$MSG" https://api.anthropic.com/v1/messages 2>&1)" "newapp is not approved"
api PUT /api/edge/config "$(cat policy.json)" >/dev/null; sleep 7

# Policy changes reach the device.
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["domains"][0]["mode"]="block";print(json.dumps(c))')" >/dev/null; sleep 7
hasnt "blocked domain" "$(post $C -H 'x-api-key: k')" FROM-GATEWAY-UPSTREAM
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["apps"]={"curl":"passthrough"};print(json.dumps(c))')" >/dev/null; sleep 7
has   "app passthrough" "$(post $V -H 'x-api-key: k')" VENDOR
api PUT /api/edge/config "$(cat policy.json)" >/dev/null; sleep 7
has   "policy restored" "$(post $C -H 'x-api-key: k')" FROM-GATEWAY-UPSTREAM
# Gateway down: no silent bypass.
api PUT /api/edge/config "$(python3 -c 'import json;c=json.load(open("policy.json"));c["domains"].append({"host":"extra.example.com","routes":[]});print(json.dumps(c))')" >/dev/null; sleep 38
has   "a host added to the policy is captured" "$(ns ip route show table 20295)" 10.99.0.3
api PUT /api/edge/config "$(cat policy.json)" >/dev/null; sleep 38
hasnt "a host taken out is let go" "$(ns ip route show table 20295)" 10.99.0.3
pkill -9 -f "app-dir $T/app"; sleep 0.5
R=$(post $C -H 'x-api-key: k'); has "gateway down is an error, not a bypass" "$R" unreachable

# Crash: the machine must keep its network.
pkill -9 -f "$EDGE run"; sleep 1
has   "after kill -9 traffic flows directly" "$(post $V -H 'x-api-key: k')" VENDOR
# Restart offline from the cached policy, then stop cleanly.
start_edge
has   "offline start still captures (cannot sign, fail open)" "$(post $V -H 'x-api-key: k')" VENDOR
pkill -TERM -f "$EDGE run"; sleep 2
hasnt "clean stop removes rules" "$(ns ip rule)" 20295
echo "passed $PASS, failed $FAIL"; [ $FAIL -eq 0 ]
