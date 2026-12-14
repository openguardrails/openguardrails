// Guardrail policies: what users write. One object says what to detect, where
// it applies and what to do; the gateway, agent hooks and the evaluate API all
// enforce the same ones. (`guardrails.ts` holds the rules and profiles a
// policy runs as.)

export const POLICY_APPLY_POINTS = ["input", "output", "tool_call", "tool_result", "mcp_tool_call", "mcp_tool_result"] as const;
export type PolicyApplyPoint = (typeof POLICY_APPLY_POINTS)[number];

// No `ask`: a guardrail gives the final answer (unsure local detectors ask Ngila).
export const POLICY_ACTIONS = ["hard_block", "soft_block", "redact", "detect_only"] as const;
export type PolicyAction = (typeof POLICY_ACTIONS)[number];

/** Detectors. `ngila` (the Ngila System One model) is the default; the rest run locally. */
export const POLICY_DETECTORS = ["ngila", "secrets", "privacy", "my_data", "regex", "agent_action", "prompt"] as const;
export type PolicyDetector = (typeof POLICY_DETECTORS)[number];
/** Offered for new policies. `prompt` (a judge on another provider) is only kept for policies that already use it. */
export const SELECTABLE_DETECTORS: PolicyDetector[] = ["ngila", "secrets", "privacy", "regex"];
/** Local detectors that can also ask Ngila's span question (`detect.ngila`). */
export const VAULT_DETECTORS: PolicyDetector[] = ["secrets", "privacy"];
/** Detectors that ask a model: checking `output` with them holds back streamed answers. */
export const MODEL_DETECTORS: PolicyDetector[] = ["ngila", "prompt"];

/** What the Ngila model can be asked to look for. */
export const NGILA_DETECTORS = ["prompt_injection", "jailbreak", "harmful", "pii", "secrets", "hallucination", "refusal"] as const;
export type NgilaDetector = (typeof NGILA_DETECTORS)[number];
/** Asked when a policy names nothing. */
export const NGILA_DEFAULT_DETECTORS: NgilaDetector[] = ["prompt_injection", "jailbreak", "harmful"];

export type PolicyRedactStrategy = "replace" | "mask" | "hash";
export type PolicyRedactMode = "runtime" | "logs_only" | "runtime+reversible_logs";

export interface PolicyRedact {
	strategy?: PolicyRedactStrategy;
	restore?: boolean;
	mode?: PolicyRedactMode;
}

/** The templates OpenGuardrails ships, in the order they are shown. A template backs any number of policies. */
export const POLICY_TEMPLATES = [
	"agent_action",
	"secrets_vault",
	"privacy_vault",
	"topic_restriction",
	"customer_service_injection",
] as const;
export type PolicyTemplateId = (typeof POLICY_TEMPLATES)[number];

/** Who a template is for: personal and coding agents (on by default) or customer service agents. */
export const TEMPLATE_GROUPS = ["personal_agent", "customer_service"] as const;
export type TemplateGroup = (typeof TEMPLATE_GROUPS)[number];

/** A template, as `GET /guardrails/policy-templates` returns it. */
export interface PolicyTemplate {
	id: PolicyTemplateId;
	group: TemplateGroup;
	/** The policy as a new one starts. */
	policy: GuardrailPolicy;
}

/** Whose traffic a policy applies to. Every list that is not empty must match; within a list, any entry. Empty: everyone. */
export interface PolicyScope {
	virtual_keys?: string[];
	teams?: string[];
	customers?: string[];
	users?: string[];
}
export const SCOPE_DIMENSIONS = ["virtual_keys", "teams", "customers", "users"] as const satisfies readonly (keyof PolicyScope)[];
export type ScopeDimension = (typeof SCOPE_DIMENSIONS)[number];

/** A kind of personal data the privacy vault takes (`GET /guardrails/my-data/kinds`). */
export interface MyDataKind {
	id: string;
	entity: string;
	/** Used when the user gives no stand-in; null: one is required (custom). */
	default_fake: string | null;
	/** Found however it is written, digit by digit. */
	number: boolean;
}

/** One value of the user's, and what the model sees instead. */
export interface MyDataEntry {
	kind: string;
	value: string;
	/** Empty: the kind's default stand-in. */
	fake?: string;
	label?: string;
}

export interface GuardrailPolicy {
	name: string;
	/** The template it was made from. */
	template?: PolicyTemplateId | string;
	description?: string;
	enabled?: boolean;
	apply_to?: PolicyApplyPoint[];
	scope?: PolicyScope;
	when?: string;
	/** A detector name, a list of what the Ngila model looks for, or `{type, ...settings}`. */
	detect?: string | string[] | Record<string, unknown>;
	/** A rule in plain words the Ngila model judges. */
	rule?: string;
	action?: PolicyAction;
	redact?: PolicyRedact;
	sampling_rate?: number;
	timeout_ms?: number;
	threshold?: number;
	max_turns_to_send?: number;
}

export type CatalogSeverity = "critical" | "high" | "medium" | "low";

/** One entry of the agent-action detector's destructive-command catalog. */
export interface AgentActionCatalogEntry {
	id: string;
	severity: CatalogSeverity;
	description: string;
	patterns: string[];
}

/** The two gateways observe different parts of a tool's lifecycle. */
export const GATEWAY_GROUPS = [
	{ key: "model", points: ["input", "output", "tool_call", "tool_result"] },
	{ key: "mcp", points: ["mcp_tool_call", "mcp_tool_result"] },
] as const;
export const PERMISSION_POINTS: PolicyApplyPoint[] = ["tool_call", "mcp_tool_call"];
export const AGENT_ACTION_LISTS = ["deny", "ask", "allow"] as const;
export type AgentActionList = (typeof AGENT_ACTION_LISTS)[number] | "hard_block" | "soft_block";

/** Keep previously configured legacy lists editable. */
export function permissionLists(config: Record<string, unknown>): AgentActionList[] {
	const lists: AgentActionList[] = ["deny"];
	for (const k of ["hard_block", "soft_block"] as const) {
		if (Array.isArray(config[k]) && config[k].length) lists.push(k);
	}
	return [...lists, "ask", "allow"];
}

export const AGENT_ACTION_EXAMPLE: Record<AgentActionList, string> = {
	deny: "Bash(rm -rf *)",
	hard_block: "Bash(rm -rf *)",
	soft_block: "Bash(git push --force*)",
	ask: "mcp:*.send_*",
	allow: "fs.read(src/**)",
};

/** Where an agent may send data without it counting as leaving (agent-action `trust_boundary`). */
export interface TrustBoundary {
	domains?: string[];
	repos?: string[];
	buckets?: string[];
}

const ALIASES: Record<string, PolicyDetector> = {
	"system-one": "ngila",
	system_one: "ngila",
	"prompt-guardrail": "prompt",
	prompt_guardrail: "prompt",
	"agent-action": "agent_action",
	permissions: "agent_action",
};

/** The detector of a policy and its settings, whichever way `detect` is written. */
export function detectOf(policy: Pick<GuardrailPolicy, "detect">): { kind: PolicyDetector; config: Record<string, unknown> } {
	const d = policy.detect;
	if (d === undefined || d === null) return { kind: "ngila", config: {} };
	if (typeof d === "string") {
		const kind = ALIASES[d] ?? d;
		if ((POLICY_DETECTORS as readonly string[]).includes(kind)) return { kind: kind as PolicyDetector, config: {} };
		return { kind: "ngila", config: { detectors: [d] } };
	}
	if (Array.isArray(d)) return { kind: "ngila", config: { detectors: d } };
	const { type, ...config } = d as Record<string, unknown>;
	const name = typeof type === "string" ? (ALIASES[type] ?? type) : "ngila";
	return { kind: ((POLICY_DETECTORS as readonly string[]).includes(name) ? name : "ngila") as PolicyDetector, config };
}

/** What the Ngila model looks for in a policy (its defaults when nothing is named). */
export function ngilaDetectorsOf(policy: Pick<GuardrailPolicy, "detect" | "rule">): string[] {
	const { kind, config } = detectOf(policy);
	if (kind !== "ngila") return [];
	const named = Array.isArray(config.detectors) ? (config.detectors as string[]) : [];
	const rules = Array.isArray(config.policies) ? config.policies.length : 0;
	if (named.length === 0 && rules === 0 && !policy.rule?.trim()) return [...NGILA_DEFAULT_DETECTORS];
	return named;
}
