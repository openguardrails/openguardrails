/**
 * Signals: named System-1 questions about a request, used in routing rules
 * (`signals.<name>`) and by model routers with the `signal` classifier.
 * Mirrors /api/routing/signals.
 */

/**
 * `set` picks any number of labels. The gateway asks each label as its own
 * yes/no question (in the same System-1 call) and selects every label whose
 * probability reaches the signal's threshold (docs/design/signals.md, "Set signals").
 */
export type SignalQuestionType = "choice" | "set" | "predicate" | "score";

export const SIGNAL_QUESTION_TYPES: readonly SignalQuestionType[] = ["choice", "set", "predicate", "score"] as const;

export interface SignalChoice {
	key: string;
	description?: string;
}

export interface SignalLevel {
	label: string;
	description?: string;
}

export interface SignalQuestion {
	type: SignalQuestionType;
	instructions: string;
	/** choice: 2..=20 options; set: 2..=20 labels (one yes/no question each). */
	choices?: SignalChoice[];
	/** predicate only, optional */
	criteria?: { true?: string; false?: string };
	/** score only, 2..=10 */
	levels?: SignalLevel[];
}

/** How an answer carries across a session's human turns (tool loops always reuse their human turn's answers). */
export type SignalSessionMode = "turn" | "sticky" | "max";

export const SIGNAL_SESSION_MODES: readonly SignalSessionMode[] = ["turn", "sticky", "max"] as const;

/** When a signal is asked: about the request, or about the model's answer. */
export type SignalStage = "request" | "response";

export interface SignalInput {
	turns: number;
	include_system: boolean;
	/** Send the window's images and audio too (default false). */
	media?: boolean;
	/**
	 * A guard question: reads the text as sent (not routing_input) and long
	 * input in scan windows. Default true for the jailbreak, pii and safety presets.
	 */
	scan?: boolean;
}

export interface Signal {
	name: string;
	description?: string;
	question: SignalQuestion;
	min_confidence?: number;
	/** predicate: P(true) >= threshold is true; set: a label is selected at this probability (default 0.5 for both). */
	threshold?: number;
	/** set only: at most this many labels, the most probable first; null or absent: no cap. */
	max_selected?: number | null;
	input?: SignalInput;
	/** "provider/model"; null or absent means the gateway's System-1 model. */
	model?: string | null;
	timeout_ms?: number;
	/** null or absent: `max` for score signals and the complexity preset, else `turn`. */
	session?: SignalSessionMode | null;
	/**
	 * "response": asked about the model's answer after the upstream call (for
	 * output guardrail conditions and the log), not about the request before
	 * routing. Absent: "request".
	 */
	stage?: SignalStage;
	/**
	 * Response stage only. A response signal is asked only when an output
	 * guardrail reads it; true asks about every answer anyway, for the log.
	 */
	always_ask?: boolean;
	enabled?: boolean;
	preset?: string;
	/** Set on imported signals, e.g. "vllm-sr:<name>@<hash>". */
	origin?: string;
	created_at?: string;
	updated_at?: string;
}

export interface SystemOneStatus {
	default_model: string;
	provider: string;
	provider_ready: boolean;
	signup_url?: string;
}

export interface SignalListResponse {
	signals: Signal[];
	count: number;
	system_one?: SystemOneStatus;
}

export type SignalPresetId =
	| "complexity"
	| "domain"
	| "needs_reasoning"
	| "needs_tools"
	| "needs"
	| "sensitive_data"
	| "language"
	| "reask"
	| "jailbreak"
	| "pii"
	| "safety"
	| "subject"
	| "fact_check"
	| "user_feedback"
	| "turn_relation"
	| "modality"
	| "refusal";

/** A preset's vLLM Semantic Router counterpart and how its options read in OGR. */
export interface SignalPresetUpstream {
	preset: string;
	stage: "request" | "response";
	/** Upstream option -> OGR choice key or predicate value. */
	keys?: Record<string, string | boolean>;
	note?: string;
}

export interface SignalPreset {
	id: SignalPresetId | string;
	description: string;
	signal: Signal;
	upstream?: SignalPresetUpstream;
}

export interface SignalTestMessage {
	role: "user" | "assistant" | "system";
	content: string;
}

export interface SignalTestResult {
	name: string;
	known: boolean;
	/** A choice key, a bool, a score, or a set's selected labels. */
	value?: string | boolean | number | string[];
	probability?: number;
	/** set: every answered label's probability. */
	probabilities?: Record<string, number>;
	confidence?: number;
	latency_ms: number;
	model: string;
	error?: string;
	reason?: string;
}

/** One signal answer as logged on a request (log.metadata.ogr_signals[name]). */
export interface LoggedSignalAnswer {
	value?: unknown;
	probability?: number;
	/** set: every answered label's probability. */
	probabilities?: Record<string, number>;
	confidence?: number;
	latency_ms?: number;
	model?: string;
	error?: string;
	shared?: boolean;
	/** Not asked for this request: the tool loop's human turn or the session answered it. */
	reused?: "tool_loop" | "session";
	/** What this turn answered when the session's (max) value replaced it. */
	answered?: unknown;
}

/** Why a signal-driven route was overridden (log.metadata.ogr_signals_lock). */
export interface LoggedSignalLock {
	kept: string;
	proposed: string;
	state: string;
	reason: string;
}

// Server-side bounds (see docs/design/signals.md).
export const SIGNAL_NAME_PATTERN = /^[a-z][a-z0-9_]*$/;
export const SIGNAL_NAME_MAX_LENGTH = 64;
/** Letters, digits, `_`, `-`, `.` and inner spaces (vLLM Semantic Router's "computer science"). */
export const SIGNAL_CHOICE_KEY_PATTERN = /^[A-Za-z0-9_.-]+( [A-Za-z0-9_.-]+)*$/;
export const SIGNAL_MIN_CHOICES = 2;
export const SIGNAL_MAX_CHOICES = 20;
export const SIGNAL_MIN_LEVELS = 2;
export const SIGNAL_MAX_LEVELS = 10;
export const SIGNAL_MIN_TURNS = 1;
export const SIGNAL_MAX_TURNS = 10;
export const SIGNAL_MIN_TIMEOUT_MS = 100;
export const SIGNAL_MAX_TIMEOUT_MS = 60000;
export const SIGNAL_DEFAULT_TIMEOUT_MS = 1500;
export const SIGNAL_DEFAULT_THRESHOLD = 0.5;

/** The System-1 model a gateway starts on. */
export const DEFAULT_SYSTEM_ONE_MODEL = "ngila/ngila-judge";
export const NGILA_SIGNUP_URL = "https://ngila.ai";
