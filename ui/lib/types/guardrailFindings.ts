// Guardrail findings: what the guardrails flagged, kept for review
// (`/api/guardrails/findings`).

export type FindingDecision = "allow" | "redact" | "soft_block" | "hard_block";
/** `false_positive`: flagged what was fine. `false_negative`: let through what should have been stopped. */
export type FindingVerdict = "correct" | "false_positive" | "false_negative";
/** What handled a finding: the user's lists, OpenGuardrails' built-ins, Ngila. */
export type HandledBy = "user_block" | "user_allow" | "user_ask" | "builtin" | "ngila";
export type NgilaStatus = "judged" | "unsure" | "unavailable" | "not_configured";

export interface FindingDetection {
	action: "allow" | "redact" | "ask" | "block" | "detect";
	category: string;
	description?: string;
	/** The user's own configuration, or what OpenGuardrails ships. */
	source: "user" | "builtin";
	/** The user's pattern that matched (`block:`, `allow:`, `ask:` categories). */
	pattern?: string;
	handled_by?: HandledBy;
}

/** What one local detector said. */
export interface FindingLocalResult {
	policy: string;
	/** The built-in policy id, when the policy ships with OpenGuardrails. */
	builtin?: string;
	provider: string;
	decision: FindingDecision | "ask";
	reason?: string;
	error?: string;
	detections: FindingDetection[];
}

/** What Ngila said: as a detector, or judging a local flag (`escalation`). */
export interface FindingNgilaResult {
	policy: string;
	status: NgilaStatus;
	escalation: boolean;
	decision: FindingDecision | "ask";
	categories: string[];
	reason?: string;
	error?: string;
}

export interface FindingSpan {
	/** Byte offsets into `content` (UTF-8). */
	start: number;
	end: number;
	label: string;
}

export interface FindingReview {
	local: FindingVerdict | null;
	ngila: FindingVerdict | null;
	note?: string | null;
	/** Unix ms; null until reviewed. */
	reviewed_at: number | null;
}

export interface GuardrailFinding {
	id: number;
	/** Unix ms. */
	created_at: number;
	surface: string;
	agent?: string;
	session?: string;
	log_id?: string;
	target: "llm" | "mcp" | "agent_tool";
	phase: "input" | "output";
	point: string;
	tool_name?: string;
	tool_calls: { name: string; input: unknown }[];
	policies: string[];
	handled_by: HandledBy[];
	human_reviews?: Record<string, string>;
	permission?: boolean;
	routine?: boolean;
	decision: FindingDecision;
	reason?: string;
	local: FindingLocalResult[];
	ngila: FindingNgilaResult[];
	content: string;
	content_offset: number;
	truncated: boolean;
	spans: FindingSpan[];
	review: FindingReview;
}

export interface FindingFilter {
	reviewed?: boolean;
	decision?: string;
	policy?: string;
	surface?: string;
	handled_by?: string;
	from?: number;
	to?: number;
	q?: string;
	limit?: number;
	offset?: number;
}

/** A batch review: a side left out stays; `null` clears it. */
export interface FindingReviewRequest {
	ids: number[];
	local?: FindingVerdict | null;
	ngila?: FindingVerdict | null;
	note?: string | null;
}

export interface FindingsSettings {
	retention_days: number;
}
