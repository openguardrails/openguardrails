#!/usr/bin/env bash
# Install the macOS package on this Mac, check it, and remove it again.
# Not enrolled, so nothing is captured meanwhile. Needs sudo.
#   sudo edge/e2e/mac-pkg.sh <pkg>
set -uo pipefail
PKG=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); P=0; F=0
ok() { if eval "$2"; then P=$((P+1)); echo "PASS $1"; else F=$((F+1)); echo "FAIL $1"; fi; }
wait_for() { for _ in $(seq 40); do eval "$1" && return 0; sleep 0.5; done; return 1; }
[ -e "/Library/Application Support/OpenGuardrails Edge/identity.json" ] && { echo "this Mac is enrolled already; not testing over it"; exit 2; }
ok "package installs" "installer -pkg '$PKG' -target / >/dev/null"
ok "service loaded" "wait_for \"launchctl print system/com.openguardrails.edge >/dev/null 2>&1\""
ok "binary in /usr/local/bin" "[ -x /usr/local/bin/ogr-edge ]"
ok "diagnostics say not signed in" "wait_for \"/usr/local/bin/ogr-edge diagnostics | grep -q 'Not signed in'\""
ok "menu-bar agent installed" "[ -f /Library/LaunchAgents/com.openguardrails.edge.tray.plist ]"
U=$(stat -f %Su /dev/console)
ok "menu-bar agent running for $U" "wait_for \"pgrep -u $U -f 'ogr-edge tray' >/dev/null\""
/usr/local/bin/ogr-edge service uninstall >/dev/null 2>&1
launchctl bootout "gui/$(id -u "$U")/com.openguardrails.edge.tray" 2>/dev/null
ok "uninstall leaves nothing behind" "! launchctl print system/com.openguardrails.edge >/dev/null 2>&1 && [ ! -e /usr/local/bin/ogr-edge ] && [ ! -e /Library/LaunchAgents/com.openguardrails.edge.tray.plist ] && ! pkgutil --pkg-info com.openguardrails.edge >/dev/null 2>&1"
echo "passed $P, failed $F"; [ $F -eq 0 ]
