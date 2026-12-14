#!/usr/bin/env bash
# Real agents through Edge, in a private network namespace with internet access.
# Agent configs are used from temporary copies; host routes, trust store and
# services stay as they are (one temporary NAT rule for the namespace subnet).
#   sudo edge/e2e/agents.sh <ogr-http> <ogr-edge> <user> <lan model ip:port> <model>
set -uo pipefail
HTTP=$(realpath "$1"); EDGE=$(realpath "$2"); U=$3; LAN=$4; MODEL=$5
LANIP=${LAN%:*}; LANPORT=${LAN#*:}
NS=ogragent; NET=10.98.0; T=$(mktemp -d); chmod 755 "$T"; H=$(eval echo "~$U")
N22=$(ls -d $H/.nvm/versions/node/v22* | tail -1)/bin; N24=$(ls -d $H/.nvm/versions/node/v24* | tail -1)/bin
ns() { ip netns exec $NS "$@"; }
# BASE=1 runs the agents on the host, without Edge, for comparison.
if [ -n "${BASE:-}" ]; then PRE=(); else PRE=(ip netns exec $NS); fi
AS=("${PRE[@]}" sudo -u "$U" -H env -C "$T/work" PATH="$H/.local/bin:$N22:/usr/bin:/bin")
cleanup() {
  pkill -TERM -f "$EDGE run" 2>/dev/null; sleep 1
  pkill -9 -f "app-dir $T/app" 2>/dev/null
  ip netns pids $NS 2>/dev/null | xargs -r kill -9 2>/dev/null
  ip netns del $NS 2>/dev/null; ip link del ograg0 2>/dev/null
  iptables -t nat -D POSTROUTING -s $NET.0/24 ! -d $NET.0/24 -j MASQUERADE 2>/dev/null
  rm -rf "/etc/netns/$NS" "$T/hermes" "$T/openclaw" "$T/openclaw2" "$T/dsh" "$T/state" "$T/app"
  cp "$T/edge.log" /tmp/ogr-agents-edge.log 2>/dev/null; chmod 644 /tmp/ogr-agents-edge.log 2>/dev/null
  rm -rf "$T"
}
trap cleanup EXIT
ip netns add $NS
ip link add ograg0 type veth peer name ograg1 netns $NS
ip addr add $NET.254/24 dev ograg0; ip link set ograg0 up
ns ip addr add $NET.1/24 dev ograg1; ns ip link set ograg1 up; ns ip link set lo up
ns ip route add default via $NET.254
iptables -t nat -A POSTROUTING -s $NET.0/24 ! -d $NET.0/24 -j MASQUERADE
mkdir -p /etc/netns/$NS; echo 'nameserver 223.5.5.5' > /etc/netns/$NS/resolv.conf
cp -a /etc/ssl /etc/netns/$NS/ssl
cd "$T"; mkdir work app; chown "$U" work app; PW=$(openssl rand -hex 12)
cat > app/config.json <<J
{ "auth_config": {"admin_username": "admin", "admin_password": "$PW", "is_enabled": true},
  "client": {"enable_logging": true, "enforce_auth_on_inference": true},
  "providers": {"openai": {"keys": [], "network_config": {}}} }
J
chown "$U" app/config.json; chmod 600 app/config.json
sudo -u "$U" "$HTTP" --app-dir "$T/app" --host $NET.254 --port 18080 >gateway.log 2>&1 &
for _ in $(seq 50); do curl -fsS $NET.254:18080/health >/dev/null 2>&1 && break; sleep 0.2; done
api() { curl -sS -u "admin:$PW" -H 'content-type: application/json' -X "$1" "http://$NET.254:18080$2" ${3:+-d "$3"}; }
# The upstream model, its limits and a virtual key, through the management API.
CTX=262144; MAXOUT=32768
api POST /api/providers '{"provider":"t3090","network_config":{"base_url":"http://'$LAN'/v1","default_request_timeout_in_seconds":600},"custom_provider_config":{"base_provider_type":"openai"},"keys":[{"name":"t3090","value":"empty","models":["'$MODEL'"],"weight":1}]}' | head -c 160; echo
api PUT /api/models/datasheet/overrides '{"provider":"t3090","model":"'$MODEL'","mode":"chat","is_custom":true,"pricing_patch":{"max_input_tokens":'$CTX',"max_output_tokens":'$MAXOUT',"input_cost_per_token":0,"output_cost_per_token":0}}' | head -c 300; echo
VK=$(api POST /api/governance/virtual-keys '{"name":"agents","provider_configs":[{"provider":"t3090","allowed_models":["'$MODEL'"]},{"provider":"openai","allowed_models":["*"]}]}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["virtual_key"]["value"])')
GW=http://$NET.254:18080/v1
echo "limits in OGR: $(api GET "/api/models/details?provider=t3090" | python3 -c 'import json,sys;print([{k:m.get(k) for k in ("name","context_length","max_output_tokens")} for m in json.load(sys.stdin)["models"]])' 2>&1)"
echo "no key:   $(curl -sS -o /dev/null -w '%{http_code}' $GW/chat/completions -H 'content-type: application/json' -d '{"model":"t3090/'$MODEL'","messages":[{"role":"user","content":"hi"}]}')"
echo "with key: $(curl -sS -o /dev/null -w '%{http_code}' $GW/chat/completions -H "authorization: Bearer $VK" -H 'content-type: application/json' -d '{"model":"t3090/'$MODEL'","max_tokens":4,"messages":[{"role":"user","content":"hi"}]}')"
api POST /api/edge/ca >/dev/null
TOK=$(api POST /api/edge/enrollment-tokens '{"name":"agents","virtual_key":"'$VK'"}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
api GET /api/edge/config | python3 -c '
import json,sys
c=json.load(sys.stdin); c["poll_interval_seconds"]=5
c["domains"].append({"host":"'$LANIP'","port":'$LANPORT',"tls":False,"routes":[{"path":"/v1/chat/completions","target":"/openai"},{"path":"/v1/models","target":"/openai"}]})
json.dump(c,open("policy.json","w"))'
api PUT /api/edge/config "$(cat policy.json)" | head -c 120; echo
export OGR_EDGE_STATE_DIR="$T/state" RUST_LOG=ogr_edge=debug
ns "$EDGE" enroll --gateway http://$NET.254:18080 --allow-http --token "$TOK" >/dev/null || { cat gateway.log; exit 1; }
# Real system trust, inside the namespace only.
ns "$EDGE" ca > ca.pem; cat ca.pem >> /etc/netns/$NS/ssl/certs/ca-certificates.crt
ns "$EDGE" run >edge.log 2>&1 &
for _ in $(seq 50); do ns ip route show table 20295 2>/dev/null | grep -q "$LANIP" && break; sleep 0.3; done
echo "routes: $(ns ip route show table 20295 | wc -l) v4, trusted: $(grep -c 'not trusted' edge.log | sed 's/^0$/yes/')"
ns curl -sS -m 10 -o /dev/null -w 'plain internet: %{http_code}\n' https://www.baidu.com

run() { # name, command...
  local name=$1 mark; shift; mark=$(wc -l < edge.log)
  echo "=== $name"
  timeout 240 "$@" </dev/null >out.txt 2>&1; local rc=$?
  { [ $rc = 0 ] && grep -q 391 out.txt; } && echo "OK" || { echo "NO REPLY (rc $rc)"; tail -c 900 out.txt; echo; }
  tail -n +$((mark+1)) edge.log | grep -E ' request app=|WARN|handshake|relaying' | sed -E 's/^[^ ]+ +//' | sort | uniq -c | sort -rn | head -12
}
ASK="What is 17 times 23? Answer with the number only."
if [[ " ${ONLY:-codex hermes openclaw dsh} " == *codex* ]]; then
run "codex (ChatGPT sign-in)" "${AS[@]}" codex exec --skip-git-repo-check -s read-only "$ASK"
run "codex, with a tool call" "${AS[@]}" codex exec --skip-git-repo-check -s read-only "Run the shell command: expr 17 '*' 23  and tell me its output."
fi
mkdir hermes openclaw dsh dsh/profiles; cp $H/.hermes/config.yaml hermes/ 2>/dev/null; cp $H/.openclaw/openclaw.json openclaw/
chown -R "$U" hermes openclaw dsh; chmod 700 hermes openclaw dsh
hermes() { # base url, model, key
  printf 'model:\n  provider: custom\n  base_url: %s\n  default: %s\n  api_key: %s\n' "$1" "$2" "$3" > hermes/config.yaml
}
openclaw() { # dir, base url, model, key
  python3 - "$@" $CTX $MAXOUT <<'P'
import json,sys
d,url,model,key,ctx,out=sys.argv[1:7]; p=d+"/openclaw.json"; c=json.load(open(p)); o=c["models"]["providers"]["ogr"]
o["baseUrl"]=url; o["apiKey"]=key; o["models"][0].update(id=model,name=model,contextWindow=int(ctx),maxTokens=int(out))
c["agents"]["defaults"]["model"]["primary"]="ogr/"+model; json.dump(c,open(p,"w"))
P
}
dshcfg() { # base url, model
  cat > dsh/profiles/ogrtest/cordis.patch.yml <<Y
- id: llm-pi-ai
  config:
    providers:
      ogr:
        displayName: OpenGuardrails
        apiKeyEnv: OGR_TEST_KEY
        api: openai-completions
        baseURL: $1
        streamIdleTimeoutMs: 1800000
        compat:
          supportsDeveloperRole: false
        models:
          - id: $2
            name: $2
            contextWindow: $CTX
            maxTokens: $MAXOUT
- id: agent-default-model
  config:
    provider: ogr
    model: $2
Y
}
run_oc() { run "$1" "${AS[@]}" env PATH="$N24:/usr/bin:/bin" OPENCLAW_STATE_DIR="$T/$2" OPENCLAW_CONFIG_PATH="$T/$2/openclaw.json" openclaw agent --local --agent main --session-id "ogr$RANDOM" -m "$ASK"; }
cp -rp openclaw openclaw2
cp -r $H/.dsh/profiles/ogrtest dsh/profiles/; ln -s $H/.dsh/profiles/node_modules dsh/profiles/node_modules
hermes $GW t3090/$MODEL "$VK"; run "hermes, OpenGuardrails URL" "${AS[@]}" env HERMES_HOME="$T/hermes" hermes -z "$ASK"
hermes http://$LAN/v1 $MODEL empty; run "hermes, LAN model URL (captured)" "${AS[@]}" env HERMES_HOME="$T/hermes" hermes -z "$ASK"
openclaw openclaw $GW t3090/$MODEL "$VK"; run_oc "openclaw, OpenGuardrails URL" openclaw
openclaw openclaw2 http://$LAN/v1 $MODEL empty; run_oc "openclaw, LAN model URL (captured)" openclaw2
dshcfg $GW t3090/$MODEL; chown -R "$U" dsh; run "dsh, OpenGuardrails URL" "${AS[@]}" env DSH_HOME="$T/dsh" OGR_TEST_KEY="$VK" dsh ogrtest "$ASK"
dshcfg http://$LAN/v1 $MODEL; run "dsh, LAN model URL (captured)" "${AS[@]}" env DSH_HOME="$T/dsh" OGR_TEST_KEY=empty dsh ogrtest "$ASK"
sleep 6 # logs are written in batches
echo "=== what the test gateway logged"
api GET '/api/logs?limit=50' | python3 -c '
import json,sys
for l in json.load(sys.stdin).get("logs",[]):
    m=l.get("metadata") or {}
    print(l.get("status"),l.get("provider"),l.get("model"),"app="+str(m.get("app_key") if isinstance(m,dict) else m),"vk="+str(l.get("virtual_key_name") or (l.get("virtual_key") or {}).get("name")),"tokens="+str((l.get("token_usage") or {}).get("total_tokens")))' | sort | uniq -c
