import { detectOf, ngilaDetectorsOf, GATEWAY_GROUPS, permissionLists } from "@/lib/types/guardrailPolicies";
import { describe, expect, it } from "vitest";
import { emptyPolicyForm, formToPolicy, policyToForm, validatePolicyForm } from "./policySheet";

describe("policy editor", () => {
	it("separates the two gateways and keeps legacy blocks editable", () => {
		expect(GATEWAY_GROUPS.map((g) => g.points)).toEqual([
			["input", "output", "tool_call", "tool_result"],
			["mcp_tool_call", "mcp_tool_result"],
		]);
		expect(permissionLists({})).toEqual(["deny", "ask", "allow"]);
		expect(permissionLists({ hard_block: ["Bash"] })).toEqual(["deny", "hard_block", "ask", "allow"]);
	});
	it("a new policy asks Ngila and stores nothing that repeats a default", () => {
		const form = { ...emptyPolicyForm(), name: " no-injection " };
		expect(validatePolicyForm(form)).toBeNull();
		expect(formToPolicy(form)).toEqual({ name: "no-injection", enabled: true, apply_to: ["input"], action: "hard_block" });
	});

	it("reads detect in each of its shapes", () => {
		expect(detectOf({}).kind).toBe("ngila");
		expect(detectOf({ detect: "secrets" })).toEqual({ kind: "secrets", config: {} });
		expect(detectOf({ detect: "pii" })).toEqual({ kind: "ngila", config: { detectors: ["pii"] } });
		expect(detectOf({ detect: ["pii", "secrets"] }).config).toEqual({ detectors: ["pii", "secrets"] });
		expect(detectOf({ detect: { type: "agent-action", soft_block: ["Bash(rm *)"] } })).toEqual({
			kind: "agent_action",
			config: { soft_block: ["Bash(rm *)"] },
		});
		expect(ngilaDetectorsOf({})).toEqual(["prompt_injection", "jailbreak", "harmful"]);
		expect(ngilaDetectorsOf({ rule: "No refunds over 500 USD." })).toEqual([]);
	});

	it("round-trips a redacting policy that restores values", () => {
		const policy = {
			name: "pii",
			enabled: true,
			apply_to: ["input", "tool_result"] as const,
			detect: { detectors: ["pii"] },
			action: "redact" as const,
			redact: { strategy: "replace" as const, mode: "runtime" as const, restore: true },
			when: "team == 'support'",
		};
		expect(formToPolicy(policyToForm({ ...policy, apply_to: [...policy.apply_to] }))).toEqual(policy);
	});

	it("keeps a local detector's settings and leaves the action to it", () => {
		const policy = {
			name: "perms",
			enabled: true,
			apply_to: ["tool_call" as const],
			detect: { type: "agent_action", allow: ["Bash(rm -rf ./*)"], hard_block: ["Bash(rm -rf *)"], ask: ["mcp:*.send_*"] },
		};
		expect(formToPolicy(policyToForm(policy))).toEqual(policy);
	});

	it("rejects what the engine would reject", () => {
		const base = { ...emptyPolicyForm(), name: "p" };
		expect(validatePolicyForm({ ...base, name: " " })).toBe("policyEditor.errors.name");
		expect(validatePolicyForm({ ...base, apply_to: [] })).toBe("policyEditor.errors.applyTo");
		expect(validatePolicyForm({ ...base, action: "redact", restore: true, strategy: "mask" })).toBe("policyEditor.errors.restoreStrategy");
		expect(validatePolicyForm({ ...base, action: "redact", restore: true, mode: "logs_only" })).toBe("policyEditor.errors.restoreLogsOnly");
		expect(validatePolicyForm({ ...base, threshold: 2 })).toBe("policyEditor.errors.threshold");
	});
});
