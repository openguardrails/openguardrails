#!/usr/bin/env bash
# Service and trust install in a throwaway systemd container (needs docker).
#   edge/e2e/service.sh <ogr-http> <ogr-edge>
set -uo pipefail
HTTP=$(realpath "$1"); EDGE=$(realpath "$2"); N=ogr-edge-svc; P=0; F=0
T=$(mktemp -d); trap 'docker rm -f $N >/dev/null 2>&1; rm -rf "$T"' EXIT
docker rm -f $N >/dev/null 2>&1
docker image inspect ogr-edge-svc-test >/dev/null 2>&1 || docker build -q -t ogr-edge-svc-test - >/dev/null <<'D' || exit 1
FROM ubuntu:22.04
RUN apt-get update -qq && apt-get install -y -qq systemd systemd-sysv iproute2 ca-certificates curl python3 hostname >/dev/null
CMD ["/sbin/init"]
D
# Root in its own namespaces: TUN and routes stay inside the container.
docker run -d --name $N --cap-add NET_ADMIN --cap-add SYS_ADMIN --security-opt apparmor=unconfined --security-opt seccomp=unconfined --security-opt writable-cgroups=true --cgroupns=private \
  --device /dev/net/tun --tmpfs /run --tmpfs /run/lock -v "$HTTP":/ogr-http:ro -v "$EDGE":/ogr-edge:ro ogr-edge-svc-test >/dev/null || exit 1
x() { docker exec $N bash -c "$1"; }
# Name resolution can be slow behind the host's proxy: rules follow it.
has_rule() { for _ in $(seq 40); do x 'ip rule' | grep -q 20295 && return 0; sleep 0.5; done; return 1; }
ok() { x true 2>/dev/null || { echo "container died"; exit 1; }; if eval "$2"; then P=$((P+1)); echo "PASS $1"; else F=$((F+1)); echo "FAIL $1"; fi; }
for _ in $(seq 40); do x 'systemctl is-system-running 2>/dev/null' | grep -qE "running|degraded" && break; sleep 0.5; done
x true || { docker logs $N 2>&1 | tail -5; echo "systemd did not start in the container"; exit 1; }
x 'mkdir /app; echo "{\"auth_config\":{\"admin_username\":\"a\",\"admin_password\":\"svc-test-pw\",\"is_enabled\":true}}" > /app/config.json; systemd-run -q --unit=gw /ogr-http --app-dir /app --host 127.0.0.1 --port 18080'
for _ in $(seq 40); do x 'curl -fsS localhost:18080/health' >/dev/null 2>&1 && break; sleep 0.5; done
api="curl -sS -u a:svc-test-pw -H content-type:application/json"
x "$api -X POST localhost:18080/api/edge/ca >/dev/null"
TOK=$(x "$api -d '{\"name\":\"s\"}' localhost:18080/api/edge/enrollment-tokens" | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
# Installed before it is enrolled, as a package or an MDM does.
x '/ogr-edge service install' >/dev/null 2>&1; sleep 3
ok "service runs before enrollment" "[ \"\$(x 'systemctl is-active ogr-edge')\" = active ]"
# Unhealthy until enrolled, so the command exits 1: only its text matters.
ok "diagnostics say not signed in" "x '/usr/local/bin/ogr-edge diagnostics || true' | grep -q 'Not signed in'"
# The managed configuration enrolls it, and the CA is trusted without asking.
x "mkdir -p /etc/openguardrails-edge && printf '{\"base_url\": \"http://127.0.0.1:18080\", \"enrollment_token\": \"%s\"}' $TOK > /etc/openguardrails-edge/config.json"
wait_for() { for _ in $(seq 40); do "$@" && return 0; sleep 0.5; done; return 1; }
enrolled() { x 'test -s /var/lib/ogr-edge/identity.json'; }
trusted() { x '/usr/local/bin/ogr-edge status' 2>/dev/null | grep -q '"ca_trusted": true'; }
listed() { x "$api localhost:18080/api/edge/devices" | grep -q hostname; }
ok "managed configuration enrolls the device" "wait_for enrolled"
ok "CA trusted by the service itself" "wait_for trusted"
ok "device listed by the gateway" "wait_for listed"
ok "service active" "[ \"\$(x 'systemctl is-active ogr-edge')\" = active ]"
ok "service enabled at boot" "[ \"\$(x 'systemctl is-enabled ogr-edge')\" = enabled ]"
ok "capture rule present" "has_rule"
ok "a build without the tray installs no login item" "! x 'ls /etc/xdg/autostart/ogr-edge-tray.desktop' >/dev/null 2>&1"
ok "identity is owner-only" "[ \"\$(x 'stat -c %a /var/lib/ogr-edge/identity.json')\" = 600 ]"
x 'systemctl kill -s KILL ogr-edge'; sleep 8
ok "restarts after a crash" "[ \"\$(x 'systemctl is-active ogr-edge')\" = active ]"
ok "install again updates in place" "x '/ogr-edge service install' && sleep 2 && [ \"\$(x 'systemctl is-active ogr-edge')\" = active ]"
docker restart -t 20 $N >/dev/null; for _ in $(seq 40); do [ "$(x 'systemctl is-active ogr-edge' 2>/dev/null)" = active ] && break; sleep 0.5; done; sleep 2
ok "back after a reboot, with the gateway down" "has_rule"
x '/usr/local/bin/ogr-edge service uninstall'; sleep 2
ok "uninstall stops it" "[ \"\$(x 'systemctl is-active ogr-edge')\" != active ]"
ok "uninstall leaves no rule" "! x 'ip rule' | grep -q 20295"
ok "uninstall leaves no unit or binary" "! x 'ls /etc/systemd/system/ogr-edge.service /usr/local/bin/ogr-edge' >/dev/null 2>&1"
x '/ogr-edge trust remove'
ok "CA removed" "! x 'ls /usr/local/share/ca-certificates/ogr-edge-ca.crt /etc/ssl/certs/ogr-edge-ca.pem' >/dev/null 2>&1"
[ $F -ne 0 ] && x 'journalctl -u ogr-edge --no-pager -o cat | grep -vE "route addr|resolve" | tail -25'
echo "passed $P, failed $F"; [ $F -eq 0 ]
