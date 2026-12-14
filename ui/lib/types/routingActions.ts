/**
 * Routing rule actions, the rules/test response, and the vLLM Semantic Router
 * import. Mirrors /api/routing/rules, /api/routing/rules/test and
 * /api/routing/import/vllm-sr.
 */

import type { Projection } from "./projections";
import type { Signal } from "./signals";

/** What a rule does when a signal or projection it reads is unknown. */
export type RoutingOnUnknown = "no_match" | "match" | "reject";
export const ROUTING_ON_UNKNOWN: readonly RoutingOnUnknown[] = ["no_match", "match", "reject"] as const;

export type RoutingActionType = "system_prompt" | "header_mutation" | "request_params" | "fast_response" | "tools";
export const ROUTING_ACTION_TYPES: readonly RoutingActionType[] = [
	"system_prompt",
	"header_mutation",
	"request_params",
	"fast_response",
	"tools",
] as const;
export const MAX_ROUTING_ACTIONS = 16;

export interface HeaderPair {
	name: string;
	value: string;
}

export interface SystemPromptAction {
	type: "system_prompt";
	system_prompt: string;
	mode?: "insert" | "replace";
}

export interface HeaderMutationAction {
	type: "header_mutation";
	add?: HeaderPair[];
	update?: HeaderPair[];
	delete?: string[];
}

export interface RequestParamsAction {
	type: "request_params";
	blocked_params?: string[];
	default_max_tokens?: number;
	max_tokens_limit?: number;
	max_n?: number;
	set?: Record<string, unknown>;
}

export interface FastResponseAction {
	type: "fast_response";
	message: string;
	block?: boolean;
}

export interface ToolsAction {
	type: "tools";
	mode: "passthrough" | "filtered" | "none";
	allow_tools?: string[];
	block_tools?: string[];
}

export type RoutingAction = SystemPromptAction | HeaderMutationAction | RequestParamsAction | FastResponseAction | ToolsAction;

// ---- rules/test ----

export type RoutingVerdict = "match" | "no_match" | "unknown" | "invalid";

export interface RoutingDecisionStep {
	rule: string;
	rule_id: string;
	verdict: RoutingVerdict;
	on_unknown?: RoutingOnUnknown;
	reason?: string;
}

export interface ProjectionTraceEntry {
	name: string;
	value?: unknown;
	bands?: string[];
	reason?: string;
}

export interface RoutingDecisionTrace {
	rules?: RoutingDecisionStep[];
	matched?: string;
	rejected?: string;
	projections?: Record<string, unknown>;
	projection_trace?: ProjectionTraceEntry[];
	actions?: RoutingActionType[];
}

export interface RoutingTestRequestPreview {
	messages?: Array<{ role: string; content?: unknown }>;
	tools?: unknown[] | null;
	params?: Record<string, unknown>;
	headers?: { set?: Record<string, string>; append?: Array<[string, string]>; remove?: string[] } | null;
	actions?: RoutingActionType[] | null;
	fast_response?: string;
	refused?: { status: number; message: string };
}

export interface RoutingRulesTestRequest {
	model: string;
	text?: string;
	headers?: Record<string, string>;
	virtual_key?: string;
}

export interface RoutingRulesTestResult {
	model: string;
	fallbacks?: string[] | null;
	matched: boolean;
	rule_id?: string;
	rule_name?: string;
	signals?: Record<string, unknown>;
	signal_details?: Record<string, unknown>;
	complexity_tier?: string;
	facts?: Record<string, unknown>;
	trace?: Array<{ engine: string; message: string }>;
	decision?: RoutingDecisionTrace;
	projections?: Record<string, unknown>;
	request?: RoutingTestRequestPreview;
}

// ---- import ----

export type ImportLossSeverity = "info" | "warning" | "error";

export interface ImportLoss {
	path: string;
	item?: string;
	reason: string;
	severity: ImportLossSeverity;
}

export interface VllmSrImportRequest {
	config: string;
	dry_run?: boolean;
	name?: string;
	scope?: string;
	scope_id?: string;
	priority_base?: number;
	model_map?: Record<string, string>;
}

/** A rule as the importer plans it (a routing rule document). */
export interface ImportedRulePlan {
	name: string;
	priority?: number;
	cel_expression?: string;
	targets?: Array<{ provider?: string; model?: string; weight?: number }>;
	fallbacks?: unknown[];
	actions?: RoutingAction[];
	on_unknown?: RoutingOnUnknown;
	enabled?: boolean;
}

/** A model router the importer plans for a decision's selection algorithm. */
export interface ImportedRouterPlan {
	id: string;
	name: string;
	classifier: string;
	targets?: Array<{ provider?: string; model?: string; description?: string; quality?: number }>;
	routing?: { enabled?: boolean; cel_expression?: string; priority?: number };
}

export interface VllmSrImportResponse {
	plan: {
		origin: string;
		signals: Signal[];
		projections: Projection[];
		rules: ImportedRulePlan[];
		routers?: ImportedRouterPlan[];
		remove?: { signals?: string[]; projections?: string[]; rules?: string[]; routers?: string[] };
	};
	report: { losses: ImportLoss[]; errors?: number; warnings?: number; infos?: number };
	text?: string;
	applied: boolean;
}
