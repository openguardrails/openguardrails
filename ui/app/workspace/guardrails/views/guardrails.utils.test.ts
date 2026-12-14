import { unwrapList } from "@/lib/store/apis/guardrailsApi";
import { describe, expect, it } from "vitest";
import { withScope } from "./scopeFields";
import { freeName, myDataProblem, templateOf, toggledApply, VAULT_POINTS, withDetect } from "./templatePolicies";
import { filterOf, highlight, localSummary, ngilaSummary } from "./findingsView";
import { actionChoice, holdsBackStreams } from "./policySheet";

describe("unwrapList", () => {
	it("accepts bare arrays and wrapped lists", () => {
		expect(unwrapList([1, 2], ["policies"])).toEqual([1, 2]);
		expect(unwrapList({ count: 1, policies: [{ name: "a" }] }, ["policies"])).toEqual([{ name: "a" }]);
		expect(unwrapList({ data: ["x"] }, ["catalog", "data"])).toEqual(["x"]);
		expect(unwrapList(null, ["policies"])).toEqual([]);
	});
});

describe("template policies", () => {
	it("knows a policy's template, and treats unknown ones as custom", () => {
		expect(templateOf({ name: "a", template: "agent_action" })).toBe("agent_action");
		expect(templateOf({ name: "b", template: "something_else" })).toBeNull();
		expect(templateOf({ name: "c" })).toBeNull();
	});

	it("names a new policy from a template with a free name", () => {
		expect(freeName("agent-action", [])).toBe("agent-action");
		expect(freeName("agent-action", ["agent-action", "agent-action-2"])).toBe("agent-action-3");
	});

	it("refuses personal data that cannot be swapped", () => {
		expect(myDataProblem([{ kind: "ssn", value: "123-45-6789" }])).toBe(false);
		expect(myDataProblem([{ kind: "custom", value: "Falcon" }])).toBe(true);
		expect(myDataProblem([{ kind: "custom", value: "Falcon", fake: "Heron" }])).toBe(false);
		expect(myDataProblem([{ kind: "phone", value: "415", fake: "415" }])).toBe(true);
		// A row not filled in yet is skipped, as the server does.
		expect(myDataProblem([{ kind: "custom", value: " " }])).toBe(false);
	});

	it("keeps only the scope lists that name someone", () => {
		expect(withScope(undefined, "teams", ["t1", " ", "t1"])).toEqual({ teams: ["t1"] });
		expect(withScope({ teams: ["t1"], users: ["u"] }, "teams", [])).toEqual({ users: ["u"] });
		expect(withScope({ teams: ["t1"] }, "teams", [])).toBeUndefined();
	});

	it("rewrites the detector, dropping empty settings", () => {
		const p = { name: "v", detect: { type: "secrets", ngila: true } };
		expect(withDetect(p, "secrets", { ngila: false })).toEqual({ name: "v", detect: { type: "secrets", ngila: false } });
		expect(withDetect(p, "secrets", { ngila: undefined })).toEqual({ name: "v", detect: "secrets" });
		expect(withDetect({ name: "t", detect: { detectors: ["harmful"] } }, "ngila", { detectors: [] })).toEqual({ name: "t" });
		expect(withDetect({ name: "a" }, "agent_action", { hard_block: ["Bash(rm *)"], allow: [] })).toEqual({
			name: "a",
			detect: { type: "agent_action", hard_block: ["Bash(rm *)"] },
		});
	});

	it("toggles apply points in a stable order and keeps the others", () => {
		const p = { name: "v", apply_to: ["mcp_tool_result" as const, "input" as const] };
		expect(toggledApply(p, "tool_result", true, VAULT_POINTS)).toEqual(["input", "tool_result", "mcp_tool_result"]);
		expect(toggledApply(p, "input", false, VAULT_POINTS)).toEqual(["mcp_tool_result"]);
		expect(toggledApply({ name: "i", apply_to: ["input", "tool_call"] }, "output", true, ["input", "output"])).toEqual([
			"input",
			"output",
			"tool_call",
		]);
	});
});

describe("policy editor helpers", () => {
	it("reads the stored action", () => {
		expect(actionChoice(undefined)).toBe("detector");
		expect(actionChoice("redact")).toBe("redact");
		expect(actionChoice("unknown")).toBe("soft_block");
	});

	it("warns about streaming only for model detectors on the output", () => {
		expect(holdsBackStreams("ngila", ["input", "output"])).toBe(true);
		expect(holdsBackStreams("ngila", ["input"])).toBe(false);
		expect(holdsBackStreams("secrets", ["output"])).toBe(false);
	});
});

describe("findings", () => {
	it("builds the API filter from the view's choices", () => {
		expect(filterOf("unreviewed", "all", undefined, "")).toEqual({ reviewed: false });
		expect(filterOf("all", "blocked", 5, " rm ")).toEqual({ decision: "soft_block,hard_block", from: 5, q: "rm" });
		expect(filterOf("reviewed", "redact", undefined, "")).toEqual({ reviewed: true, decision: "redact" });
	});

	it("highlights spans given in UTF-8 bytes", () => {
		// "é" is two bytes: the token starts at byte 7, not character 6.
		const content = "café: ghp_x end";
		expect(highlight(content, [{ start: 7, end: 12, label: "github-pat" }])).toEqual([
			{ text: "café: " },
			{ text: "ghp_x", label: "github-pat" },
			{ text: " end" },
		]);
		expect(highlight("plain", [])).toEqual([{ text: "plain" }]);
		// Overlapping or out-of-range spans are skipped.
		expect(
			highlight("abcdef", [
				{ start: 0, end: 3, label: "a" },
				{ start: 2, end: 4, label: "b" },
				{ start: 5, end: 99, label: "c" },
			]),
		).toEqual([{ text: "abc", label: "a" }, { text: "def" }]);
	});

	it("summarises what each side said", () => {
		expect(
			localSummary([
				{
					policy: "p",
					provider: "agent-action",
					decision: "ask",
					detections: [{ action: "ask", category: "destructive:db.drop", source: "builtin" }],
				},
				{ policy: "q", provider: "secrets", decision: "redact", detections: [] },
			]),
		).toBe("destructive:db.drop, secrets");
		expect(ngilaSummary([])).toBeUndefined();
		expect(
			ngilaSummary([
				{ policy: "v", status: "judged", escalation: false, decision: "redact", categories: ["EMAIL"] },
				{ policy: "a", status: "not_configured", escalation: true, decision: "allow", categories: [] },
			]),
		).toEqual({ status: "not_configured", text: "EMAIL" });
	});
});
