/**
 * Pure helpers for routing rule actions (the editor form <-> API mapping),
 * imported objects' origin, the vLLM Semantic Router import form, and the
 * rules/test request preview.
 */

import {
	MAX_ROUTING_ACTIONS,
	ROUTING_ACTION_TYPES,
	type HeaderPair,
	type ImportLoss,
	type ImportLossSeverity,
	type RoutingAction,
	type RoutingActionType,
	type RoutingTestRequestPreview,
	type RoutingVerdict,
} from "@/lib/types/routingActions";

/** One action in the editor. Every type's fields live here; only the type's own are read. */
export interface ActionFormValues {
	type: RoutingActionType;
	// system_prompt
	system_prompt: string;
	prompt_mode: "insert" | "replace";
	// header_mutation: "Name: value" per line; delete is one name per line or comma-separated
	header_add: string;
	header_update: string;
	header_delete: string;
	// request_params
	blocked_params: string;
	default_max_tokens: string;
	max_tokens_limit: string;
	max_n: string;
	/** A JSON object of parameters to set. */
	params_set: string;
	// fast_response
	message: string;
	block: boolean;
	// tools
	tools_mode: "passthrough" | "filtered" | "none";
	allow_tools: string;
	block_tools: string;
}

/** An editor error: an i18n key under ruleActions.errors and its values. */
export interface ActionFormError {
	key:
		| "promptRequired"
		| "headerLine"
		| "headersEmpty"
		| "number"
		| "setJson"
		| "paramsEmpty"
		| "messageRequired"
		| "duplicate"
		| "tooMany";
	values?: Record<string, string | number>;
}

export function emptyActionForm(type: RoutingActionType): ActionFormValues {
	return {
		type,
		system_prompt: "",
		prompt_mode: "insert",
		header_add: "",
		header_update: "",
		header_delete: "",
		blocked_params: "",
		default_max_tokens: "",
		max_tokens_limit: "",
		max_n: "",
		params_set: "",
		message: "",
		block: false,
		tools_mode: "filtered",
		allow_tools: "",
		block_tools: "",
	};
}

/** Splits a comma- or newline-separated list, dropping blanks. */
export function parseList(text: string): string[] {
	return text
		.split(/[,\n]/)
		.map((item) => item.trim())
		.filter(Boolean);
}

export function formatHeaderLines(pairs: HeaderPair[] | undefined): string {
	return (pairs ?? []).map((pair) => `${pair.name}: ${pair.value}`).join("\n");
}

/** Parses "Name: value" lines; returns the 1-based line of the first bad one. */
export function parseHeaderLines(text: string): { pairs: HeaderPair[]; badLine?: number } {
	const pairs: HeaderPair[] = [];
	const lines = text.split("\n");
	for (let i = 0; i < lines.length; i++) {
		const line = lines[i].trim();
		if (!line) continue;
		const colon = line.indexOf(":");
		const name = colon > 0 ? line.slice(0, colon).trim() : "";
		if (!name || /\s/.test(name)) return { pairs, badLine: i + 1 };
		pairs.push({ name, value: line.slice(colon + 1).trim() });
	}
	return { pairs };
}

const numberText = (value: number | undefined) => (value === undefined || value === null ? "" : String(value));

export function actionToForm(action: RoutingAction): ActionFormValues {
	const form = emptyActionForm(action.type);
	switch (action.type) {
		case "system_prompt":
			return { ...form, system_prompt: action.system_prompt ?? "", prompt_mode: action.mode ?? "insert" };
		case "header_mutation":
			return {
				...form,
				header_add: formatHeaderLines(action.add),
				header_update: formatHeaderLines(action.update),
				header_delete: (action.delete ?? []).join("\n"),
			};
		case "request_params":
			return {
				...form,
				blocked_params: (action.blocked_params ?? []).join(", "),
				default_max_tokens: numberText(action.default_max_tokens),
				max_tokens_limit: numberText(action.max_tokens_limit),
				max_n: numberText(action.max_n),
				params_set: action.set && Object.keys(action.set).length > 0 ? JSON.stringify(action.set, null, 2) : "",
			};
		case "fast_response":
			return { ...form, message: action.message ?? "", block: action.block ?? false };
		case "tools":
			return {
				...form,
				tools_mode: action.mode ?? "filtered",
				allow_tools: (action.allow_tools ?? []).join(", "),
				block_tools: (action.block_tools ?? []).join(", "),
			};
	}
}

function positiveInt(text: string, field: string): { value?: number; error?: ActionFormError } {
	const trimmed = text.trim();
	if (!trimmed) return {};
	const value = Number(trimmed);
	if (!Number.isInteger(value) || value <= 0) return { error: { key: "number", values: { field } } };
	return { value };
}

/** Maps one editor entry to its API action, or the first problem with it. */
export function formToAction(form: ActionFormValues): { action?: RoutingAction; error?: ActionFormError } {
	switch (form.type) {
		case "system_prompt": {
			if (!form.system_prompt.trim()) return { error: { key: "promptRequired" } };
			return { action: { type: "system_prompt", system_prompt: form.system_prompt, mode: form.prompt_mode } };
		}
		case "header_mutation": {
			const add = parseHeaderLines(form.header_add);
			if (add.badLine) return { error: { key: "headerLine", values: { field: "add", line: add.badLine } } };
			const update = parseHeaderLines(form.header_update);
			if (update.badLine) return { error: { key: "headerLine", values: { field: "update", line: update.badLine } } };
			const remove = parseList(form.header_delete);
			if (add.pairs.length + update.pairs.length + remove.length === 0) return { error: { key: "headersEmpty" } };
			const action: RoutingAction = { type: "header_mutation" };
			if (add.pairs.length) action.add = add.pairs;
			if (update.pairs.length) action.update = update.pairs;
			if (remove.length) action.delete = remove;
			return { action };
		}
		case "request_params": {
			const action: RoutingAction = { type: "request_params" };
			const blocked = parseList(form.blocked_params);
			if (blocked.length) action.blocked_params = blocked;
			for (const field of ["default_max_tokens", "max_tokens_limit", "max_n"] as const) {
				const parsed = positiveInt(form[field], field);
				if (parsed.error) return { error: parsed.error };
				if (parsed.value !== undefined) action[field] = parsed.value;
			}
			if (form.params_set.trim()) {
				let set: unknown;
				try {
					set = JSON.parse(form.params_set);
				} catch {
					return { error: { key: "setJson" } };
				}
				if (!set || typeof set !== "object" || Array.isArray(set)) return { error: { key: "setJson" } };
				if (Object.keys(set).length) action.set = set as Record<string, unknown>;
			}
			if (Object.keys(action).length === 1) return { error: { key: "paramsEmpty" } };
			return { action };
		}
		case "fast_response": {
			if (!form.message.trim()) return { error: { key: "messageRequired" } };
			return { action: { type: "fast_response", message: form.message, block: form.block } };
		}
		case "tools": {
			const action: RoutingAction = { type: "tools", mode: form.tools_mode };
			if (form.tools_mode === "filtered") {
				const allow = parseList(form.allow_tools);
				const block = parseList(form.block_tools);
				if (allow.length) action.allow_tools = allow;
				if (block.length) action.block_tools = block;
			}
			return { action };
		}
	}
}

/** Maps the editor's list; errors are keyed by entry index. */
export function formsToActions(forms: ActionFormValues[]): { actions: RoutingAction[]; errors: Record<number, ActionFormError> } {
	const actions: RoutingAction[] = [];
	const errors: Record<number, ActionFormError> = {};
	const seen = new Set<RoutingActionType>();
	forms.forEach((form, index) => {
		if (index >= MAX_ROUTING_ACTIONS) {
			errors[index] = { key: "tooMany", values: { max: MAX_ROUTING_ACTIONS } };
			return;
		}
		if (seen.has(form.type)) {
			errors[index] = { key: "duplicate" };
			return;
		}
		seen.add(form.type);
		const { action, error } = formToAction(form);
		if (error) errors[index] = error;
		else if (action) actions.push(action);
	});
	return { actions, errors };
}

/** Action types a rule can still add (at most one of each). */
export function unusedActionTypes(forms: ActionFormValues[]): RoutingActionType[] {
	const used = new Set(forms.map((form) => form.type));
	return ROUTING_ACTION_TYPES.filter((type) => !used.has(type));
}

/** A target row the user left empty (no provider, model or key). */
export function isBlankTarget(target: { provider?: string; model?: string; key_id?: string }): boolean {
	return !target.provider?.trim() && !target.model?.trim() && !target.key_id?.trim();
}

/** Splits "vllm-sr:<name>@<hash>" into its parts; other origins come back as source only. */
export function parseOrigin(origin: string | undefined): { source: string; name?: string; hash?: string } | null {
	if (!origin) return null;
	const match = /^([^:]+):(.+?)(?:@([^@]+))?$/.exec(origin);
	if (!match) return { source: origin };
	return { source: match[1], name: match[2], hash: match[3] };
}

// ---- import ----

export interface ModelMapRow {
	from: string;
	to: string;
}

/** Builds the import's model_map from editor rows; blank rows are skipped. */
export function modelMapFromRows(rows: ModelMapRow[]): Record<string, string> | undefined {
	const out: Record<string, string> = {};
	for (const row of rows) {
		const from = row.from.trim();
		const to = row.to.trim();
		if (from && to) out[from] = to;
	}
	return Object.keys(out).length ? out : undefined;
}

const SEVERITY_ORDER: Record<ImportLossSeverity, number> = { error: 0, warning: 1, info: 2 };

/** Losses with errors first, then warnings, then infos (stable within a severity). */
export function sortLosses(losses: ImportLoss[]): ImportLoss[] {
	return losses
		.map((loss, index) => ({ loss, index }))
		.sort((a, b) => SEVERITY_ORDER[a.loss.severity] - SEVERITY_ORDER[b.loss.severity] || a.index - b.index)
		.map(({ loss }) => loss);
}

export function lossBadgeVariant(severity: ImportLossSeverity): "destructive" | "warning" | "secondary" {
	return severity === "error" ? "destructive" : severity === "warning" ? "warning" : "secondary";
}

// ---- rules/test ----

export function verdictBadgeVariant(verdict: RoutingVerdict): "success" | "secondary" | "warning" | "destructive" {
	switch (verdict) {
		case "match":
			return "success";
		case "unknown":
			return "warning";
		case "invalid":
			return "destructive";
		default:
			return "secondary";
	}
}

export interface HeaderPreviewRow {
	op: "set" | "append" | "remove";
	name: string;
	value?: string;
}

/** Flattens the preview's `{set, append, remove}` headers into rows. */
export function headerPreviewRows(headers: RoutingTestRequestPreview["headers"]): HeaderPreviewRow[] {
	if (!headers) return [];
	const rows: HeaderPreviewRow[] = [];
	for (const [name, value] of Object.entries(headers.set ?? {})) rows.push({ op: "set", name, value });
	for (const [name, value] of headers.append ?? []) rows.push({ op: "append", name, value });
	for (const name of headers.remove ?? []) rows.push({ op: "remove", name });
	return rows;
}

/** The system messages the upstream call gets, as text. */
export function systemPromptsOf(preview: RoutingTestRequestPreview | undefined): string[] {
	const out: string[] = [];
	for (const message of preview?.messages ?? []) {
		if (message.role !== "system" && message.role !== "developer") continue;
		const content = message.content;
		if (typeof content === "string") out.push(content);
		else if (Array.isArray(content)) {
			const text = content
				.map((part) => (part && typeof part === "object" && "text" in part ? String((part as { text: unknown }).text) : ""))
				.filter(Boolean)
				.join("\n");
			if (text) out.push(text);
		}
	}
	return out;
}

/** Renders a projection or signal value for display. */
export function formatTraceValue(value: unknown): string {
	if (value === undefined || value === null) return "—";
	if (typeof value === "number") return Number.isInteger(value) ? String(value) : value.toFixed(3);
	if (typeof value === "string") return value;
	return JSON.stringify(value);
}
