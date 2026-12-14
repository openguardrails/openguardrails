# openguardrails (npx launcher)

Use the launcher attached to the [OpenGuardrails release](https://github.com/openguardrails/openguardrails/releases/tag/v7.0.0) on Linux or macOS. Pin both the launcher and the gateway when testing an upgrade.

```bash
export OGR_VERSION=v7.0.0
LAUNCHER=https://github.com/openguardrails/openguardrails/releases/download/v7.0.0/openguardrails-7.0.0.tgz
npx -y "$LAUNCHER"                       # gateway + Console on http://localhost:8080
npx -y "$LAUNCHER" --port 9000           # flags go to ogr-http
npx -y "$LAUNCHER" ogr init --guardrails recommended   # run the ogr CLI
npx -y "$LAUNCHER" --install-only        # just install; prints JSON with the binary paths
```

The launcher downloads the release archive for your platform (Linux x86_64/arm64, macOS arm64/x86_64), verifies
it against the release's `SHA256SUMS`, installs `ogr-http` and `ogr` into `~/.openguardrails/bin` and runs the
gateway with `--port 8080 --app-dir ~/.openguardrails/data` unless you pass those flags. It is non-interactive:
progress goes to stderr, and once `/health` answers it prints one JSON line to stderr:

```json
{"event":"openguardrails.ready","url":"http://localhost:8080","console":"http://localhost:8080/","openai_base_url":"http://localhost:8080/v1", ...}
```

| Variable | Default | Meaning |
|---|---|---|
| `OGR_VERSION` | `latest` | Release tag, e.g. `v7.0.0` |
| `OGR_DOWNLOAD_BASE_URL` | GitHub releases of `openguardrails/openguardrails` | Base URL (`https://` or `file://`) holding `openguardrails-<target>.tar.gz` and `SHA256SUMS` |
| `OGR_HOME` | `~/.openguardrails` | Install root (`bin/`, `data/`) |
| `OGR_OFFLINE` | unset | `1` = use installed binaries without checking for a newer release |

## Local test mode

Build an archive from a checkout and point the launcher at it:

```bash
make dist                                    # -> target/dist/openguardrails-<target>.tar.gz + SHA256SUMS
OGR_DOWNLOAD_BASE_URL=file://$PWD/target/dist OGR_HOME=/tmp/ogr-home node npx/bin.js
cd npx && npm test                           # unit + end-to-end tests with a fake release
```

Apache-2.0.
