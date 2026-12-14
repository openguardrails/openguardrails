#!/usr/bin/env bash
# Lint and test the tray build (feature `desktop`) for Linux in a container
# with GTK and WebKitGTK, so the build machine needs none of them.
#   edge/e2e/desktop-build.sh            (from the repository root)
set -euo pipefail
docker image inspect ogr-edge-desktop-build >/dev/null 2>&1 || docker build -q -t ogr-edge-desktop-build - >/dev/null <<'D'
FROM ubuntu:22.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ca-certificates build-essential pkg-config \
    libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev libxdo-dev >/dev/null
D
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/h -e CARGO_HOME=/h/.cargo -e RUSTUP_HOME=/h/.rustup \
  -v "$HOME/.cargo:/h/.cargo" -v "$HOME/.rustup:/h/.rustup" -v "$PWD:/src" -w /src \
  -e CARGO_TARGET_DIR=/src/target/desktop ogr-edge-desktop-build \
  bash -c 'export PATH=/h/.cargo/bin:$PATH; cargo clippy -q -p ogr-edge --features desktop --all-targets -- -D warnings && cargo test -q -p ogr-edge --features desktop && cargo build -q --release -p ogr-edge --features desktop'
