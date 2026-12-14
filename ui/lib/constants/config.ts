import { BaseProvider, ConcurrencyAndBufferSize, KnownProvider, NetworkConfig, ServiceTier } from "@/lib/types/config";
import { ProviderName } from "./logs";

// Model placeholders based on provider type
export const ModelPlaceholders = {
	default: "e.g. gpt-4, gpt-3.5-turbo. Leave blank for all models.",
	anthropic: "e.g. claude-3-haiku, claude-2.1",
	azure: "e.g. gpt-4, gpt-35-turbo (must match alias keys)",
	bedrock: "e.g. claude-v2, titan-text-express-v1, ai21-j2-mid",
	bedrock_mantle: "e.g. anthropic.claude-opus-4-8, openai.gpt-oss-120b",
	sagemaker: "e.g. my-qwen-endpoint, us-west-2/my-endpoint/my-inference-component",
	cerebras: "e.g. cerebras-2, cerebras-2-vision",
	cohere: "e.g. command-r, command-r-plus",
	deepseek: "e.g. deepseek-v4-flash, deepseek-v4-pro",
	gemini: "e.g. gemini-1.5-pro, gemini-1.5-flash",
	groq: "e.g. llama3-70b-8192, mixtral-8x7b-32768",
	huggingface: "e.g. sambanova/meta-llama/Llama-3.1-8B-Instruct, nebius/Qwen/Qwen3-Embedding-8B",
	mistral: "e.g. mistral-7b-instruct, mixtral-8x7b",
	openrouter: "e.g. openai/gpt-4, anthropic/claude-3-haiku",
	sgl: "e.g. sgl-2, sgl-vision",
	parasail: "e.g. parasail-2, parasail-vision",
	elevenlabs: "e.g. eleven_multilingual_v2, eleven_turbo_v2",
	perplexity: "e.g. sonar-pro, sonar-deep-research",
	ollama: "e.g. llama3.1, llama2",
	"opencode-go": "e.g. gpt-5.5, claude-sonnet-4-6",
	"opencode-zen": "e.g. gpt-5.5, claude-sonnet-4-6",
	openai: "e.g. gpt-4, gpt-4o, gpt-4o-mini, gpt-3.5-turbo",
	vertex: "e.g. gemini-1.5-pro, text-bison, chat-bison",
	nebius: "e.g. openai/gpt-oss-120b, google/gemma-2-9b-it-fast, Qwen/Qwen2.5-VL-72B-Instruct",
	xai: "e.g. grok-4-0709, grok-3-mini, grok-3, grok-2-vision-1212",
	replicate: "e.g. meta/llama3-1-8b-instruct, black-forest-labs/flux-dev",
	vllm: "e.g. Qwen/Qwen3-0.6B, Qwen/Qwen3-1.5B",
	runway: "e.g. gen4_turbo_image_to_video, gen3a_turbo_image_to_video",
	runware: "e.g. runware:100@1, runware:101@1",
	fireworks: "e.g. accounts/fireworks/models/deepseek-v3p2",
	sarvam: "e.g. sarvam-105b, glm5.3-flash, gemma4",
	wafer: "e.g. glm-5.2, kimi-k2.6",
	minimax: "e.g. MiniMax-M3, image-01, MiniMax-H3",
	byteplus: "e.g. deepseek-v4-flash-260425, dola-seedream-5-0-pro-260628, dreamina-seedance-2-5-260628",
	machgen: "e.g. MiniMax-H3, Kling-v3, FLUX.2-dev",
	baseten: "e.g. zai-org/GLM-5.3, openai/gpt-oss-120b",
	kimchi: "e.g. deepseek-v4.1-flash, glm-5.3-flash, minimax-m3",
	databricks: "e.g. databricks-claude-sonnet-4-5, system.ai.claude-sonnet-4-5",
	cloudflare: "e.g. @cf/meta/llama-4-scout-17b-16e-instruct, @cf/baai/bge-large-en-v1.5",
	"github-copilot": "e.g. gpt-5.5, claude-sonnet-4-6",
	typesafe: "e.g. jev-1.13.0, jev-latest, jev-preview",
	ngila: "e.g. ngila-judge",
	xiangxin: "e.g. xiangxin",
	soniox: "e.g. stt-async-v6, stt-rt-v6, tts-rt-v2",
};

// The base URL each built-in provider calls when network_config.base_url is
// empty. The gateway's own defaults (core/providers: openai.rs SPECS,
// anthropic.rs, gemini.rs, typesafe.rs, ngila.rs) for the providers it
// serves, Bifrost's (references/bifrost/core/providers) for the rest. Absent:
// the URL is per deployment (Azure, Bedrock, Vertex, SageMaker, Databricks,
// vLLM, SGLang).
export const PROVIDER_DEFAULT_BASE_URLS: Partial<Record<string, string>> = {
	openai: "https://api.openai.com",
	anthropic: "https://api.anthropic.com",
	gemini: "https://generativelanguage.googleapis.com/v1beta",
	groq: "https://api.groq.com/openai",
	deepseek: "https://api.deepseek.com",
	mistral: "https://api.mistral.ai",
	xai: "https://api.x.ai",
	cerebras: "https://api.cerebras.ai",
	fireworks: "https://api.fireworks.ai/inference",
	together: "https://api.together.xyz",
	perplexity: "https://api.perplexity.ai",
	openrouter: "https://openrouter.ai/api",
	baseten: "https://inference.baseten.co",
	nebius: "https://api.tokenfactory.nebius.com",
	parasail: "https://api.parasail.io",
	ollama: "http://localhost:11434",
	lmstudio: "http://localhost:1234",
	typesafe: "https://api.typesafe.ai",
	ngila: "https://api.ngila.ai",
	xiangxin: "https://api.xiangxinai.cn",
	cohere: "https://api.cohere.ai",
	huggingface: "https://router.huggingface.co",
	replicate: "https://api.replicate.com",
	elevenlabs: "https://api.elevenlabs.io",
	runway: "https://api.dev.runwayml.com",
	runware: "https://api.runware.ai/v1",
	sarvam: "https://api.sarvam.ai",
	wafer: "https://pass.wafer.ai/v1",
	minimax: "https://api.minimax.io",
	byteplus: "https://ark.ap-southeast.bytepluses.com",
	machgen: "https://api.machgen.ai",
	kimchi: "https://llm.kimchi.dev/openai",
	cloudflare: "https://api.cloudflare.com/client/v4",
	"github-copilot": "https://api.githubcopilot.com",
	"opencode-zen": "https://opencode.ai/zen",
	"opencode-go": "https://opencode.ai/zen/go",
	soniox: "https://api.soniox.com",
};

// The base URL the provider form shows: the stored one, else the default the
// gateway calls, so the field names a real endpoint.
export function displayedBaseUrl(providerName: string, stored: string | undefined): string | undefined {
	return stored?.trim() ? stored : PROVIDER_DEFAULT_BASE_URLS[providerName];
}

// The base URL to store: empty when it is the provider's default, so the
// provider keeps following the gateway's default.
export function storedBaseUrl(providerName: string, value: string | undefined): string | undefined {
	const v = value?.trim();
	if (!v) return undefined;
	const dflt = PROVIDER_DEFAULT_BASE_URLS[providerName];
	return dflt && v.replace(/\/+$/, "") === dflt ? undefined : v;
}

export const isKeyRequiredByProvider: Record<ProviderName, boolean> = {
	anthropic: true,
	azure: true,
	bedrock: true,
	bedrock_mantle: true,
	sagemaker: true,
	cerebras: true,
	cohere: true,
	deepseek: true,
	gemini: true,
	groq: true,
	huggingface: true,
	mistral: true,
	openrouter: true,
	sgl: false,
	parasail: true,
	elevenlabs: true,
	ollama: false,
	"opencode-go": true,
	"opencode-zen": true,
	openai: true,
	vertex: true,
	perplexity: true,
	nebius: true,
	xai: true,
	replicate: true,
	runway: true,
	runware: true,
	vllm: false,
	fireworks: true,
	sarvam: true,
	wafer: true,
	minimax: true,
	byteplus: true,
	machgen: true,
	baseten: true,
	kimchi: true,
	databricks: false,
	cloudflare: true,
	"github-copilot": true,
	typesafe: true,
	ngila: true,
	xiangxin: true,
	soniox: true,
};

export const DefaultNetworkConfig = {
	base_url: "",
	default_request_timeout_in_seconds: 300,
	max_retries: 0,
	retry_backoff_initial: 1000,
	retry_backoff_max: 10000,
	insecure_skip_verify: false,
	ca_cert_pem: { value: "", ref: "" },
	stream_idle_timeout_in_seconds: 120,
	keep_alive_timeout_in_seconds: 30,
	max_conns_per_host: 5000,
	enforce_http2: false,
	http2_ping_interval_in_seconds: 0,
	allow_private_network: false,
} satisfies NetworkConfig;

export const DefaultPerformanceConfig = {
	concurrency: 1000,
	buffer_size: 5000,
} satisfies ConcurrencyAndBufferSize;

// Each entry sets its own border to match its family; without it the badge
// falls back to the default variant's border-primary (green), which clashes
// on the red/amber/blue states.
export const MCP_STATUS_COLORS: Record<string, string> = {
	healthy: "border-chart-success/30 bg-chart-success/10 text-chart-success-ink",
	error: "border-chart-error/30 bg-chart-error/10 text-chart-error-ink",
	// Amber, not red/gray: OpenGuardrails's own connection check most recently
	// failed, but this is purely informational — nothing is gated on it, and
	// it self-heals on the next successful check. Same mild treatment as
	// pending_verification, deliberately distinct from needs_reauth's red
	// ("action required").
	unstable: "bg-yellow-100 text-yellow-800 border-yellow-200 dark:border-yellow-800/40 dark:bg-yellow-950/40 dark:text-yellow-300",
	pending_verification:
		"bg-yellow-100 text-yellow-800 border-yellow-200 dark:border-yellow-800/40 dark:bg-yellow-950/40 dark:text-yellow-300",
	disabled: "bg-orange-100 text-orange-800 border-orange-200 dark:border-orange-800/40 dark:bg-orange-950/40 dark:text-orange-300",
	// Same red as `error`: the client's credential has died and it can't be
	// used until a human reauthorizes it, mirroring the "destructive" treatment
	// this status already gets on the MCP sessions table.
	needs_reauth: "border-chart-error/30 bg-chart-error/10 text-chart-error-ink",
	// Distinct blue/purple, not amber/red: unlike unstable, this isn't "one
	// instance's check currently failing" — it's "instances disagree with
	// each other about the state," which needs its own visual signal to
	// prompt a look at the per-instance breakdown rather than being read as
	// just another flavor of unhealthy.
	degraded: "bg-blue-100 text-blue-800 border-blue-200 dark:border-blue-800/40 dark:bg-blue-950/40 dark:text-blue-300",
};

// Credential row statuses (the admin/shared OAuth token or the admin header
// values a server holds on its own behalf), in the same soft-pill palette as
// MCP_STATUS_COLORS so a credential badge reads like every other status
// badge: green for usable, red for "a human must act", amber for
// informational.
export const MCP_CREDENTIAL_STATUS_COLORS: Record<string, string> = {
	active: "border-chart-success/30 bg-chart-success/10 text-chart-success-ink",
	needs_reauth: "border-chart-error/30 bg-chart-error/10 text-chart-error-ink",
	needs_update: "border-chart-error/30 bg-chart-error/10 text-chart-error-ink",
	orphaned: "bg-yellow-100 text-yellow-800 border-yellow-200 dark:border-yellow-800/40 dark:bg-yellow-950/40 dark:text-yellow-300",
	// Sessions table only: an OAuth flow that was started but not completed.
	pending: "bg-gray-100 text-gray-800 border-gray-200 dark:border-border dark:bg-muted dark:text-muted-foreground",
	// Fallback for a status value this build does not know. Neutral on
	// purpose: an unrecognized status must not read as usable.
	unknown: "bg-gray-100 text-gray-800 border-gray-200 dark:border-border dark:bg-muted dark:text-muted-foreground",
};

// Service tiers a key or alias may set, by base provider; mirrors keyServiceTiers in core/schemas/account.go.
// A provider not listed takes no key tier, so the setting is hidden for it.
export const PROVIDER_SERVICE_TIERS: Partial<Record<KnownProvider, ServiceTier[]>> = {
	openai: ["auto", "default", "flex", "priority", "fast", "ultrafast"],
	azure: ["auto", "default", "flex", "priority"],
	anthropic: ["auto", "default"],
	// The gateway sends no tier to Gemini yet, and has no Vertex provider.
};

// Mapping of what IS supported by each base provider
export const PROVIDER_SUPPORTED_REQUESTS: Record<BaseProvider, string[]> = {
	openai: [
		"list_models",
		"model_retrieve",
		"text_completion",
		"text_completion_stream",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"responses_retrieve",
		"responses_delete",
		"responses_cancel",
		"responses_input_items",
		"embedding",
		"speech",
		"speech_stream",
		"transcription",
		"transcription_stream",
		"image_generation",
		"image_generation_stream",
		"image_edit",
		"image_edit_stream",
		"image_variation",
		"count_tokens",
		"decisions",
		"video_generation",
		"video_edit",
		"video_retrieve",
		"video_download",
		"video_delete",
		"video_list",
		"video_remix",
		"live",
		"passthrough",
		"passthrough_stream",
	],
	anthropic: [
		"list_models",
		"model_retrieve",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"count_tokens",
		"passthrough",
		"passthrough_stream",
	],
	gemini: [
		"list_models",
		"model_retrieve",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"embedding",
		"transcription",
		"transcription_stream",
		"speech",
		"speech_stream",
		"image_generation",
		"image_edit",
		"count_tokens",
		"video_generation",
		"video_retrieve",
		"video_download",
		"video_delete",
		"video_list",
		"video_remix",
		"passthrough",
		"passthrough_stream",
	],
	cohere: [
		"list_models",
		"model_retrieve",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"embedding",
		"count_tokens",
	],
	bedrock: [
		"list_models",
		"text_completion",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"embedding",
		"image_generation",
		"image_edit",
		"image_variation",
	],
	replicate: [
		"list_models",
		"text_completion",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"image_generation",
		"image_generation_stream",
		"image_edit",
		"image_edit_stream",
		"video_generation",
		"video_retrieve",
		"video_download",
		"video_delete",
		"video_list",
		"video_remix",
	],
	fireworks: [
		"list_models",
		"text_completion",
		"text_completion_stream",
		"chat_completion",
		"chat_completion_stream",
		"responses",
		"responses_stream",
		"embedding",
	],
	typesafe: ["list_models", "decisions"],
	ngila: ["list_models", "decisions"],
};
