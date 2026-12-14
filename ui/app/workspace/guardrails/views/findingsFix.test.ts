import type { GuardrailFinding } from "@/lib/types/guardrailFindings";
import type { GuardrailPolicy } from "@/lib/types/guardrailPolicies";
import { describe, expect, it } from "vitest";
import { applyFix, decidedByBuiltin, proposePattern, suggestFix } from "./findingsFix";
import { filterOf, VERDICT_KEYS } from "./findingsView";

const finding = (over: Partial<GuardrailFinding>): GuardrailFinding => ({
	id: 1,
	created_at: 0,
	surface: "claude-code",
	target: "agent_tool",
	phase: "input",
	point: "tool_call",
	tool_calls: [{ name: "Bash", input: { command: "make deploy" } }],
	policies: [],
	handled_by: [],
	decision: "soft_block",
	local: [],
	ngila: [],
	content: "",
	content_offset: 0,
	truncated: false,
	spans: [],
	review: { local: null, ngila: null, reviewed_at: null },
	...over,
});

const builtin: GuardrailPolicy = { name: "agent-action", template: "agent_action", detect: { type: "agent_action" } };
const mine: GuardrailPolicy = {
	name: "deploys",
	detect: { type: "agent_action", hard_block: ["Bash(make deploy*)"], allow: ["Bash(make deploy-docs)"] },
};

describe("findings fixes", () => {
	it("never suggests an agent policy to fix an MCP decision", () => {
		expect(suggestFix(finding({ point: "mcp_tool_call" }), [{ ...builtin, apply_to: ["tool_call"] }])).toBeUndefined();
	});
	it("proposes a pattern that matches exactly the call", () => {
		expect(proposePattern({ name: "Bash", input: { command: " ls *.log " } })).toBe("Bash(ls \\*.log)");
		expect(proposePattern({ name: "shell", input: { command: ["bash", "-lc", "make deploy"] } })).toBe("Bash(make deploy)");
		expect(proposePattern({ name: "mcp__github__delete_repo", input: {} })).toBe("mcp:github.delete_repo");
		expect(proposePattern({ name: "Read", input: { file_path: "/repo/.env" } })).toBe("Read(/repo/.env)");
		expect(proposePattern({ name: "WebFetch", input: { url: "https://x.io/a" } })).toBe("WebFetch(https://x.io/a)");
		expect(proposePattern({ name: "Task", input: {} })).toBe("Task");
	});

	it("does not propose an ineffective exception to an explicit block", () => {
		const f = finding({
			handled_by: ["user_block"],
			review: { local: "false_positive", ngila: null, reviewed_at: 1 },
			local: [
				{
					policy: "deploys",
					provider: "agent-action",
					decision: "hard_block",
					detections: [
						{
							action: "block",
							category: "block:Bash(make deploy*)",
							source: "user",
							pattern: "Bash(make deploy*)",
							handled_by: "user_block",
						},
					],
				},
			],
		});
		expect(suggestFix(f, [builtin, mine])).toBeUndefined();
	});

	it("an exception that let something through proposes removing it", () => {
		const f = finding({
			decision: "allow",
			handled_by: ["user_allow"],
			tool_calls: [{ name: "Bash", input: { command: "make deploy-docs" } }],
			local: [
				{
					policy: "deploys",
					provider: "agent-action",
					decision: "allow",
					detections: [
						{
							action: "detect",
							category: "allow:Bash(make deploy-docs)",
							source: "user",
							pattern: "Bash(make deploy-docs)",
							handled_by: "user_allow",
						},
					],
				},
			],
		});
		const fix = suggestFix(f, [builtin, mine]);
		expect(fix).toMatchObject({ policy: "deploys", removeException: "Bash(make deploy-docs)" });
		const next = applyFix(mine, { list: "hard_block", pattern: "", removeException: fix?.removeException });
		expect(next.detect).toEqual({ type: "agent_action", hard_block: ["Bash(make deploy*)"] });
	});

	it("a missed action goes to the built-in policy's block list; no agent-action policy, no fix", () => {
		const f = finding({ decision: "allow", handled_by: ["ngila"], review: { local: null, ngila: "false_negative", reviewed_at: 1 } });
		expect(suggestFix(f, [builtin])).toEqual({ policy: "agent-action", list: "deny", pattern: "Bash(make deploy)" });
		expect(suggestFix(f, [{ name: "pii", detect: "privacy" }])).toBeUndefined();
		expect(applyFix(builtin, { list: "ask", pattern: "Bash(make deploy)" }).detect).toEqual({
			type: "agent_action",
			ask: ["Bash(make deploy)"],
		});
	});

	it("tells built-in decisions from the user's lists", () => {
		expect(decidedByBuiltin(finding({ handled_by: ["builtin", "ngila"] }))).toBe(true);
		expect(decidedByBuiltin(finding({ handled_by: ["user_block"] }))).toBe(false);
	});

	it("filters by who handled it, and keys give FP/FN verdicts", () => {
		expect(filterOf("all", "all", undefined, "", "user_allow")).toEqual({ handled_by: "user_allow" });
		expect(VERDICT_KEYS["3"]).toEqual({ side: "local", verdict: "false_negative" });
		expect(VERDICT_KEYS["5"]).toEqual({ side: "ngila", verdict: "false_positive" });
	});
});
