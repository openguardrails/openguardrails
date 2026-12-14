#!/usr/bin/env bash
# Build the macOS installer package (Apple Silicon) on a Mac. From the
# repository root:
#   edge/package/macos.sh [out-dir]
# Signing: set OGR_EDGE_SIGN_APP and OGR_EDGE_SIGN_INSTALLER to the
# "Developer ID Application/Installer: …" identities; unsigned otherwise.
set -euo pipefail
OUT=$(cd "$(dirname "${1:-dist}")" && pwd)/$(basename "${1:-dist}"); mkdir -p "$OUT"
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$V" ] || { echo "no workspace version in Cargo.toml"; exit 1; }
cargo build -q --release -p ogr-edge --features desktop --target aarch64-apple-darwin
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
# Only our own directory is in the payload: the installer resets the owner
# and mode of every directory it lists, and /usr/local/bin may be someone's.
DEST="/Library/Application Support/OpenGuardrails Edge"
install -d "$W/root" "$W/scripts"
install -m755 target/aarch64-apple-darwin/release/ogr-edge "$W/root/ogr-edge"
if [ -n "${OGR_EDGE_SIGN_APP:-}" ]; then
  codesign --force --options runtime --timestamp --sign "$OGR_EDGE_SIGN_APP" "$W/root/ogr-edge"
fi
cat > "$W/scripts/postinstall" <<'S'
#!/bin/sh
# Installs (or updates) the system service, then starts the menu-bar agent
# for whoever is signed in; later sign-ins start it from its LaunchAgent.
# The service copies itself to /usr/local/bin/ogr-edge.
"/Library/Application Support/OpenGuardrails Edge/ogr-edge" service install || exit 1
user=$(stat -f %Su /dev/console)
if [ -n "$user" ] && [ "$user" != root ]; then
  uid=$(id -u "$user")
  launchctl bootout "gui/$uid/com.openguardrails.edge.tray" 2>/dev/null || true
  launchctl bootstrap "gui/$uid" /Library/LaunchAgents/com.openguardrails.edge.tray.plist 2>/dev/null || true
fi
exit 0
S
chmod 755 "$W/scripts/postinstall"
PKG="$OUT/openguardrails-edge-$V-macos-arm64.pkg"
# Assembled by hand rather than with pkgbuild, which packs extended
# attributes (com.apple.provenance) as ._ files.
X="$W/expanded"; mkdir -p "$X/Scripts"
( cd "$W/root" && find . | LC_ALL=C sort | cpio -o --format odc --quiet -R 0:0 ) | gzip -9 > "$X/Payload"
# pkgutil --flatten archives the Scripts directory itself (inverse of --expand).
install -m755 "$W/scripts/postinstall" "$X/Scripts/postinstall"
# Owned by root:wheel on install, whoever built it.
( cd "$W/root" && find . | LC_ALL=C sort | while read -r p; do
    if [ -d "$p" ]; then printf '%s\t40755\t0/0\n' "$p"
    else printf '%s\t100755\t0/0\t%s\t%s\n' "$p" "$(stat -f %z "$p")" "$(cksum "$p" | cut -d' ' -f1)"; fi
  done ) > "$W/bom.txt"
mkbom -i "$W/bom.txt" "$X/Bom"
files=$(find "$W/root" -type f | wc -l | tr -d ' ')
kb=$(du -sk "$W/root" | cut -f1)
cat > "$X/PackageInfo" <<P
<?xml version="1.0" encoding="utf-8"?>
<pkg-info format-version="2" identifier="com.openguardrails.edge" version="$V" install-location="$DEST" auth="root">
  <payload numberOfFiles="$files" installKBytes="$kb"/>
  <scripts><postinstall file="./postinstall"/></scripts>
</pkg-info>
P
rm -f "$PKG"
pkgutil --flatten "$X" "$PKG"
if [ -n "${OGR_EDGE_SIGN_INSTALLER:-}" ]; then
  productsign --timestamp --sign "$OGR_EDGE_SIGN_INSTALLER" "$PKG" "$PKG.signed" && mv "$PKG.signed" "$PKG"
fi
ls -l "$PKG"
