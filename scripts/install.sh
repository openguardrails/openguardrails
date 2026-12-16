#!/bin/sh
# OpenGuardrails installer: downloads the release archive for this platform,
# verifies its SHA-256 and installs `ogr` and `ogr-http` into ~/.openguardrails/bin.
#
#   curl -fsSL https://raw.githubusercontent.com/openguardrails/openguardrails/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/openguardrails/openguardrails/main/scripts/install.sh | sh -s -- --json
#   sh install.sh --version v7.0.1 --dir /usr/local/bin
#
# Options:
#   --version TAG   release tag (default: latest; env OGR_VERSION)
#   --dir DIR       install directory (default: $OGR_HOME/bin, OGR_HOME=~/.openguardrails)
#   --base-url URL  where archives + SHA256SUMS live, http(s):// or file://
#                   (env OGR_DOWNLOAD_BASE_URL; default GitHub releases)
#   --json          print one JSON object on stdout (progress goes to stderr)
#
# Non-interactive; never uses sudo. Requires: curl or wget, tar, sha256sum or shasum.
set -eu

REPO="openguardrails/openguardrails"
VERSION="${OGR_VERSION:-latest}"
OGR_HOME="${OGR_HOME:-$HOME/.openguardrails}"
DIR="$OGR_HOME/bin"
BASE="${OGR_DOWNLOAD_BASE_URL:-}"
JSON=0

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --dir) DIR="$2"; shift 2 ;;
    --dir=*) DIR="${1#*=}"; shift ;;
    --base-url) BASE="$2"; shift 2 ;;
    --base-url=*) BASE="${1#*=}"; shift ;;
    --json) JSON=1; shift ;;
    -h|--help) sed -n '2,19p' "$0" 2>/dev/null || true; exit 0 ;;
    *) echo "install.sh: unknown option $1" >&2; exit 1 ;;
  esac
done

say() { echo "[openguardrails] $*" >&2; }
json_str() { printf '"%s"' "$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g')"; }
die() {
  if [ "$JSON" = 1 ]; then
    printf '{"ok":false,"error":%s}\n' "$(json_str "$1")"
  else
    echo "install.sh: error: $1" >&2
  fi
  exit 1
}

# ---------------------------------------------------------------- platform
os=$(uname -s); arch=$(uname -m)
case "$os/$arch" in
  Linux/x86_64|Linux/amd64)   TARGET=x86_64-unknown-linux-gnu ;;
  Linux/aarch64|Linux/arm64)  TARGET=aarch64-unknown-linux-gnu ;;
  Darwin/arm64|Darwin/aarch64) TARGET=aarch64-apple-darwin ;;
  Darwin/x86_64)              TARGET=x86_64-apple-darwin ;;
  *) die "unsupported platform $os/$arch (supported: Linux x86_64/arm64, macOS arm64/x86_64); use Docker or build from source" ;;
esac
ARCHIVE="openguardrails-$TARGET.tar.gz"

if [ -z "$BASE" ]; then
  if [ "$VERSION" = latest ]; then
    BASE="https://github.com/$REPO/releases/latest/download"
  else
    case "$VERSION" in v*) ;; *) VERSION="v$VERSION" ;; esac
    BASE="https://github.com/$REPO/releases/download/$VERSION"
  fi
fi
BASE="${BASE%/}"

# ---------------------------------------------------------------- download
fetch() { # url dest
  case "$1" in
    file://*) cp "${1#file://}" "$2" ;;
    *)
      if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 3 -o "$2" "$1"
      elif command -v wget >/dev/null 2>&1; then wget -q -O "$2" "$1"
      else die "need curl or wget"; fi ;;
  esac
}
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

TMP=$(mktemp -d 2>/dev/null || mktemp -d -t openguardrails)
trap 'rm -rf "$TMP"' EXIT INT TERM

say "downloading $ARCHIVE from $BASE"
fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || die "could not download $BASE/SHA256SUMS (is a release published?)"
EXPECTED=$(awk -v f="$ARCHIVE" '$2 == f || $2 == "*"f {print $1}' "$TMP/SHA256SUMS" | head -n 1)
[ -n "$EXPECTED" ] || die "SHA256SUMS has no entry for $ARCHIVE"
fetch "$BASE/$ARCHIVE" "$TMP/$ARCHIVE" || die "could not download $BASE/$ARCHIVE"
ACTUAL=$(sha256 "$TMP/$ARCHIVE")
[ "$ACTUAL" = "$EXPECTED" ] || die "checksum mismatch for $ARCHIVE: expected $EXPECTED, got $ACTUAL"

tar -xzf "$TMP/$ARCHIVE" -C "$TMP" || die "could not extract $ARCHIVE"
SRC="$TMP/openguardrails-$TARGET"
[ -x "$SRC/ogr-http" ] && [ -x "$SRC/ogr" ] || die "$ARCHIVE does not contain ogr-http and ogr"

# ---------------------------------------------------------------- install
mkdir -p "$DIR" || die "cannot create $DIR"
for exe in ogr-http ogr; do
  cp "$SRC/$exe" "$DIR/.$exe.tmp" && chmod 755 "$DIR/.$exe.tmp" && mv -f "$DIR/.$exe.tmp" "$DIR/$exe" \
    || die "cannot write $DIR/$exe"
done
# Same marker the npx launcher uses to skip re-downloading an identical archive.
[ "$DIR" = "$OGR_HOME/bin" ] && printf '%s\n' "$EXPECTED" > "$DIR/.archive-sha256"

INSTALLED_VERSION=$("$DIR/ogr" --version 2>/dev/null | awk '{print $2}' || true)
ON_PATH=false
case ":$PATH:" in *":$DIR:"*) ON_PATH=true ;; esac
PATH_HINT="export PATH=\"$DIR:\$PATH\""

if [ "$JSON" = 1 ]; then
  printf '{"ok":true,"version":%s,"target":%s,"bin_dir":%s,"ogr":%s,"ogr_http":%s,"sha256":%s,"on_path":%s,"path_hint":%s,"next":%s}\n' \
    "$(json_str "${INSTALLED_VERSION:-unknown}")" "$(json_str "$TARGET")" "$(json_str "$DIR")" \
    "$(json_str "$DIR/ogr")" "$(json_str "$DIR/ogr-http")" "$(json_str "$EXPECTED")" "$ON_PATH" \
    "$(json_str "$PATH_HINT")" "$(json_str "ogr init --start --guardrails recommended")"
else
  say "installed ogr ${INSTALLED_VERSION:-} and ogr-http to $DIR"
  if [ "$ON_PATH" = false ]; then
    say "add it to your PATH:  $PATH_HINT"
  fi
  say "next: ogr init --start --guardrails recommended"
fi
