#!/usr/bin/env python3
"""Generate framework/modelcatalog/data/datasheet.json (Bifrost datasheet format).

Prices are USD per token (per-million list price / 1e6) as published by each
provider. Keys follow the datasheet convention: OpenAI and Anthropic rows are
bare, others are `<prefix>/<model>`; the model name is everything after the
first slash.
"""
import json
import sys

M = 1e-6
rows = {}


def add(key, provider, mode="chat", inp=None, out=None, cache_read=None, cache_write=None,
        ctx=None, max_out=None, base=None, extra=None, **flags):
    r = {"provider": provider, "mode": mode}
    if inp is not None:
        r["input_cost_per_token"] = round(inp * M, 12)
    if out is not None:
        r["output_cost_per_token"] = round(out * M, 12)
    if cache_read is not None:
        r["cache_read_input_token_cost"] = round(cache_read * M, 12)
    if cache_write is not None:
        r["cache_creation_input_token_cost"] = round(cache_write * M, 12)
    if ctx is not None:
        r["max_input_tokens"] = ctx
        r["context_length"] = ctx
    if max_out is not None:
        r["max_output_tokens"] = max_out
        r["max_tokens"] = max_out
    model = key.split("/", 1)[1] if "/" in key else key
    r["base_model"] = base or model
    for k, v in (extra or {}).items():
        r[k] = round(v * M, 12) if "cost" in k else v
    for k, v in flags.items():
        r[k] = v
    rows[key] = r


chat = dict(supports_function_calling=True, supports_tool_choice=True, supports_system_messages=True,
            supports_response_schema=True)
vision = dict(chat, supports_vision=True)
reasoning = dict(vision, supports_reasoning=True)

# ---------------------------------------------------------------- OpenAI
add("gpt-4o", "openai", inp=2.5, out=10, cache_read=1.25, ctx=128000, max_out=16384,
    supports_prompt_caching=True, **vision)
add("gpt-4o-mini", "openai", inp=0.15, out=0.6, cache_read=0.075, ctx=128000, max_out=16384,
    supports_prompt_caching=True, **vision)
add("gpt-4.1", "openai", inp=2, out=8, cache_read=0.5, ctx=1047576, max_out=32768,
    supports_prompt_caching=True, **vision)
add("gpt-4.1-mini", "openai", inp=0.4, out=1.6, cache_read=0.1, ctx=1047576, max_out=32768,
    supports_prompt_caching=True, **vision)
add("gpt-4.1-nano", "openai", inp=0.1, out=0.4, cache_read=0.025, ctx=1047576, max_out=32768,
    supports_prompt_caching=True, **vision)
add("gpt-5", "openai", inp=1.25, out=10, cache_read=0.125, ctx=272000, max_out=128000,
    supports_prompt_caching=True, **reasoning)
add("gpt-5-mini", "openai", inp=0.25, out=2, cache_read=0.025, ctx=272000, max_out=128000,
    supports_prompt_caching=True, **reasoning)
add("gpt-5-nano", "openai", inp=0.05, out=0.4, cache_read=0.005, ctx=272000, max_out=128000,
    supports_prompt_caching=True, **reasoning)
add("o1", "openai", inp=15, out=60, cache_read=7.5, ctx=200000, max_out=100000,
    supports_prompt_caching=True, **reasoning)
add("o3", "openai", inp=2, out=8, cache_read=0.5, ctx=200000, max_out=100000,
    supports_prompt_caching=True, **reasoning)
add("o3-mini", "openai", inp=1.1, out=4.4, cache_read=0.55, ctx=200000, max_out=100000,
    supports_prompt_caching=True, supports_reasoning=True, **chat)
add("o4-mini", "openai", inp=1.1, out=4.4, cache_read=0.275, ctx=200000, max_out=100000,
    supports_prompt_caching=True, **reasoning)
add("gpt-4-turbo", "openai", inp=10, out=30, ctx=128000, max_out=4096, **vision)
add("gpt-3.5-turbo", "openai", inp=0.5, out=1.5, ctx=16385, max_out=4096, **chat)
add("text-embedding-3-small", "openai", mode="embedding", inp=0.02, out=0, ctx=8191)
add("text-embedding-3-large", "openai", mode="embedding", inp=0.13, out=0, ctx=8191)
add("text-embedding-ada-002", "openai", mode="embedding", inp=0.1, out=0, ctx=8191)

# ------------------------------------------------------------- Anthropic
claude = dict(vision, supports_prompt_caching=True, supports_pdf_input=True)
add("claude-opus-4-5-20251101", "anthropic", inp=5, out=25, cache_read=0.5, cache_write=6.25,
    ctx=200000, max_out=64000, base="claude-opus-4-5", supports_reasoning=True, **claude)
add("claude-opus-4-1-20250805", "anthropic", inp=15, out=75, cache_read=1.5, cache_write=18.75,
    ctx=200000, max_out=32000, base="claude-opus-4-1", supports_reasoning=True, **claude)
add("claude-opus-4-20250514", "anthropic", inp=15, out=75, cache_read=1.5, cache_write=18.75,
    ctx=200000, max_out=32000, base="claude-opus-4", supports_reasoning=True, **claude)
add("claude-sonnet-4-5-20250929", "anthropic", inp=3, out=15, cache_read=0.3, cache_write=3.75,
    ctx=200000, max_out=64000, base="claude-sonnet-4-5", supports_reasoning=True,
    extra={"input_cost_per_token_above_200k_tokens": 6, "output_cost_per_token_above_200k_tokens": 22.5,
           "cache_read_input_token_cost_above_200k_tokens": 0.6,
           "cache_creation_input_token_cost_above_200k_tokens": 7.5}, **claude)
add("claude-sonnet-4-20250514", "anthropic", inp=3, out=15, cache_read=0.3, cache_write=3.75,
    ctx=200000, max_out=64000, base="claude-sonnet-4", supports_reasoning=True,
    extra={"input_cost_per_token_above_200k_tokens": 6, "output_cost_per_token_above_200k_tokens": 22.5,
           "cache_read_input_token_cost_above_200k_tokens": 0.6,
           "cache_creation_input_token_cost_above_200k_tokens": 7.5}, **claude)
add("claude-haiku-4-5-20251001", "anthropic", inp=1, out=5, cache_read=0.1, cache_write=1.25,
    ctx=200000, max_out=64000, base="claude-haiku-4-5", supports_reasoning=True, **claude)
add("claude-3-7-sonnet-20250219", "anthropic", inp=3, out=15, cache_read=0.3, cache_write=3.75,
    ctx=200000, max_out=64000, base="claude-3-7-sonnet", supports_reasoning=True, **claude)
add("claude-3-5-sonnet-20241022", "anthropic", inp=3, out=15, cache_read=0.3, cache_write=3.75,
    ctx=200000, max_out=8192, base="claude-3-5-sonnet", **claude)
add("claude-3-5-haiku-20241022", "anthropic", inp=0.8, out=4, cache_read=0.08, cache_write=1,
    ctx=200000, max_out=8192, base="claude-3-5-haiku", **claude)
add("claude-3-haiku-20240307", "anthropic", inp=0.25, out=1.25, cache_read=0.03, cache_write=0.3,
    ctx=200000, max_out=4096, base="claude-3-haiku", **claude)
add("claude-3-opus-20240229", "anthropic", inp=15, out=75, cache_read=1.5, cache_write=18.75,
    ctx=200000, max_out=4096, base="claude-3-opus", **claude)

# ---------------------------------------------------------------- Google
gem = dict(vision, supports_prompt_caching=True, supports_audio_input=True, supports_pdf_input=True)
add("gemini/gemini-2.5-pro", "gemini", inp=1.25, out=10, cache_read=0.31, ctx=1048576, max_out=65535,
    supports_reasoning=True,
    extra={"input_cost_per_token_above_200k_tokens": 2.5, "output_cost_per_token_above_200k_tokens": 15,
           "cache_read_input_token_cost_above_200k_tokens": 0.625}, **gem)
add("gemini/gemini-2.5-flash", "gemini", inp=0.3, out=2.5, cache_read=0.075, ctx=1048576, max_out=65535,
    supports_reasoning=True, **gem)
add("gemini/gemini-2.5-flash-lite", "gemini", inp=0.1, out=0.4, cache_read=0.025, ctx=1048576,
    max_out=65535, supports_reasoning=True, **gem)
add("gemini/gemini-2.0-flash", "gemini", inp=0.1, out=0.4, cache_read=0.025, ctx=1048576, max_out=8192, **gem)
add("gemini/gemini-2.0-flash-lite", "gemini", inp=0.075, out=0.3, ctx=1048576, max_out=8192, **gem)
add("gemini/gemini-1.5-pro", "gemini", inp=1.25, out=5, ctx=2097152, max_out=8192,
    extra={"input_cost_per_token_above_128k_tokens": 2.5, "output_cost_per_token_above_128k_tokens": 10}, **gem)
add("gemini/gemini-1.5-flash", "gemini", inp=0.075, out=0.3, ctx=1048576, max_out=8192,
    extra={"input_cost_per_token_above_128k_tokens": 0.15, "output_cost_per_token_above_128k_tokens": 0.6}, **gem)
add("gemini/gemini-embedding-001", "gemini", mode="embedding", inp=0.15, out=0, ctx=2048)
add("gemini/text-embedding-004", "gemini", mode="embedding", inp=0, out=0, ctx=2048)

# -------------------------------------------------------------- DeepSeek
add("deepseek/deepseek-chat", "deepseek", inp=0.28, out=0.42, cache_read=0.028, ctx=131072, max_out=8192,
    supports_prompt_caching=True, **chat)
add("deepseek/deepseek-reasoner", "deepseek", inp=0.28, out=0.42, cache_read=0.028, ctx=131072,
    max_out=65536, supports_prompt_caching=True, supports_reasoning=True, supports_function_calling=True,
    supports_system_messages=True)

# ------------------------------------------------------------------ Qwen
# Served through OpenAI-compatible aggregators configured in the gateway.
add("openrouter/qwen/qwen3-235b-a22b", "openrouter", inp=0.18, out=0.54, ctx=131072, max_out=8192,
    base="qwen3-235b-a22b", supports_reasoning=True, **chat)
add("openrouter/qwen/qwen3-coder", "openrouter", inp=0.22, out=0.95, ctx=262144, max_out=65536,
    base="qwen3-coder", **chat)
add("openrouter/qwen/qwen-2.5-72b-instruct", "openrouter", inp=0.12, out=0.39, ctx=32768, max_out=16384,
    base="qwen-2.5-72b-instruct", **chat)
add("together/Qwen/Qwen2.5-72B-Instruct-Turbo", "together", inp=1.2, out=1.2, ctx=131072,
    max_out=8192, base="qwen-2.5-72b-instruct", **chat)
add("together/Qwen/Qwen3-235B-A22B-Instruct-2507-tput", "together", inp=0.2, out=0.6, ctx=262144,
    max_out=8192, base="qwen3-235b-a22b", **chat)
add("groq/qwen/qwen3-32b", "groq", inp=0.29, out=0.59, ctx=131072, max_out=40960, base="qwen3-32b",
    supports_reasoning=True, **chat)

# -------------------------------------------------- Other OpenAI-compatible
add("groq/llama-3.3-70b-versatile", "groq", inp=0.59, out=0.79, ctx=131072, max_out=32768, **chat)
add("groq/llama-3.1-8b-instant", "groq", inp=0.05, out=0.08, ctx=131072, max_out=131072, **chat)
add("mistral/mistral-large-latest", "mistral", inp=2, out=6, ctx=131072, max_out=131072, **chat)
add("mistral/mistral-small-latest", "mistral", inp=0.1, out=0.3, ctx=131072, max_out=131072, **chat)
add("xai/grok-4", "xai", inp=3, out=15, cache_read=0.75, ctx=256000, max_out=256000,
    supports_reasoning=True, **vision)
add("xai/grok-3-mini", "xai", inp=0.3, out=0.5, cache_read=0.075, ctx=131072, max_out=131072,
    supports_reasoning=True, **chat)

json.dump(rows, sys.stdout, indent=2, sort_keys=False)
sys.stdout.write("\n")
