# Vendored vLLM Semantic Router fixtures

Copied unchanged from [vllm-project/semantic-router](https://github.com/vllm-project/semantic-router)
at commit `42578dd5b925c178c6cf48dd0b0dd45f9db68dbb`, Apache License 2.0.

| File | Upstream path | Used by |
|---|---|---|
| `keyword_binding_fixtures.json.gz` | `src/semantic-router/pkg/classification/lexical/testdata/keyword_binding_fixtures.json.gz` | `src/lexical/fixtures.rs` (BM25 and n-gram scores, bit for bit) |
| `porter2_sample.txt` | `src/semantic-router/pkg/classification/lexical/testdata/porter2_sample.txt` | `src/lexical/porter2.rs` (Snowball English vocabulary sample) |

On an upstream sync, replace them from the new base and rerun `cargo test -p ogr-signals`.
