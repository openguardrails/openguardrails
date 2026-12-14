import type { Signal } from "@/lib/types/signals";
import { convertRuleGroupToCEL } from "@/lib/utils/celConverterRouting";
import { describe, expect, test } from "vitest";
import {
	emptySignalForm,
	formatLabelProbabilities,
	formatSignalValue,
	formToSignal,
	isModelRef,
	joinModelRef,
	parseLoggedSignals,
	parseSignalLock,
	signalCelExample,
	signalCelKinds,
	signalCelVariables,
	signalToForm,
	signalUpdateBody,
	splitModelRef,
	systemOneModelFrom,
	systemOneNotice,
	validateSignalForm,
	withQuestionType,
} from "./signals";

const choice: Signal = {
	name: "request_kind",
	description: "What the user is asking for",
	question: {
		type: "choice",
		instructions: "What kind of request is this?",
		choices: [{ key: "code", description: "Writing code" }, { key: "chat" }],
	},
	min_confidence: 0.6,
	input: { turns: 2, include_system: true },
	model: null,
	timeout_ms: 1500,
	enabled: true,
};

const predicate: Signal = {
	name: "sensitive_data",
	question: { type: "predicate", instructions: "Does it hold personal data?", criteria: { true: "names, emails" } },
	threshold: 0.7,
	model: "vllm/local-qwen",
};

const score: Signal = {
	name: "difficulty",
	question: {
		type: "score",
		instructions: "How hard is it?",
		levels: [{ label: "easy" }, { label: "medium" }, { label: "hard" }, { label: "expert" }],
	},
};

describe("model refs", () => {
	test("split at the first slash, keeping slashes in the model", () => {
		expect(splitModelRef("ngila/ngila-judge")).toEqual({ provider: "ngila", model: "ngila-judge" });
		expect(splitModelRef("openrouter/meta/llama")).toEqual({ provider: "openrouter", model: "meta/llama" });
		expect(splitModelRef(null)).toEqual({ provider: "", model: "" });
		expect(splitModelRef("bare")).toEqual({ provider: "", model: "bare" });
	});
	test("join needs both parts", () => {
		expect(joinModelRef(" ngila ", "ngila-judge")).toBe("ngila/ngila-judge");
		expect(joinModelRef("ngila", "")).toBe("");
		expect(isModelRef("a/b")).toBe(true);
		expect(isModelRef("a/")).toBe(false);
	});
});

describe("signal form mapping", () => {
	test("a choice signal round-trips through the form", () => {
		expect(formToSignal(signalToForm(choice))).toEqual({
			name: "request_kind",
			description: "What the user is asking for",
			question: {
				type: "choice",
				instructions: "What kind of request is this?",
				choices: [{ key: "code", description: "Writing code" }, { key: "chat" }],
			},
			min_confidence: 0.6,
			input: { turns: 2, include_system: true, media: false, scan: false },
			model: null,
			timeout_ms: 1500,
			session: null,
			enabled: true,
		});
	});

	test("scan round-trips", () => {
		const scanned = { ...choice, input: { turns: 1, include_system: false, scan: true } };
		expect(signalToForm(scanned).scan).toBe(true);
		expect(formToSignal(signalToForm(scanned)).input?.scan).toBe(true);
	});

	test("the session mode round-trips; auto sends null (the server's default)", () => {
		expect(signalToForm(choice).session).toBe("auto");
		expect(formToSignal(signalToForm({ ...choice, session: "sticky" })).session).toBe("sticky");
		expect(formToSignal({ ...signalToForm(choice), session: "auto" }).session).toBeNull();
	});

	test("a response-stage signal reads one answer: no scan, no media, every turn", () => {
		expect(signalToForm(choice).stage).toBe("request");
		expect(formToSignal(signalToForm(choice)).stage).toBeUndefined();
		const answer = formToSignal({ ...signalToForm(choice), stage: "response", scan: true, media: true, session: "sticky" });
		expect(answer.stage).toBe("response");
		expect(answer.input).toMatchObject({ scan: false, media: false });
		expect(answer.session).toBe("turn");
		expect(signalToForm(answer).stage).toBe("response");
		expect(answer.always_ask).toBeUndefined();
	});

	test("always_ask is sent for response signals only", () => {
		const always = formToSignal({ ...signalToForm(choice), stage: "response", always_ask: true });
		expect(always.always_ask).toBe(true);
		expect(signalToForm(always).always_ask).toBe(true);
		expect(formToSignal({ ...signalToForm(choice), always_ask: true }).always_ask).toBeUndefined();
	});

	test("a predicate keeps its threshold, criteria and model", () => {
		const form = signalToForm(predicate);
		expect(form.useSystemOne).toBe(false);
		expect(form.provider).toBe("vllm");
		const signal = formToSignal(form);
		expect(signal.threshold).toBe(0.7);
		expect(signal.model).toBe("vllm/local-qwen");
		expect(signal.question).toEqual({
			type: "predicate",
			instructions: "Does it hold personal data?",
			criteria: { true: "names, emails" },
		});
	});

	test("only the chosen type's fields are sent", () => {
		const form = { ...signalToForm(choice), type: "score" as const };
		const signal = formToSignal(form);
		expect(signal.question.choices).toBeUndefined();
		expect(signal.question.levels?.map((level) => level.label)).toEqual(["low", "medium", "high"]);
		expect(signal.threshold).toBeUndefined();
	});

	test("the System-1 switch sends a null model", () => {
		expect(formToSignal({ ...signalToForm(predicate), useSystemOne: true }).model).toBeNull();
	});

	test("the update body leaves out the name and timestamps", () => {
		const body = signalUpdateBody({ ...choice, created_at: "x", updated_at: "y" });
		expect(body).not.toHaveProperty("name");
		expect(body).not.toHaveProperty("created_at");
		expect(body.question).toEqual(choice.question);
	});
});

describe("validateSignalForm", () => {
	test("a filled choice signal is valid", () => {
		expect(validateSignalForm(signalToForm(choice), { isNew: true })).toEqual({});
	});

	test("an empty new form reports the name, question and keys", () => {
		const errors = validateSignalForm(emptySignalForm(), { isNew: true });
		expect(errors.name?.key).toBe("nameRequired");
		expect(errors.instructions?.key).toBe("instructionsRequired");
		expect(errors["choices.0.key"]?.key).toBe("choiceKeyInvalid");
	});

	test("choice keys may have inner spaces (vLLM Semantic Router's subjects)", () => {
		const form = signalToForm(choice);
		const withKey = (key: string) => ({ ...form, choices: [{ key, description: "" }, ...form.choices.slice(1)] });
		expect(validateSignalForm(withKey("computer science"), { isNew: true })).toEqual({});
		expect(validateSignalForm(withKey("v1.2"), { isNew: true })).toEqual({});
		expect(validateSignalForm(withKey("a  b"), { isNew: true })["choices.0.key"]?.key).toBe("choiceKeyInvalid");
	});

	test("names follow the CEL identifier rule; an edit does not check the fixed name", () => {
		const form = { ...signalToForm(choice), name: "Request-Kind" };
		expect(validateSignalForm(form, { isNew: true }).name?.key).toBe("nameInvalid");
		expect(validateSignalForm(form, { isNew: false }).name).toBeUndefined();
		expect(validateSignalForm({ ...form, name: `a${"b".repeat(64)}` }, { isNew: true }).name?.key).toBe("nameTooLong");
	});

	test("duplicate keys, too few choices and out-of-range numbers", () => {
		const form = {
			...signalToForm(choice),
			choices: [{ key: "code", description: "" }],
			min_confidence: 1.5,
			turns: 11,
			timeout_ms: 50,
		};
		const errors = validateSignalForm(form, { isNew: true });
		expect(errors.choices?.key).toBe("choicesCount");
		expect(errors.min_confidence?.key).toBe("probabilityRange");
		expect(errors.turns?.key).toBe("turnsRange");
		expect(errors.timeout_ms?.key).toBe("timeoutRange");
		const duplicate = {
			...signalToForm(choice),
			choices: [
				{ key: "a", description: "" },
				{ key: "a", description: "" },
			],
		};
		expect(validateSignalForm(duplicate, { isNew: true })["choices.1.key"]?.key).toBe("choiceKeyDuplicate");
	});

	test("a model of its own needs both parts", () => {
		const form = { ...signalToForm(choice), useSystemOne: false, provider: "openai", model: "" };
		expect(validateSignalForm(form, { isNew: true }).model?.key).toBe("modelRequired");
	});

	test("score levels need labels and a predicate threshold in 0..1", () => {
		const levels = {
			...signalToForm(score),
			levels: [
				{ label: "a", description: "" },
				{ label: " ", description: "" },
			],
		};
		expect(validateSignalForm(levels, { isNew: true })["levels.1.label"]?.key).toBe("levelLabelRequired");
		expect(validateSignalForm({ ...signalToForm(predicate), threshold: Number.NaN }, { isNew: true }).threshold?.key).toBe(
			"probabilityRange",
		);
	});
});

describe("signals in CEL", () => {
	test("each type gives its variables", () => {
		expect(signalCelVariables(choice)).toEqual([
			{ path: "signals.request_kind", kind: "string", signal: "request_kind", values: ["code", "chat"] },
			{ path: "signals.request_kind_p", kind: "number", signal: "request_kind", probability: true },
		]);
		expect(signalCelVariables(predicate).map((variable) => [variable.path, variable.kind])).toEqual([
			["signals.sensitive_data", "bool"],
			["signals.sensitive_data_p", "number"],
		]);
		expect(signalCelVariables(score)).toEqual([{ path: "signals.difficulty", kind: "number", signal: "difficulty" }]);
	});

	test("disabled signals are not offered", () => {
		expect(signalCelKinds([choice, { ...score, enabled: false }])).toEqual({
			"signals.request_kind": "string",
			"signals.request_kind_p": "number",
		});
	});

	test("example rules", () => {
		expect(signalCelExample(choice)).toBe('signals.request_kind == "code" && signals.request_kind_p >= 0.7');
		expect(signalCelExample(predicate)).toBe("has(signals.sensitive_data) && signals.sensitive_data");
		expect(signalCelExample(score)).toBe("signals.difficulty >= 1.5");
	});

	test("the rule builder writes typed literals for signal fields", () => {
		const kinds = signalCelKinds([choice, predicate, score]);
		const query = {
			combinator: "and",
			rules: [
				{ field: "signals.request_kind", operator: "=", value: "code" },
				{ field: "signals.request_kind_p", operator: ">=", value: "0.8" },
				{ field: "signals.sensitive_data", operator: "=", value: "true" },
				{ field: "signals.difficulty", operator: ">", value: "2" },
				{ field: "signals.request_kind", operator: "notNull", value: "" },
				{ field: "signals.request_kind", operator: "notIn", value: ["code", "chat"] },
			],
		};
		expect(convertRuleGroupToCEL(query, kinds)).toBe(
			[
				'signals.request_kind == "code"',
				"signals.request_kind_p >= 0.8",
				"signals.sensitive_data == true",
				"signals.difficulty > 2.0",
				"has(signals.request_kind)",
				'!(signals.request_kind in ["code", "chat"])',
			].join(" && "),
		);
	});
});

const needs: Signal = {
	name: "needs",
	question: {
		type: "set",
		instructions: "What does a good answer need?",
		choices: [{ key: "tools" }, { key: "deliberation", description: "A proof or careful check" }],
	},
	threshold: 0.3,
	max_selected: 1,
};

describe("set signals", () => {
	test("round-trip through the editor with threshold and max_selected", () => {
		const form = signalToForm(needs);
		expect(form.type).toBe("set");
		expect(form.threshold).toBe(0.3);
		expect(form.max_selected).toBe(1);
		const back = formToSignal(form);
		expect(back.question).toEqual(needs.question);
		expect(back.threshold).toBe(0.3);
		expect(back.max_selected).toBe(1);
		expect(formToSignal({ ...form, max_selected: Number.NaN }).max_selected).toBeNull();
		// A set without a threshold reads the server's 0.5, as a predicate.
		expect(signalToForm({ ...needs, threshold: undefined }).threshold).toBe(0.5);
		// Other types never send max_selected.
		expect(formToSignal({ ...form, type: "choice" }).max_selected).toBeUndefined();
	});

	test("switching to a set keeps the threshold, scan and a max session", () => {
		const form = { ...emptySignalForm(), scan: true, session: "max" as const, threshold: 0.4 };
		const set = withQuestionType(form, "set");
		expect([set.type, set.threshold, set.scan, set.session]).toEqual(["set", 0.4, true, "max"]);
		expect(withQuestionType(emptySignalForm(), "set").threshold).toBe(0.5);
	});

	test("validation: none is an ordinary label, at most 20 labels, max_selected in range", () => {
		const form = signalToForm(needs);
		expect(validateSignalForm(form, { isNew: true })).toEqual({});
		const withNone = { ...form, choices: [...form.choices, { key: "None", description: "" }] };
		expect(validateSignalForm(withNone, { isNew: true })).toEqual({});
		const twenty = { ...form, choices: Array.from({ length: 20 }, (_, i) => ({ key: `l${i}`, description: "" })) };
		expect(validateSignalForm(twenty, { isNew: true }).choices).toBeUndefined();
		const many = { ...twenty, choices: [...twenty.choices, { key: "l20", description: "" }] };
		expect(validateSignalForm(many, { isNew: true }).choices?.values?.max).toBe(20);
		expect(validateSignalForm({ ...form, max_selected: 3 }, { isNew: true }).max_selected?.key).toBe("maxSelectedRange");
		expect(validateSignalForm({ ...form, threshold: 2 }, { isNew: true }).threshold?.key).toBe("probabilityRange");
	});

	test("CEL: the list of labels and each label's probability", () => {
		expect(signalCelVariables(needs).map((variable) => [variable.path, variable.kind])).toEqual([
			["signals.needs", "labels"],
			['signals.needs_p["tools"]', "number"],
			['signals.needs_p["deliberation"]', "number"],
		]);
		expect(signalCelExample(needs)).toBe('"tools" in signals.needs');
		const query = {
			combinator: "and",
			rules: [
				{ field: "signals.needs", operator: "contains", value: "tools" },
				{ field: 'signals.needs_p["deliberation"]', operator: ">=", value: "0.4" },
				{ field: "signals.needs", operator: "notNull", value: "" },
			],
		};
		expect(convertRuleGroupToCEL(query, signalCelKinds([needs]))).toBe(
			'"tools" in signals.needs && signals.needs_p["deliberation"] >= 0.4 && has(signals.needs)',
		);
	});

	test("values and probabilities as text", () => {
		expect(formatSignalValue(["tools", "deliberation"])).toBe("tools, deliberation");
		expect(formatSignalValue([])).toBe("[]");
		expect(formatLabelProbabilities({ tools: 0.3, deliberation: 0.62 })).toBe("deliberation 62%, tools 30%");
		expect(formatLabelProbabilities(undefined)).toBe("");
	});
});

describe("parseLoggedSignals", () => {
	test("reads an object or its JSON text, sorted, with unknown answers marked", () => {
		const answers = {
			request_kind: { value: "code", probability: 0.91, latency_ms: 120, model: "ngila/ngila-judge" },
			difficulty: { latency_ms: 1500, model: "ngila/ngila-judge", error: "timeout" },
		};
		const rows = parseLoggedSignals({ ogr_signals: answers });
		expect(rows.map((row) => [row.name, row.known])).toEqual([
			["difficulty", false],
			["request_kind", true],
		]);
		expect(parseLoggedSignals({ ogr_signals: JSON.stringify(answers) })).toEqual(rows);
	});
	test("ignores what is not a map of answers", () => {
		expect(parseLoggedSignals(undefined)).toEqual([]);
		expect(parseLoggedSignals({ ogr_signals: "not json" })).toEqual([]);
		expect(parseLoggedSignals({ ogr_signals: [1, 2] })).toEqual([]);
	});
	test("keeps whether an answer was reused", () => {
		const rows = parseLoggedSignals({ ogr_signals: { kind: { value: "code", reused: "tool_loop", latency_ms: 0, model: "m/x" } } });
		expect(rows[0].reused).toBe("tool_loop");
	});
	test("reads the hard lock", () => {
		const lock = { kept: "anthropic/claude", proposed: "openai/gpt", state: "signed reasoning", reason: "r" };
		expect(parseSignalLock({ ogr_signals_lock: lock })).toEqual(lock);
		expect(parseSignalLock({ ogr_signals_lock: JSON.stringify(lock) })).toEqual(lock);
		expect(parseSignalLock({})).toBeNull();
		expect(parseSignalLock({ ogr_signals_lock: { kept: 1 } })).toBeNull();
	});
	test("a false predicate answer is known", () => {
		expect(parseLoggedSignals({ ogr_signals: { sensitive_data: { value: false, latency_ms: 1, model: "m/x" } } })[0].known).toBe(true);
	});
});

describe("System-1 status", () => {
	test("the card shows only while the provider has no key", () => {
		expect(systemOneNotice(undefined)).toBeNull();
		expect(systemOneNotice({ default_model: "ngila/ngila-judge", provider: "ngila", provider_ready: true })).toBeNull();
		expect(systemOneNotice({ default_model: "ngila/ngila-judge", provider: "ngila", provider_ready: false })).toBe("ngila");
		expect(systemOneNotice({ default_model: "vllm/judge", provider: "vllm", provider_ready: false })).toBe("other");
		expect(systemOneNotice({ default_model: "ngila/ngila-judge", provider: "", provider_ready: false })).toBe("ngila");
	});
	test("the model falls back to the gateway default", () => {
		expect(systemOneModelFrom(undefined)).toBe("ngila/ngila-judge");
		expect(systemOneModelFrom({ system_one: { default_model: " vllm/judge " } })).toBe("vllm/judge");
	});
});

describe("content fact rules", () => {
	test("ints and bools take bare literals, text uses string methods", () => {
		const query = {
			combinator: "and",
			rules: [
				{ field: "input_tokens", operator: ">", value: "8000" },
				{ field: "in_tool_loop", operator: "=", value: "true" },
				{ field: "language", operator: "in", value: "en,de" },
				{ field: "last_user_text", operator: "matches", value: "(?i)refund|invoice" },
			],
		};
		expect(convertRuleGroupToCEL(query)).toBe(
			'input_tokens > 8000 && in_tool_loop == true && language in ["en", "de"] && last_user_text.matches("(?i)refund|invoice")',
		);
	});
});
