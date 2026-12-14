/**
 * Pure helpers for signals: the editor form <-> API mapping, validation, the
 * `signals.*` variables a routing rule can read, example rules, and reading
 * the answers a request logged.
 */

import {
	DEFAULT_SYSTEM_ONE_MODEL,
	type LoggedSignalAnswer,
	type LoggedSignalLock,
	type Signal,
	SIGNAL_CHOICE_KEY_PATTERN,
	SIGNAL_DEFAULT_THRESHOLD,
	SIGNAL_DEFAULT_TIMEOUT_MS,
	SIGNAL_MAX_CHOICES,
	SIGNAL_MAX_LEVELS,
	SIGNAL_MAX_TIMEOUT_MS,
	SIGNAL_MAX_TURNS,
	SIGNAL_MIN_CHOICES,
	SIGNAL_MIN_LEVELS,
	SIGNAL_MIN_TIMEOUT_MS,
	SIGNAL_MIN_TURNS,
	SIGNAL_NAME_MAX_LENGTH,
	SIGNAL_NAME_PATTERN,
	type SignalQuestionType,
	type SignalSessionMode,
	type SignalStage,
	type SystemOneStatus,
} from "@/lib/types/signals";

// ─── model strings ──────────────────────────────────────────────────────────

/** Splits "provider/model" at its first slash; model names may hold more slashes. */
export function splitModelRef(ref: string | null | undefined): { provider: string; model: string } {
	const value = (ref ?? "").trim();
	const slash = value.indexOf("/");
	if (slash < 0) return { provider: "", model: value };
	return { provider: value.slice(0, slash), model: value.slice(slash + 1) };
}

/** Joins a provider and a model into "provider/model", or "" when either is missing. */
export function joinModelRef(provider: string, model: string): string {
	const p = provider.trim();
	const m = model.trim();
	return p && m ? `${p}/${m}` : "";
}

/** A "provider/model" string with both parts non-empty. */
export function isModelRef(value: string): boolean {
	const { provider, model } = splitModelRef(value);
	return provider !== "" && model !== "";
}

// ─── editor form ────────────────────────────────────────────────────────────

export interface SignalFormValues {
	name: string;
	description: string;
	type: SignalQuestionType;
	instructions: string;
	choices: { key: string; description: string }[];
	levels: { label: string; description: string }[];
	criteriaTrue: string;
	criteriaFalse: string;
	min_confidence: number;
	/** predicate: P(true) for true; set: the probability that selects a label. */
	threshold: number;
	/** set only: at most this many labels; NaN (an empty field) means no cap. */
	max_selected: number;
	turns: number;
	include_system: boolean;
	media: boolean;
	scan: boolean;
	/** On: the signal has no model and asks the gateway's System-1 model. */
	useSystemOne: boolean;
	provider: string;
	model: string;
	timeout_ms: number;
	/** "auto": the server's default for the question type. */
	session: SignalSessionMode | "auto";
	/** "response": asked about the model's answer (no scan, no media, every turn). */
	stage: SignalStage;
	/** Response stage: ask about every answer even when no guardrail reads it. */
	always_ask: boolean;
	enabled: boolean;
	preset?: string;
}

export function emptySignalForm(): SignalFormValues {
	return {
		name: "",
		description: "",
		type: "choice",
		instructions: "",
		choices: [
			{ key: "", description: "" },
			{ key: "", description: "" },
		],
		levels: [
			{ label: "low", description: "" },
			{ label: "medium", description: "" },
			{ label: "high", description: "" },
		],
		criteriaTrue: "",
		criteriaFalse: "",
		min_confidence: 0,
		threshold: SIGNAL_DEFAULT_THRESHOLD,
		max_selected: Number.NaN,
		turns: 1,
		include_system: false,
		media: false,
		scan: false,
		useSystemOne: true,
		provider: "",
		model: "",
		timeout_ms: SIGNAL_DEFAULT_TIMEOUT_MS,
		session: "auto",
		stage: "request",
		always_ask: false,
		enabled: true,
	};
}

/** Fills the editor from a saved signal (or a preset's signal). */
export function signalToForm(signal: Signal): SignalFormValues {
	const base = emptySignalForm();
	const question = signal.question;
	const { provider, model } = splitModelRef(signal.model);
	return {
		name: signal.name ?? "",
		description: signal.description ?? "",
		type: question?.type ?? "choice",
		instructions: question?.instructions ?? "",
		choices: question?.choices?.length
			? question.choices.map((choice) => ({ key: choice.key, description: choice.description ?? "" }))
			: base.choices,
		levels: question?.levels?.length
			? question.levels.map((level) => ({ label: level.label, description: level.description ?? "" }))
			: base.levels,
		criteriaTrue: question?.criteria?.true ?? "",
		criteriaFalse: question?.criteria?.false ?? "",
		min_confidence: signal.min_confidence ?? 0,
		threshold: signal.threshold ?? SIGNAL_DEFAULT_THRESHOLD,
		max_selected: signal.max_selected ?? Number.NaN,
		turns: signal.input?.turns ?? 1,
		include_system: signal.input?.include_system ?? false,
		media: signal.input?.media ?? false,
		scan: signal.input?.scan ?? false,
		useSystemOne: !signal.model,
		provider,
		model,
		timeout_ms: signal.timeout_ms ?? SIGNAL_DEFAULT_TIMEOUT_MS,
		session: signal.session ?? "auto",
		stage: signal.stage ?? "request",
		always_ask: signal.always_ask ?? false,
		enabled: signal.enabled ?? true,
		preset: signal.preset,
	};
}

/**
 * The editor after a question-type change. Every field carries over: a set's
 * labels are yes/no questions, so it shares the predicate's threshold (0.5),
 * keeps each label's session high under `max`, and scans like the others.
 */
export function withQuestionType(form: SignalFormValues, type: SignalQuestionType): SignalFormValues {
	return { ...form, type };
}

/**
 * Builds the signal the API takes from the editor. Only the fields of the
 * chosen question type are sent, so switching type in the editor never sends
 * the other types' leftovers.
 */
export function formToSignal(form: SignalFormValues): Signal {
	const type = form.type;
	const question: Signal["question"] = { type, instructions: form.instructions.trim() };
	if (type === "choice" || type === "set") {
		question.choices = form.choices.map((choice) => ({
			key: choice.key.trim(),
			...(choice.description.trim() ? { description: choice.description.trim() } : {}),
		}));
	} else if (type === "predicate") {
		const yes = form.criteriaTrue.trim();
		const no = form.criteriaFalse.trim();
		if (yes || no) question.criteria = { ...(yes ? { true: yes } : {}), ...(no ? { false: no } : {}) };
	} else {
		question.levels = form.levels.map((level) => ({
			label: level.label.trim(),
			...(level.description.trim() ? { description: level.description.trim() } : {}),
		}));
	}
	const signal: Signal = {
		name: form.name.trim(),
		description: form.description.trim(),
		question,
		min_confidence: form.min_confidence,
		input: { turns: form.turns, include_system: form.include_system, media: form.media, scan: form.scan },
		model: form.useSystemOne ? null : joinModelRef(form.provider, form.model) || null,
		timeout_ms: form.timeout_ms,
		session: form.session === "auto" ? null : form.session,
		enabled: form.enabled,
	};
	// A response-stage signal reads one answer: no scan windows, no media, asked every turn.
	if (form.stage === "response") {
		signal.stage = "response";
		signal.input = { ...signal.input!, scan: false, media: false };
		signal.session = "turn";
		if (form.always_ask) signal.always_ask = true;
	}
	if (type === "predicate" || type === "set") signal.threshold = form.threshold;
	if (type === "set") signal.max_selected = Number.isFinite(form.max_selected) ? form.max_selected : null;
	if (form.preset) signal.preset = form.preset;
	return signal;
}

/** The PUT body for an edited signal: every field but the (immutable) name and the timestamps. */
export function signalUpdateBody(signal: Signal): Partial<Omit<Signal, "name">> {
	const { name: _name, created_at: _created, updated_at: _updated, ...rest } = signal;
	return rest;
}

export type SignalFormErrorKey =
	| "nameRequired"
	| "nameInvalid"
	| "nameTooLong"
	| "instructionsRequired"
	| "choicesCount"
	| "choiceKeyInvalid"
	| "choiceKeyDuplicate"
	| "maxSelectedRange"
	| "levelsCount"
	| "levelLabelRequired"
	| "probabilityRange"
	| "turnsRange"
	| "timeoutRange"
	| "modelRequired";

export interface SignalFormError {
	key: SignalFormErrorKey;
	values?: Record<string, string | number>;
}

/** Field path -> error. Paths are form field names, or e.g. "choices.1.key". */
export type SignalFormErrors = Record<string, SignalFormError>;

/** Checks the editor the way the gateway does, so errors show beside their field. */
export function validateSignalForm(form: SignalFormValues, { isNew }: { isNew: boolean }): SignalFormErrors {
	const errors: SignalFormErrors = {};
	const name = form.name.trim();
	if (isNew) {
		if (!name) errors.name = { key: "nameRequired" };
		else if (name.length > SIGNAL_NAME_MAX_LENGTH) errors.name = { key: "nameTooLong", values: { max: SIGNAL_NAME_MAX_LENGTH } };
		else if (!SIGNAL_NAME_PATTERN.test(name)) errors.name = { key: "nameInvalid" };
	}
	if (!form.instructions.trim()) errors.instructions = { key: "instructionsRequired" };

	if (form.type === "choice" || form.type === "set") {
		const isSet = form.type === "set";
		const max = SIGNAL_MAX_CHOICES;
		if (form.choices.length < SIGNAL_MIN_CHOICES || form.choices.length > max) {
			errors.choices = { key: "choicesCount", values: { min: SIGNAL_MIN_CHOICES, max } };
		}
		const seen = new Set<string>();
		form.choices.forEach((choice, index) => {
			const key = choice.key.trim();
			const folded = key.toLowerCase();
			if (!SIGNAL_CHOICE_KEY_PATTERN.test(key)) errors[`choices.${index}.key`] = { key: "choiceKeyInvalid" };
			else if (seen.has(folded)) errors[`choices.${index}.key`] = { key: "choiceKeyDuplicate", values: { key } };
			seen.add(folded);
		});
		if (isSet) {
			if (!inUnitRange(form.threshold)) errors.threshold = { key: "probabilityRange" };
			const cap = form.max_selected;
			if (!Number.isNaN(cap) && (!Number.isInteger(cap) || cap < 1 || cap > form.choices.length)) {
				errors.max_selected = { key: "maxSelectedRange", values: { max: form.choices.length } };
			}
		}
	} else if (form.type === "score") {
		if (form.levels.length < SIGNAL_MIN_LEVELS || form.levels.length > SIGNAL_MAX_LEVELS) {
			errors.levels = { key: "levelsCount", values: { min: SIGNAL_MIN_LEVELS, max: SIGNAL_MAX_LEVELS } };
		}
		form.levels.forEach((level, index) => {
			if (!level.label.trim()) errors[`levels.${index}.label`] = { key: "levelLabelRequired" };
		});
	} else if (!inUnitRange(form.threshold)) {
		errors.threshold = { key: "probabilityRange" };
	}

	if (!inUnitRange(form.min_confidence)) errors.min_confidence = { key: "probabilityRange" };
	if (!Number.isInteger(form.turns) || form.turns < SIGNAL_MIN_TURNS || form.turns > SIGNAL_MAX_TURNS) {
		errors.turns = { key: "turnsRange", values: { min: SIGNAL_MIN_TURNS, max: SIGNAL_MAX_TURNS } };
	}
	if (!Number.isFinite(form.timeout_ms) || form.timeout_ms < SIGNAL_MIN_TIMEOUT_MS || form.timeout_ms > SIGNAL_MAX_TIMEOUT_MS) {
		errors.timeout_ms = { key: "timeoutRange", values: { min: SIGNAL_MIN_TIMEOUT_MS, max: SIGNAL_MAX_TIMEOUT_MS } };
	}
	if (!form.useSystemOne && !joinModelRef(form.provider, form.model)) errors.model = { key: "modelRequired" };
	return errors;
}

function inUnitRange(value: number): boolean {
	return Number.isFinite(value) && value >= 0 && value <= 1;
}

// ─── CEL ────────────────────────────────────────────────────────────────────

/** How a `signals.*` variable reads in CEL; `labels` is a set's list of selected labels. */
export type SignalCelKind = "string" | "bool" | "number" | "labels";

export interface SignalCelVariable {
	/** The CEL path, e.g. "signals.request_kind_p". */
	path: string;
	kind: SignalCelKind;
	/** The signal it comes from. */
	signal: string;
	/** Suggested literal values (choice keys for a choice signal, labels for a set). */
	values?: string[];
	/** True for the `_p` probability companion. */
	probability?: boolean;
	/** A set label's probability (`signals.<name>_p["<label>"]`). */
	label?: string;
}

/**
 * The CEL variables one signal gives a routing rule: a choice gives its key
 * and `_p`, a predicate its bool and `_p`, a score its expected level index,
 * a set its list of selected labels and each label's `_p["<label>"]`.
 */
export function signalCelVariables(signal: Pick<Signal, "name" | "question">): SignalCelVariable[] {
	const base = `signals.${signal.name}`;
	switch (signal.question?.type) {
		case "choice":
			return [
				{ path: base, kind: "string", signal: signal.name, values: (signal.question.choices ?? []).map((choice) => choice.key) },
				{ path: `${base}_p`, kind: "number", signal: signal.name, probability: true },
			];
		case "predicate":
			return [
				{ path: base, kind: "bool", signal: signal.name, values: ["true", "false"] },
				{ path: `${base}_p`, kind: "number", signal: signal.name, probability: true },
			];
		case "score":
			return [{ path: base, kind: "number", signal: signal.name }];
		case "set": {
			const labels = (signal.question.choices ?? []).map((choice) => choice.key);
			return [
				{ path: base, kind: "labels", signal: signal.name, values: labels },
				...labels.map((label) => ({
					path: `${base}_p[${JSON.stringify(label)}]`,
					kind: "number" as const,
					signal: signal.name,
					probability: true,
					label,
				})),
			];
		}
		default:
			return [];
	}
}

/** Every `signals.*` variable, for the rule builder and CEL help. Disabled signals are left out. */
export function allSignalCelVariables(signals: Signal[] | undefined): SignalCelVariable[] {
	return (signals ?? []).filter((signal) => signal.enabled !== false).flatMap(signalCelVariables);
}

/** path -> kind, which the CEL converter needs to write literals of the right type. */
export function signalCelKinds(signals: Signal[] | undefined): Record<string, SignalCelKind> {
	const kinds: Record<string, SignalCelKind> = {};
	for (const variable of allSignalCelVariables(signals)) kinds[variable.path] = variable.kind;
	return kinds;
}

function formatDouble(value: number): string {
	return Number.isInteger(value) ? `${value}.0` : String(value);
}

/** A copyable example routing rule condition for a signal. */
export function signalCelExample(signal: Pick<Signal, "name" | "question">): string {
	const base = `signals.${signal.name}`;
	switch (signal.question?.type) {
		case "choice": {
			const key = signal.question.choices?.[0]?.key || "key";
			return `${base} == "${key}" && ${base}_p >= 0.7`;
		}
		case "predicate":
			return `has(${base}) && ${base}`;
		case "set": {
			const label = signal.question.choices?.[0]?.key || "label";
			return `${JSON.stringify(label)} in ${base}`;
		}
		case "score": {
			const levels = signal.question.levels?.length ?? 3;
			return `${base} >= ${formatDouble(Math.max(1, (levels - 1) / 2))}`;
		}
		default:
			return `has(${base})`;
	}
}

/** The generic example per question type, for the help panel. */
export const SIGNAL_CEL_TYPE_EXAMPLES: Record<SignalQuestionType, string> = {
	choice: 'signals.request_kind == "code" && signals.request_kind_p >= 0.7',
	set: '"tools" in signals.needs && signals.needs_p["tools"] >= 0.4',
	predicate: "has(signals.sensitive_data) && signals.sensitive_data",
	score: "signals.difficulty >= 1.5",
};

// ─── values ─────────────────────────────────────────────────────────────────

/** A signal answer's value as text. */
export function formatSignalValue(value: unknown): string {
	if (value === undefined || value === null) return "";
	if (typeof value === "number") return Number.isInteger(value) ? String(value) : value.toFixed(2);
	if (typeof value === "string") return value;
	if (typeof value === "boolean") return value ? "true" : "false";
	// A set's labels; an empty set is a known answer: nothing selected.
	if (Array.isArray(value)) return value.length > 0 ? value.map(String).join(", ") : "[]";
	return JSON.stringify(value);
}

/** A set's label probabilities, most probable first: "tools 62%, deliberation 30%". */
export function formatLabelProbabilities(probabilities: Record<string, number> | undefined | null): string {
	if (!probabilities) return "";
	return Object.entries(probabilities)
		.filter(([, p]) => Number.isFinite(p))
		.sort((a, b) => b[1] - a[1])
		.map(([label, p]) => `${label} ${formatProbability(p)}`)
		.join(", ");
}

/** A probability or confidence in 0..1 as a percentage, "" when absent. */
export function formatProbability(value: number | undefined): string {
	if (value === undefined || value === null || !Number.isFinite(value)) return "";
	return `${Math.round(value * 100)}%`;
}

export interface LoggedSignalRow extends LoggedSignalAnswer {
	name: string;
	known: boolean;
}

/** Reads log.metadata.ogr_signals_lock (an object or its JSON text), null when absent. */
export function parseSignalLock(metadata: Record<string, unknown> | undefined | null): LoggedSignalLock | null {
	let raw: unknown = metadata?.ogr_signals_lock;
	if (typeof raw === "string") {
		try {
			raw = JSON.parse(raw);
		} catch {
			return null;
		}
	}
	if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
	const lock = raw as Partial<LoggedSignalLock>;
	if (typeof lock.kept !== "string" || typeof lock.proposed !== "string") return null;
	return { kept: lock.kept, proposed: lock.proposed, state: String(lock.state ?? ""), reason: String(lock.reason ?? "") };
}

/**
 * Reads log.metadata.ogr_signals, which may arrive as an object or as the JSON
 * text of one. An answer without a value is unknown. Rows are sorted by name.
 */
export function parseLoggedSignals(metadata: Record<string, unknown> | undefined | null): LoggedSignalRow[] {
	let raw: unknown = metadata?.ogr_signals;
	if (typeof raw === "string") {
		try {
			raw = JSON.parse(raw);
		} catch {
			return [];
		}
	}
	if (!raw || typeof raw !== "object" || Array.isArray(raw)) return [];
	return Object.entries(raw as Record<string, unknown>)
		.filter(([, answer]) => answer && typeof answer === "object")
		.map(([name, answer]) => {
			const entry = answer as LoggedSignalAnswer;
			return { ...entry, name, known: entry.value !== undefined && entry.value !== null };
		})
		.sort((a, b) => a.name.localeCompare(b.name));
}

// ─── System-1 provider readiness ────────────────────────────────────────────

/**
 * Which onboarding card the System-1 status calls for: "ngila" when the Ngila
 * API has no key, "other" when another System-1 provider has none, or null.
 */
export function systemOneNotice(status: SystemOneStatus | undefined): "ngila" | "other" | null {
	if (!status || status.provider_ready) return null;
	const provider = status.provider || splitModelRef(status.default_model).provider;
	return provider === "ngila" ? "ngila" : "other";
}

/** The System-1 model from client_config, or the gateway default. */
export function systemOneModelFrom(clientConfig: { system_one?: { default_model?: string } } | undefined): string {
	return clientConfig?.system_one?.default_model?.trim() || DEFAULT_SYSTEM_ONE_MODEL;
}
