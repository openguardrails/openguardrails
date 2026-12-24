# Gateway benchmark: test conditions

How the numbers in the [README](../../README.md#performance) were measured
(run of 2026-11-19). The point is a like-for-like comparison of the gateways'
own overhead. Every gateway gets the same hardware slice, upstream, request
and client. The upstream is a local mock that answers instantly or with a fixed
delay, so model latency doesn't hide gateway cost.

## Results

Seven AI gateways ran on the same machine slice: 4 CPU cores and 4 GiB each,
one at a time. They got the same upstream, request and load generator. Each
number is the mean of 3 interleaved rounds.

### Non-streaming: 64 concurrent clients, 30 s sustained

![Non-streaming throughput ranking](gateway-throughput.png)

| # | Gateway (version) | RPS | Latency P50 | Latency P99 | Gateway CPU / req | Errors |
|---|---|---:|---:|---:|---:|---:|
| **1** | **OpenGuardrails** 7.0.0 | **50,382** | **1.2 ms** | **2.2 ms** | **79 µs** | 0 |
| 2 | agentgateway 1.7.0 | 38,669 | 1.6 ms | 2.7 ms | 103 µs | 0 |
| 3 | Higress 2.2.6 + AI Proxy 2.0.4 | 9,872 | 5.6 ms | 18.9 ms | 405 µs | 0 |
| 4 | Bifrost 2.4.0 | 8,804 | 6.0 ms | 25.6 ms | 453 µs | 0 |
| 5 | Portkey 1.15.2 | 1,212 | 50.5 ms | 65.5 ms | 1,030 µs | 0 |
| 6 | Obot 0.28.1 | 905 | 67.7 ms | 143.1 ms | 4,124 µs | 0 |
| 7 | LiteLLM 1.109.1 | 520 | 121.3 ms | 158.0 ms | 7,589 µs | 0 |

OpenGuardrails serves 1.3× the throughput of the next gateway and 5.7× that of
Bifrost, while using the least CPU per request.

### SSE streaming: 1,024 concurrent streams, 15 s sustained

![SSE streaming throughput ranking](gateway-sse.png)

| # | Gateway (version) | RPS | TTFT P50 | TTFT P99 | End-to-end P99 | Gateway CPU / req | Errors |
|---|---|---:|---:|---:|---:|---:|---:|
| **1** | **OpenGuardrails** 7.0.0 | **4,376** | **53.8 ms** | **67.3 ms** | 300.4 ms | **787 µs** | 0 |
| 2 | agentgateway 1.7.0 | 4,311 | 54.5 ms | 67.6 ms | 297.9 ms | 815 µs | 0 |
| 3 | Higress 2.2.6 + AI Proxy 2.0.4 | 3,974 | 80.5 ms | 129.6 ms | 352.7 ms | 996 µs | 0 |
| 4 | Bifrost 2.4.0 | 2,410 | 272.3 ms | 612.4 ms | 724.1 ms | 1,629 µs | 0 |
| 5 | Portkey 1.15.2 | 719 | 360.5 ms | 520.0 ms | 3,886.1 ms | 1,867 µs | 2,018 (5.7%) |
| 6 | Obot 0.28.1 | 587 | 1,281.3 ms | 2,677.3 ms | 3,120.8 ms | 6,656 µs | 0 |
| 7 | LiteLLM 1.109.1 | 135 | 859.6 ms | 1,079.3 ms | 14,656.5 ms | 25,132 µs | 836 (11.6%) |

Each stream waits 50 ms for the first token, then gets 33 chunks 5 ms apart.
OpenGuardrails handles 99% of the streams per second that the upstream itself
can serve, with the least CPU per stream.

<sub>
Reference, not ranked: the same client calling the mock upstream directly, with no gateway in between, gets
101,550 RPS non-streaming (P50 0.5 ms, P99 2.2 ms) and 4,419 RPS streaming (TTFT P50 51.6 ms / P99 61.8 ms,
end-to-end P99 271.1 ms). This is the ceiling for every gateway.
TTFT is time to the first content token, measured in steady state. Errors are requests that did not return the full,
byte-exact answer: Portkey's are client timeouts after 15 s with no response headers; LiteLLM's are streams with
missing content or no <code>[DONE]</code>. Host: Intel Core i9-13900K; 2026-11-19.
</sub>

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
| OpenGuardrails | 7.0.0 (pre-release benchmark build) | One OpenAI provider pointing at the mock; request logging and metrics off |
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
