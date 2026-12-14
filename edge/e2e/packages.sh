#!/usr/bin/env bash
# Install, enroll and remove the Linux packages in throwaway systemd
# containers (needs docker). Packages from edge/package/linux.sh.
#   edge/e2e/packages.sh <ogr-http> <dist-dir>
set -uo pipefail
HTTP=$(realpath "$1"); DIST=$(realpath "$2"); P=0; F=0
N=ogr-edge-pkg; trap 'docker rm -f $N >/dev/null 2>&1' EXIT
x() { docker exec $N bash -c "$1"; }
ok() { if eval "$2"; then P=$((P+1)); echo "PASS $1"; else F=$((F+1)); echo "FAIL $1"; fi; }
wait_for() { for _ in $(seq 60); do "$@" && return 0; sleep 0.5; done; return 1; }
boot() { # image
  docker rm -f $N >/dev/null 2>&1
  docker run -d --name $N --cap-add NET_ADMIN --cap-add SYS_ADMIN --security-opt apparmor=unconfined --security-opt seccomp=unconfined \
    --security-opt writable-cgroups=true --cgroupns=private --device /dev/net/tun --tmpfs /run --tmpfs /run/lock \
    -v "$HTTP":/ogr-http:ro -v "$DIST":/dist:ro "$1" >/dev/null || exit 1
  for _ in $(seq 60); do x 'systemctl is-system-running 2>/dev/null' | grep -qE "running|degraded" && break; sleep 0.5; done
}
active() { [ "$(x 'systemctl is-active ogr-edge' 2>/dev/null)" = active ]; }
enrolled() { x 'test -s /var/lib/ogr-edge/identity.json'; }
trusted() { x 'ogr-edge status' 2>/dev/null | grep -q '"ca_trusted": true'; }

# --- Debian/Ubuntu, service only, with a gateway in the same container.
docker image inspect ogr-edge-svc-test >/dev/null 2>&1 || docker build -q -t ogr-edge-svc-test - >/dev/null <<'D'
FROM ubuntu:22.04
RUN apt-get update -qq && apt-get install -y -qq systemd systemd-sysv iproute2 ca-certificates curl python3 hostname >/dev/null
CMD ["/sbin/init"]
D
boot ogr-edge-svc-test
x 'mkdir /app; echo "{\"auth_config\":{\"admin_username\":\"a\",\"admin_password\":\"pkg-test-pw\",\"is_enabled\":true}}" > /app/config.json; systemd-run -q --unit=gw /ogr-http --app-dir /app --host 127.0.0.1 --port 18080'
for _ in $(seq 40); do x 'curl -fsS localhost:18080/health' >/dev/null 2>&1 && break; sleep 0.5; done
api="curl -sS -u a:pkg-test-pw -H content-type:application/json"
x "$api -X POST localhost:18080/api/edge/ca >/dev/null"
TOK=$(x "$api -d '{\"name\":\"p\"}' localhost:18080/api/edge/enrollment-tokens" | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])')
DEB=$(cd "$DIST" && ls openguardrails-edge-headless_*.deb | head -1)
ok "deb installs" "x 'dpkg -i /dist/$DEB' >/dev/null"
ok "deb: service runs before enrollment" "wait_for active"
ok "deb: the service runs the packaged binary" "x 'systemctl cat ogr-edge' | grep -q 'ExecStart=/usr/bin/ogr-edge'"
ok "deb: no copy in /usr/local/bin" "! x 'test -e /usr/local/bin/ogr-edge'"
x "mkdir -p /etc/openguardrails-edge && printf '{\"base_url\": \"http://127.0.0.1:18080\", \"enrollment_token\": \"%s\"}' $TOK > /etc/openguardrails-edge/config.json"
ok "deb: managed configuration enrolls it" "wait_for enrolled"
ok "deb: CA trusted by the service" "wait_for trusted"
ok "deb: upgrade in place keeps it enrolled" "x 'dpkg -i /dist/$DEB' >/dev/null && wait_for active && enrolled"
ok "deb: remove stops it and removes the CA" "x 'dpkg -r openguardrails-edge-headless' >/dev/null && ! active && ! x 'ls /usr/local/share/ca-certificates/ogr-edge-ca.crt' 2>/dev/null"
ok "deb: remove leaves no unit or binary" "! x 'ls /etc/systemd/system/ogr-edge.service /usr/bin/ogr-edge' >/dev/null 2>&1"
ok "deb: purge removes state" "x 'dpkg -P openguardrails-edge-headless' >/dev/null && ! x 'test -e /var/lib/ogr-edge'"

# --- With the tray: its libraries resolve and the login item is installed.
DDEB=$(cd "$DIST" && ls openguardrails-edge_*.deb | head -1)
ok "desktop deb installs with its dependencies" "x 'apt-get update -qq >/dev/null; DEBIAN_FRONTEND=noninteractive apt-get install -y -qq /dist/$DDEB >/dev/null 2>&1'"
ok "desktop: every library resolves" "! x 'ldd /usr/bin/ogr-edge' | grep -q 'not found'"
ok "desktop: tray command present" "x '/usr/bin/ogr-edge tray --help' >/dev/null"
ok "desktop: tray starts at login" "x 'grep -q \"Exec=/usr/bin/ogr-edge tray\" /etc/xdg/autostart/ogr-edge-tray.desktop'"
ok "desktop: remove takes the login item" "x 'apt-get remove -y -qq openguardrails-edge >/dev/null 2>&1' && ! x 'test -e /etc/xdg/autostart/ogr-edge-tray.desktop'"

# --- RHEL family.
docker image inspect ogr-edge-el9-test >/dev/null 2>&1 || docker build -q -t ogr-edge-el9-test - >/dev/null <<'D'
FROM rockylinux:9
RUN dnf -q -y install systemd iproute ca-certificates procps-ng >/dev/null && dnf clean all >/dev/null
CMD ["/sbin/init"]
D
boot ogr-edge-el9-test
RPM=$(cd "$DIST" && ls openguardrails-edge-headless-*.rpm | head -1)
ok "rpm installs" "x 'rpm -i /dist/$RPM' >/dev/null"
ok "rpm: service runs before enrollment" "wait_for active"
ok "rpm: diagnostics say not signed in" "x 'ogr-edge diagnostics || true' | grep -q 'Not signed in'"
ok "rpm: erase stops it and leaves no unit" "x 'rpm -e openguardrails-edge-headless' >/dev/null && ! active && ! x 'test -e /etc/systemd/system/ogr-edge.service'"
echo "passed $P, failed $F"; [ $F -eq 0 ]
