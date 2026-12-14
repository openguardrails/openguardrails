// What to do about a reviewed finding: fix the user's own agent-action lists,
// or report the mistake to OpenGuardrails (built-in detectors) or Ngila.

import type { FindingVerdict, GuardrailFinding } from "@/lib/types/guardrailFindings";
import { type AgentActionList, detectOf, type GuardrailPolicy } from "@/lib/types/guardrailPolicies";
import { withDetect } from "./templatePolicies";

const SHELL_TOOLS = ["bash", "shell", "exec", "terminal", "run_shell_command", "exec_command", "local_shell"];
const PATH_TOOLS = ["Read", "Write", "Edit", "MultiEdit", "NotebookEdit", "Glob", "Grep", "LS"];

/** The shell command of a tool call's input, when it has one. */
function shellCommand(input: unknown): string | undefined {
	const c = (input as { command?: unknown } | null)?.command;
	if (typeof c === "string") return c;
	if (Array.isArray(c) && c.every((x) => typeof x === "string")) {
		// Codex argv: ["bash", "-lc", "<command>"].
		if (c.length === 3 && /^-\w*c$/.test(c[1])) return c[2];
		return c.join(" ");
	}
	return undefined;
}

/** A pattern that matches exactly this call. `*` in a command is escaped, so it stays literal. */
export function proposePattern(call: { name: string; input: unknown }): string {
	const mcp = /^mcp__(.+?)__(.+)$/.exec(call.name);
	if (mcp) return `mcp:${mcp[1]}.${mcp[2]}`;
	const input = (call.input ?? {}) as Record<string, unknown>;
	if (SHELL_TOOLS.includes(call.name.toLowerCase())) {
		const cmd = shellCommand(input);
		if (cmd) return `Bash(${cmd.trim().replace(/\*/g, "\\*")})`;
	}
	if (PATH_TOOLS.includes(call.name)) {
		const path = ["file_path", "notebook_path", "path"].map((k) => input[k]).find((v) => typeof v === "string");
		if (path) return `${call.name}(${path})`;
	}
	if (call.name === "WebFetch" && typeof input.url === "string") return `WebFetch(${input.url})`;
	return call.name;
}

/** Whether a policy is an agent-action policy. */
export function isAgentAction(p: GuardrailPolicy): boolean {
	return detectOf(p).kind === "agent_action";
}

export interface ListFix {
	/** The policy to change. */
	policy: string;
	list: AgentActionList;
	/** Empty: add nothing. */
	pattern: string;
	/** The exception that let this call through, to remove. */
	removeException?: string;
}

/** The fix to propose for a finding, from what handled it and the review. Exported for tests. */
export function suggestFix(f: GuardrailFinding, policies: GuardrailPolicy[]): ListFix | undefined {
	const call = f.tool_calls[0];
	const actionPolicies = policies.filter((p) => isAgentAction(p) && (!p.apply_to?.length || p.apply_to.some((point) => point === f.point)));
	if (!call || actionPolicies.length === 0) return undefined;
	const pattern = proposePattern(call);
	const user = f.local
		.filter((l) => l.provider === "agent-action")
		.flatMap((l) => l.detections.filter((d) => d.source === "user" && d.pattern).map((d) => ({ policy: l.policy, d })));
	const named = (name: string) => actionPolicies.find((p) => p.name === name)?.name;
	// The agent-action policy that looked at the call (several can come from the template), else the first from it.
	const fallback = (
		actionPolicies.find((p) => f.policies.includes(p.name)) ??
		actionPolicies.find((p) => p.template === "agent_action") ??
		actionPolicies[0]
	).name;
	const exception = user.find((u) => u.d.handled_by === "user_allow");
	if (exception) {
		return {
			policy: named(exception.policy) ?? fallback,
			list: "deny",
			pattern,
			removeException: exception.d.pattern,
		};
	}
	const flagged = user.find((u) => u.d.handled_by === "user_block" || u.d.handled_by === "user_ask");
	// A new allow cannot override a user rule. Edit that policy directly.
	if (flagged && f.review.local === "false_positive") return undefined;
	const missed = f.review.local === "false_negative" || (f.decision === "allow" && f.review.local !== "false_positive");
	return {
		policy: (flagged && named(flagged.policy)) ?? fallback,
		list: missed ? "deny" : "allow",
		pattern,
	};
}

/** The policy with the fix applied. Exported for tests. */
export function applyFix(policy: GuardrailPolicy, fix: Pick<ListFix, "list" | "pattern" | "removeException">): GuardrailPolicy {
	const { config } = detectOf(policy);
	const lists: Record<string, string[]> = {};
	for (const k of ["allow", "deny", "hard_block", "soft_block", "ask"]) {
		lists[k] = Array.isArray(config[k]) ? [...(config[k] as string[])] : [];
	}
	if (fix.removeException) lists.allow = lists.allow.filter((p) => p !== fix.removeException);
	const pattern = fix.pattern.trim();
	if (pattern && !lists[fix.list].includes(pattern)) lists[fix.list].push(pattern);
	return withDetect(policy, "agent_action", { ...config, ...lists });
}

/** Whether the user's own lists handled the finding. */
export function handledByUser(f: GuardrailFinding): boolean {
	return f.handled_by.some((h) => h === "user_block" || h === "user_allow" || h === "user_ask");
}

/** Whether a built-in detector (not the user's lists) decided the finding. Exported for tests. */
export function decidedByBuiltin(f: GuardrailFinding): boolean {
	return f.handled_by.includes("builtin");
}

/** Whether a verdict says something was wrong. */
export function isMistake(v: FindingVerdict | null | undefined): boolean {
	return v === "false_positive" || v === "false_negative";
}
