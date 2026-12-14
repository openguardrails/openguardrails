/**
 * Pure helpers for projections: the editor form <-> API mapping and its
 * validation. Inputs, bands and members are edited as JSON; the server checks
 * the rest (sources exist, bands do not clash, no cycles).
 */

import {
	DEFAULT_PROJECTION_SLOPE,
	type Projection,
	type ProjectionMethod,
	type ProjectionSemantics,
	type ProjectionType,
} from "@/lib/types/projections";

export const PROJECTION_NAME_RE = /^[a-z][a-z0-9_]*$/;
export const PROJECTION_NAME_MAX = 64;

export interface ProjectionFormValues {
	name: string;
	description: string;
	type: ProjectionType;
	enabled: boolean;
	// score
	inputs: string;
	bands: string;
	method: ProjectionMethod;
	slope: string;
	// partition
	members: string;
	semantics: ProjectionSemantics;
	temperature: string;
	default: string;
}

/** An editor error: an i18n key under projections.errors and its values. */
export interface ProjectionFormError {
	key:
		| "nameRequired"
		| "nameFormat"
		| "nameLength"
		| "nameSuffix"
		| "json"
		| "notArray"
		| "inputsEmpty"
		| "inputSource"
		| "bandName"
		| "membersTooFew"
		| "positive"
		| "descriptionLength";
	values?: Record<string, string | number>;
}

export type ProjectionFormErrors = Partial<Record<keyof ProjectionFormValues, ProjectionFormError>>;

const pretty = (value: unknown) => JSON.stringify(value, null, 2);

export const EXAMPLE_INPUTS = [{ signal: "complexity", value: "raw", weight: 1 }];
export const EXAMPLE_BANDS = [
	{ name: "effort_low", lt: 0.4 },
	{ name: "effort_high", gte: 0.4 },
];
export const EXAMPLE_MEMBERS = [
	{ signal: "domain", label: "code" },
	{ signal: "domain", label: "math" },
];

export function emptyProjectionForm(): ProjectionFormValues {
	return {
		name: "",
		description: "",
		type: "score",
		enabled: true,
		inputs: pretty(EXAMPLE_INPUTS),
		bands: pretty(EXAMPLE_BANDS),
		method: "threshold_bands",
		slope: String(DEFAULT_PROJECTION_SLOPE),
		members: pretty(EXAMPLE_MEMBERS),
		semantics: "exclusive",
		temperature: "1",
		default: "",
	};
}

export function projectionToForm(projection: Projection): ProjectionFormValues {
	const empty = emptyProjectionForm();
	const isScore = projection.type !== "partition";
	return {
		name: projection.name,
		description: projection.description ?? "",
		type: isScore ? "score" : "partition",
		enabled: projection.enabled !== false,
		inputs: isScore ? pretty(projection.inputs ?? []) : empty.inputs,
		bands: isScore ? pretty(projection.bands ?? []) : empty.bands,
		method: projection.method ?? "threshold_bands",
		slope: String(projection.slope ?? DEFAULT_PROJECTION_SLOPE),
		members: isScore ? empty.members : pretty(projection.members ?? []),
		semantics: projection.semantics ?? "exclusive",
		temperature: String(projection.temperature ?? 1),
		default: projection.default ?? "",
	};
}

function parseArray(text: string): { value?: unknown[]; error?: ProjectionFormError } {
	let value: unknown;
	try {
		value = JSON.parse(text.trim() || "[]");
	} catch (err) {
		return { error: { key: "json", values: { message: err instanceof Error ? err.message : String(err) } } };
	}
	if (!Array.isArray(value)) return { error: { key: "notArray" } };
	return { value };
}

function positive(text: string): boolean {
	const value = Number(text);
	return text.trim() !== "" && Number.isFinite(value) && value > 0;
}

export function validateProjectionForm(form: ProjectionFormValues, { isNew }: { isNew: boolean }): ProjectionFormErrors {
	const errors: ProjectionFormErrors = {};
	if (isNew) {
		const name = form.name.trim();
		if (!name) errors.name = { key: "nameRequired" };
		else if (!PROJECTION_NAME_RE.test(name)) errors.name = { key: "nameFormat" };
		else if (name.length > PROJECTION_NAME_MAX) errors.name = { key: "nameLength", values: { max: PROJECTION_NAME_MAX } };
		else if (name.endsWith("_p")) errors.name = { key: "nameSuffix" };
	}
	if (form.description.length > 500) errors.description = { key: "descriptionLength", values: { max: 500 } };
	if (form.type === "score") {
		const inputs = parseArray(form.inputs);
		if (inputs.error) errors.inputs = inputs.error;
		else if (!inputs.value?.length) errors.inputs = { key: "inputsEmpty" };
		else {
			const bad = inputs.value.findIndex((input) => {
				if (!input || typeof input !== "object") return true;
				const sources = ["signal", "cel", "projection"].filter((k) => (input as Record<string, unknown>)[k] != null);
				return sources.length !== 1;
			});
			if (bad >= 0) errors.inputs = { key: "inputSource", values: { index: bad } };
		}
		const bands = parseArray(form.bands);
		if (bands.error) errors.bands = bands.error;
		else {
			const bad = (bands.value ?? []).findIndex((band) => {
				const name = band && typeof band === "object" ? (band as Record<string, unknown>).name : undefined;
				return typeof name !== "string" || !PROJECTION_NAME_RE.test(name);
			});
			if (bad >= 0) errors.bands = { key: "bandName", values: { index: bad } };
		}
		if (!positive(form.slope)) errors.slope = { key: "positive" };
	} else {
		const members = parseArray(form.members);
		if (members.error) errors.members = members.error;
		else if ((members.value?.length ?? 0) < 2) errors.members = { key: "membersTooFew" };
		if (!positive(form.temperature)) errors.temperature = { key: "positive" };
	}
	return errors;
}

/** The API document for a validated form. */
export function formToProjection(form: ProjectionFormValues): Projection {
	const base: Projection = {
		name: form.name.trim(),
		description: form.description.trim(),
		type: form.type,
		enabled: form.enabled,
	};
	if (form.type === "score") {
		return {
			...base,
			inputs: JSON.parse(form.inputs.trim() || "[]"),
			bands: JSON.parse(form.bands.trim() || "[]"),
			method: form.method,
			slope: Number(form.slope),
		};
	}
	const projection: Projection = {
		...base,
		members: JSON.parse(form.members.trim() || "[]"),
		semantics: form.semantics,
		temperature: Number(form.temperature),
	};
	if (form.default.trim()) projection.default = form.default.trim();
	return projection;
}

/** The PUT body: everything but the name (which cannot change). */
export function projectionUpdateBody(projection: Projection): Partial<Omit<Projection, "name">> {
	const { name: _name, ...rest } = projection;
	return rest;
}

/** The CEL names a projection publishes, or its own name when the server has not listed them. */
export function projectionCelNames(projection: Projection): string[] {
	return projection.cel?.length ? projection.cel : [projection.name];
}
