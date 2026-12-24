# syntax=docker/dockerfile:1.7
#
# OpenGuardrails gateway image: `ogr-http` (Console embedded) + the `ogr` CLI.
#
#   docker build -t openguardrails .
#   docker run -p 127.0.0.1:8080:8080 -v ogr-data:/app/data openguardrails
#
# Stages: ui (Console -> ui/dist) -> build (cargo, embeds ui/dist) -> runtime.
# The `prebuilt` target packages binaries that CI already built (release-bin/<arch>/)
# so multi-arch release images do not compile Rust under emulation.

ARG RUST_VERSION=1.99
ARG NODE_VERSION=22

# ---------------------------------------------------------------- Console UI
FROM node:${NODE_VERSION}-bookworm-slim AS ui
WORKDIR /src/ui
COPY ui/package.json ui/package-lock.json ui/.npmrc ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-audit --no-fund --loglevel=error
COPY ui/ ./
RUN npm run build

# ---------------------------------------------------------------- Rust build
FROM rust:${RUST_VERSION}-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
COPY --from=ui /src/ui/dist ./ui/dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ogr-http -p ogr \
 && mkdir -p /out && cp target/release/ogr-http target/release/ogr /out/

# ---------------------------------------------------------------- runtime base
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 ogr \
 && useradd --system --uid 10001 --gid ogr --home-dir /app --shell /usr/sbin/nologin ogr \
 && mkdir -p /app/data \
 && chown -R ogr:ogr /app
ENV OGR_HOST=0.0.0.0 \
    OGR_PORT=8080 \
    OGR_APP_DIR=/app/data \
    OGR_LOG_STYLE=json \
    LOG_LEVEL=info \
    HOME=/app
WORKDIR /app
VOLUME ["/app/data"]
EXPOSE 8080
# `ogr status` exits non-zero unless GET /health answers 2xx.
HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/bin/sh", "-c", "OGR_URL=http://127.0.0.1:${OGR_PORT} ogr --json status >/dev/null"]
USER 10001:10001
ENTRYPOINT ["/usr/bin/tini", "--", "ogr-http"]
LABEL org.opencontainers.image.title="OpenGuardrails" \
      org.opencontainers.image.description="Open-source guardrails that keep humans in control of AI agents" \
      org.opencontainers.image.source="https://github.com/openguardrails/openguardrails" \
      org.opencontainers.image.licenses="Apache-2.0"

# ---------------------------------------------------------------- prebuilt (CI)
# Expects release-bin/<amd64|arm64>/{ogr-http,ogr} in the build context.
FROM runtime AS prebuilt
ARG TARGETARCH
COPY --chmod=755 release-bin/${TARGETARCH}/ogr-http release-bin/${TARGETARCH}/ogr /usr/local/bin/

# ---------------------------------------------------------------- default: from source
FROM runtime AS source
COPY --from=build /out/ogr-http /out/ogr /usr/local/bin/
