# Gateway benchmark: test conditions

How the numbers in the [README](../../README.md#performance) were measured
(run of 2026-11-19). The point is a like-for-like comparison of the gateways'
own overhead. Every gateway gets the same hardware slice, upstream, request
and client. The upstream is a local mock that answers instantly or with a fixed
delay, so model latency doesn't hide gateway cost.

## Hardware and isolation

| | |
|---|---|
| Host | Intel Core i9-13900K (8 P + 16 E cores, 32 threads), 64 GB RAM (62 GiB usable), Ubuntu 22.04.5, Linux 6.8, Docker 29.8 |
| Gateway under test | Own container, pinned to CPUs 24–27 (4 E cores), `--cpus 4`, `--memory 4g`, `nofile` 65536. Worker count set to 4 where the gateway exposes it (`TOKIO_WORKER_THREADS=4` for Rust, `GOMAXPROCS=4` for Go, `--num_workers 4` for LiteLLM); otherwise the gateway's own defaults |
| Load generator | Go client pinned to CPUs 16–23, `GOMAXPROCS=8` |
| Upstream mock | Go server pinned to CPUs 28–31, 4 CPU, 2 GiB |
| Network | Client → gateway over `127.0.0.1` (published port); gateway → mock over one Docker bridge network |
| One at a time | Only the gateway being measured runs. All others are `docker pause`d, so no two gateways ever share CPUs |

The host is shared, though it was quiet during this run (load average about 2).
Between runs a result can vary by about ±2%, so every result is the mean of 3
rounds, and target order is shuffled in each round. The rankings were the same
in all 3 rounds.

## Gateways and configuration

| Gateway | Version | Configuration |
|---|---|---|
| OpenGuardrails | `main` @ 4fdf2ec (pre-release, release build) | One OpenAI provider pointing at the mock; request logging and metrics off |
| agentgateway | 1.7.0 | `llm.models`: one `openAI` model with `baseUrl` = mock |
| Higress | 2.2.6 all-in-one + official AI Proxy plugin 2.0.4 | AI Proxy only (OpenAI provider, custom URL = mock); access log off; no other plugins |
| Bifrost | 2.4.0 | One OpenAI provider with base URL = mock |
| Portkey | 1.15.2 | OpenAI provider; mock host listed in `TRUSTED_CUSTOM_HOSTS`. Requests carry Portkey's own routing headers `x-portkey-provider: openai` and `x-portkey-custom-host` |
| Obot | 0.28.1 | LLM proxy at `/api/llm-proxy`; auth, rate limits and LLM audit log off |
| LiteLLM | 1.109.1 | One model with `api_base` = mock; retries 0, cache off, spend logs off |

Retries, caching and logging are off everywhere, so each client request costs
exactly one upstream request. Before measuring, a preflight check verifies this
by comparing the mock's request counter with the client's request count.

## Workload

Every request is `POST /v1/chat/completions` over HTTP/1.1 keep-alive with no
compression. The body has `model: openai/gpt-4o-mini`, one user message of
1,024 characters, `max_tokens: 256` and `temperature: 0`, and is about 1.1 KB.

| Scenario | Upstream behaviour | Load |
|---|---|---|
| Non-streaming | Mock answers immediately with one chat completion (1,024-character answer plus usage) | 64 concurrent clients, **30 s sustained** |
| SSE streaming (`stream: true`) | Mock waits 50 ms, then sends 32 content chunks of 32 characters 5 ms apart, then a `finish_reason` + `usage` chunk and `data: [DONE]` (about 210 ms per stream) | 1,024 concurrent streams, **15 s sustained** |

Each client loops for the whole duration: as soon as one request finishes, it
sends the next.

## What counts and how it's computed

- A request counts as **successful** only if it returns HTTP 200 and the
  response text matches the mock's answer byte for byte. For streams, the
  concatenated deltas must match and `[DONE]` must arrive. Anything else is an
  error.
- **RPS** = successful requests ÷ elapsed time, where elapsed time includes
  draining the requests still in flight when the duration ends.
- **Latency P50/P99** = time from sending a request to its last byte. Percentiles
  are computed within each run and then averaged over the 3 rounds.
- **TTFT** (time to first token) = time from sending a request to the first
  content delta. TTFT percentiles are steady state: they exclude each client's
  first request. At t = 0 all 1,024 clients open new connections at once, and
  those first requests are 1.6% of a run's samples, so they would otherwise
  make up the whole P99. With them excluded, P99 measures streaming rather
  than how fast a burst of new connections gets accepted.
- **Gateway CPU / req** = the gateway container's cgroup CPU time ÷ requests
  handled. It covers user and kernel time on all of the gateway's cores.
- **Direct** = the same client hitting the mock with no gateway in between. It
  is the ceiling for every gateway and is reported for reference, not ranked.

## Procedure

1. Preflight, per gateway: 1 s at concurrency 1 for each scenario. The run is
   rejected if any request fails or if upstream and client request counts differ.
2. 3 rounds, each in a new random order. For every target: 1 s warmup at
   concurrency 64, then 30 s non-streaming at c = 64; 1 s streaming warmup at
   c = 64, then 15 s streaming at c = 1,024.
3. Tables report the mean of the 3 rounds; chart whiskers show the min–max range.

## Files

Everything for this run is in [`2026-11-19/`](2026-11-19/):

| File | What |
|---|---|
| `bench.go` | Load generator and mock upstream (`-mode mock`). One Go file; build it with `CGO_ENABLED=0 go build` |
| `run.py`, `run-final.py` | Runner: pauses the other gateways, collects cgroup CPU, runs preflight and the 3 rounds |
| `runs.jsonl` | Raw result of every measured run (48 runs: 8 targets × 2 scenarios × 3 rounds) |
| `preflight.jsonl` | Preflight checks |
| `plot_final.py` | Generates the charts and tables in the README from `runs.jsonl` |

Image digests: agentgateway `sha256:1d52eae8…`, Higress `sha256:75eaed50…`, Bifrost `sha256:cb909795…`,
Portkey `sha256:b47412b6…`, Obot `sha256:03dad50f…`, LiteLLM `sha256:42e1c6fe…`. OpenGuardrails is a release build
of commit 4fdf2ec.
