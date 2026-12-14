#!/usr/bin/env bash
# Build the Linux packages in containers (needs docker; nothing is installed
# on the build machine). From the repository root:
#   edge/package/linux.sh [out-dir]
# Produces, for this machine's architecture (Ubuntu 22.04+ / Debian 12+,
# RHEL 9+ / Fedora):
#   openguardrails-edge_<v>_<arch>.deb           tray + service (desktops)
#   openguardrails-edge-headless_<v>_<arch>.deb  service only (servers)
#   openguardrails-edge-headless-<v>.<arch>.rpm  service only
set -euo pipefail
OUT=$(realpath -m "${1:-dist}"); mkdir -p "$OUT"
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$V" ] || { echo "no workspace version in Cargo.toml"; exit 1; }
DEB_ARCH=$(dpkg --print-architecture 2>/dev/null || echo amd64)
RPM_ARCH=$(uname -m)
H=$(dirname "$0")
run() { # image, target dir, cargo args...
  local img=$1 dir=$2; shift 2
  docker run --rm -u "$(id -u):$(id -g)" -e HOME=/h -e CARGO_HOME=/h/.cargo -e RUSTUP_HOME=/h/.rustup \
    -v "$HOME/.cargo:/h/.cargo" -v "$HOME/.rustup:/h/.rustup" -v "$PWD:/src" -w /src \
    -e CARGO_TARGET_DIR=/src/target/$dir "$img" bash -c "export PATH=/h/.cargo/bin:\$PATH; cargo $*"
}
# Service only, against glibc 2.34 so one binary serves RHEL 9 and Ubuntu 22.04+.
docker image inspect ogr-edge-build-el9 >/dev/null 2>&1 || docker build -q -t ogr-edge-build-el9 - >/dev/null <<'D'
FROM rockylinux:9
RUN dnf -q -y install gcc make pkgconf rpm-build >/dev/null && dnf clean all >/dev/null
D
run ogr-edge-build-el9 pkg-headless build -q --release -p ogr-edge
# With the tray: GTK and WebKitGTK 4.1 (Ubuntu 22.04+, Debian 12+).
"$H/../e2e/desktop-build.sh" >/dev/null 2>&1 || true
docker image inspect ogr-edge-desktop-build >/dev/null
run ogr-edge-desktop-build desktop build -q --release -p ogr-edge --features desktop

stage() { # dir, binary
  rm -rf "$1"; install -Dm755 "$2" "$1/usr/bin/ogr-edge"
  install -Dm644 /dev/stdin "$1/usr/share/doc/openguardrails-edge/README" <<'R'
OpenGuardrails Edge: governs AI apps on this device through your OpenGuardrails gateway.
Point it at the gateway with /etc/openguardrails-edge/config.json:
  {"base_url": "https://openguardrails.example.com", "enrollment_token": "<token>"}
or sign in from the tray. Check it with: ogr-edge diagnostics
R
}
deb() { # name, binary, depends, conflicts, description
  local d; d=$(mktemp -d); stage "$d" "$2"; mkdir -p "$d/DEBIAN"
  cat > "$d/DEBIAN/control" <<C
Package: $1
Version: $V
Architecture: $DEB_ARCH
Maintainer: OpenGuardrails <https://openguardrails.com>
Homepage: https://openguardrails.com
Section: net
Priority: optional
Depends: $3
Recommends: libnss3-tools
Conflicts: $4
Replaces: $4
Description: $5
 Routes AI apps' traffic on this device through the organization's
 OpenGuardrails gateway, enforces app and MCP approvals, and reports the
 device's AI apps and MCP servers.
C
  install -m755 "$H/postinst" "$H/prerm" "$H/postrm" "$d/DEBIAN/"
  docker run --rm -u "$(id -u):$(id -g)" -v "$d:/p" -v "$OUT:/o" ogr-edge-desktop-build dpkg-deb --root-owner-group -Zxz --build /p "/o/${1}_${V}_${DEB_ARCH}.deb" >/dev/null
  rm -rf "$d"
}
deb openguardrails-edge target/desktop/release/ogr-edge \
  "iproute2, ca-certificates, libgtk-3-0, libwebkit2gtk-4.1-0, libayatana-appindicator3-1, libxdo3" \
  openguardrails-edge-headless "OpenGuardrails Edge (tray and service)"
deb openguardrails-edge-headless target/pkg-headless/release/ogr-edge \
  "iproute2, ca-certificates" openguardrails-edge "OpenGuardrails Edge (service only)"

# RPM, service only.
d=$(mktemp -d); stage "$d/root" target/pkg-headless/release/ogr-edge
cat > "$d/edge.spec" <<S
Name: openguardrails-edge-headless
Version: $V
Release: 1
Summary: OpenGuardrails Edge (service only)
License: Apache-2.0
URL: https://openguardrails.com
Requires: iproute ca-certificates
Recommends: nss-tools
%description
Routes AI apps' traffic on this device through the organization's OpenGuardrails gateway.
%install
cp -a /w/root/. %{buildroot}/
%files
/usr/bin/ogr-edge
/usr/share/doc/openguardrails-edge/README
%post
$(sed -n '/^# --- body/,$p' "$H/postinst")
%preun
if [ "\$1" -eq 0 ]; then
$(sed -n '/^# --- body/,$p' "$H/prerm")
fi
%postun
if [ "\$1" -eq 0 ]; then rm -rf /var/lib/ogr-edge; fi
S
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$d:/w" -v "$OUT:/o" ogr-edge-build-el9 bash -c \
  "rpmbuild -bb --quiet --define '_rpmdir /o' --define '_build_name_fmt %{NAME}-%{VERSION}.%{ARCH}.rpm' --define '__strip /bin/true' /w/edge.spec"
rm -rf "$d"
ls -l "$OUT"
