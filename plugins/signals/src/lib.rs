//! Signal building blocks ported from vLLM Semantic Router (vllm-sr, Apache-2.0), see
//! `docs/design/vllm-sr-port.md`. Pure: no I/O, no engine. The governance signals stage, routing
//! rules, model routers and guardrail conditions use it.
//!
//! - [`presets`]: vllm-sr's canonical System One questions and calibrated thresholds.
//! - [`lexical`]: BM25, character n-grams and the Porter2 stemmer.
//! - [`keywords`]: literal keyword occurrences (count, density per 1,000 characters).
//! - [`conversation`]: request-shape facts (tool results that failed, an active tool loop, …).
//! - [`routing_input`]: which user text routing reads (skip patterns, stripped blocks).
//! - [`scan`]: overlapping windows over a long input for guard questions.
//! - [`cel`]: the CEL functions routing rules call (`bm25`, `ngram`, `keyword_count`, …).
//! - [`cache`]: a bounded, expiring answer cache.
//! - [`projections`]: scores, bands and partitions derived from signal answers.
//! - [`selection`]: the `multi_factor` selector (quality, latency, cost, load).
//! - [`expr`]: which facts and map fields a CEL expression reads.
//! - [`escalate`]: the escalate executor's order and answer acceptance.
//! - [`learning`]: router learning (Beta posteriors, Thompson sampling, observe / enforce).

pub mod cache;
pub mod cel;
pub mod conversation;
pub mod escalate;
pub mod expr;
pub mod keywords;
pub mod learning;
pub mod lexical;
pub mod presets;
pub mod projections;
pub mod routing_input;
pub mod scan;
pub mod selection;

/// The vllm-sr commit this crate's ported code and tests were read at.
pub const UPSTREAM_COMMIT: &str = "42578dd5b";
