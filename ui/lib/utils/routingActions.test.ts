import type { RoutingAction } from "@/lib/types/routingActions";
import { describe, expect, test } from "vitest";
import {
	actionToForm,
	emptyActionForm,
	formatTraceValue,
	formsToActions,
	formToAction,
	headerPreviewRows,
	isBlankTarget,
	lossBadgeVariant,
	modelMapFromRows,
	parseHeaderLines,
	parseList,
	parseOrigin,
	sortLosses,
	systemPromptsOf,
	unusedActionTypes,
	verdictBadgeVariant,
} from "./routingActions";

const actions: RoutingAction[] = [
	{ type: "system_prompt", system_prompt: "Be careful.", mode: "replace" },
	{ type: "header_mutation", add: [{ name: "X-Lane", value: "risky" }], update: [{ name: "X-Tier", value: "a: b" }], delete: ["x-debug"] },
	{
		type: "request_params",
		blocked_params: ["logprobs", "n"],
		default_max_tokens: 512,
		max_tokens_limit: 4096,
		max_n: 1,
		set: { temperature: 0.2 },
	},
	{ type: "fast_response", message: "Not here.", block: true },
	{ type: "tools", mode: "filtered", allow_tools: ["search"], block_tools: ["shell", "exec"] },
];

describe("actions round-trip", () => {
	test.each(actions)("$type survives form and back", (action) => {
		expect(formToAction(actionToForm(action))).toEqual({ action });
	});

	test("the whole list maps in order with no errors", () => {
		expect(formsToActions(actions.map(actionToForm))).toEqual({ actions, errors: {} });
	});

	test("defaults fill in for omitted optional fields", () => {
		expect(formToAction(actionToForm({ type: "system_prompt", system_prompt: "x" }))).toEqual({
			action: { type: "system_prompt", system_prompt: "x", mode: "insert" },
		});
		expect(formToAction(actionToForm({ type: "fast_response", message: "m" }))).toEqual({
			action: { type: "fast_response", message: "m", block: false },
		});
	});

	test("tools passthrough and none drop the lists", () => {
		const form = { ...actionToForm(actions[4]), tools_mode: "none" as const };
		expect(formToAction(form)).toEqual({ action: { type: "tools", mode: "none" } });
	});
});

describe("action validation", () => {
	test("required text", () => {
		expect(formToAction(emptyActionForm("system_prompt")).error?.key).toBe("promptRequired");
		expect(formToAction({ ...emptyActionForm("fast_response"), message: "   " }).error?.key).toBe("messageRequired");
	});

	test("headers", () => {
		expect(formToAction(emptyActionForm("header_mutation")).error?.key).toBe("headersEmpty");
		expect(formToAction({ ...emptyActionForm("header_mutation"), header_add: "X-Ok: 1\nbad line" }).error).toEqual({
			key: "headerLine",
			values: { field: "add", line: 2 },
		});
		expect(formToAction({ ...emptyActionForm("header_mutation"), header_delete: "a, b\nc" }).action).toEqual({
			type: "header_mutation",
			delete: ["a", "b", "c"],
		});
	});

	test("request params", () => {
		expect(formToAction(emptyActionForm("request_params")).error?.key).toBe("paramsEmpty");
		expect(formToAction({ ...emptyActionForm("request_params"), max_n: "0" }).error).toEqual({ key: "number", values: { field: "max_n" } });
		expect(formToAction({ ...emptyActionForm("request_params"), max_n: "1.5" }).error?.key).toBe("number");
		expect(formToAction({ ...emptyActionForm("request_params"), params_set: "[1]" }).error?.key).toBe("setJson");
		expect(formToAction({ ...emptyActionForm("request_params"), params_set: "{nope" }).error?.key).toBe("setJson");
		expect(formToAction({ ...emptyActionForm("request_params"), params_set: "{}" }).error?.key).toBe("paramsEmpty");
	});

	test("one action per type; errors keyed by index", () => {
		const forms = [actionToForm(actions[0]), actionToForm(actions[0]), emptyActionForm("fast_response")];
		const { actions: out, errors } = formsToActions(forms);
		expect(out).toEqual([actions[0]]);
		expect(errors).toEqual({ 1: { key: "duplicate" }, 2: { key: "messageRequired" } });
	});

	test("unused types", () => {
		expect(unusedActionTypes([emptyActionForm("tools"), emptyActionForm("system_prompt")])).toEqual([
			"header_mutation",
			"request_params",
			"fast_response",
		]);
	});
});

describe("parsing helpers", () => {
	test("parseList", () => {
		expect(parseList(" a, b ,,\n c \n")).toEqual(["a", "b", "c"]);
	});

	test("parseHeaderLines keeps colons in values and rejects names with spaces", () => {
		expect(parseHeaderLines("A: x: y\n\nB:")).toEqual({
			pairs: [
				{ name: "A", value: "x: y" },
				{ name: "B", value: "" },
			],
		});
		expect(parseHeaderLines("Bad Name: v").badLine).toBe(1);
		expect(parseHeaderLines(": v").badLine).toBe(1);
	});

	test("isBlankTarget", () => {
		expect(isBlankTarget({ provider: "", model: " ", key_id: "" })).toBe(true);
		expect(isBlankTarget({ provider: "openai" })).toBe(false);
	});

	test("parseOrigin", () => {
		expect(parseOrigin(undefined)).toBeNull();
		expect(parseOrigin("vllm-sr:demo@abc123")).toEqual({ source: "vllm-sr", name: "demo", hash: "abc123" });
		expect(parseOrigin("vllm-sr:demo")).toEqual({ source: "vllm-sr", name: "demo", hash: undefined });
		expect(parseOrigin("manual")).toEqual({ source: "manual" });
	});
});

describe("import helpers", () => {
	test("modelMapFromRows skips blank rows", () => {
		expect(modelMapFromRows([{ from: " ", to: "" }])).toBeUndefined();
		expect(
			modelMapFromRows([
				{ from: "coder", to: " openai/gpt-4o " },
				{ from: "fast", to: "" },
			]),
		).toEqual({ coder: "openai/gpt-4o" });
	});

	test("sortLosses puts errors first and keeps order within a severity", () => {
		const losses = [
			{ path: "a", reason: "", severity: "info" as const },
			{ path: "b", reason: "", severity: "error" as const },
			{ path: "c", reason: "", severity: "warning" as const },
			{ path: "d", reason: "", severity: "error" as const },
		];
		expect(sortLosses(losses).map((loss) => loss.path)).toEqual(["b", "d", "c", "a"]);
		expect(lossBadgeVariant("error")).toBe("destructive");
		expect(lossBadgeVariant("warning")).toBe("warning");
		expect(lossBadgeVariant("info")).toBe("secondary");
	});
});

describe("rules/test preview", () => {
	test("headerPreviewRows flattens set, append and remove", () => {
		expect(headerPreviewRows(null)).toEqual([]);
		expect(headerPreviewRows({ set: { "x-a": "1" }, append: [["x-lane", "risky"]], remove: ["x-debug"] })).toEqual([
			{ op: "set", name: "x-a", value: "1" },
			{ op: "append", name: "x-lane", value: "risky" },
			{ op: "remove", name: "x-debug" },
		]);
	});

	test("systemPromptsOf reads string and part content", () => {
		expect(
			systemPromptsOf({
				messages: [
					{ role: "system", content: "Be careful." },
					{ role: "developer", content: [{ type: "text", text: "A" }, { type: "image" }, { type: "text", text: "B" }] },
					{ role: "user", content: "hi" },
				],
			}),
		).toEqual(["Be careful.", "A\nB"]);
		expect(systemPromptsOf(undefined)).toEqual([]);
	});

	test("verdicts and values", () => {
		expect(verdictBadgeVariant("match")).toBe("success");
		expect(verdictBadgeVariant("unknown")).toBe("warning");
		expect(verdictBadgeVariant("invalid")).toBe("destructive");
		expect(verdictBadgeVariant("no_match")).toBe("secondary");
		expect(formatTraceValue(undefined)).toBe("—");
		expect(formatTraceValue(0.12345)).toBe("0.123");
		expect(formatTraceValue(2)).toBe("2");
		expect(formatTraceValue(true)).toBe("true");
		expect(formatTraceValue("code")).toBe("code");
	});
});
