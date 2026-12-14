import type { Projection } from "@/lib/types/projections";
import { describe, expect, test } from "vitest";
import {
	emptyProjectionForm,
	formToProjection,
	projectionCelNames,
	projectionToForm,
	projectionUpdateBody,
	validateProjectionForm,
} from "./projections";

const score: Projection = {
	name: "effort",
	description: "How much work",
	type: "score",
	inputs: [
		{ signal: "complexity", value: "raw", weight: 1 },
		{ signal: "domain", label: "math", value: "probability", weight: 0.5, match: 1, miss: 0 },
	],
	bands: [
		{ name: "effort_low", lt: 0.4 },
		{ name: "effort_high", gte: 0.4 },
	],
	method: "threshold_bands",
	slope: 12,
	enabled: true,
};

const partition: Projection = {
	name: "lane",
	description: "",
	type: "partition",
	members: [{ signal: "domain", label: "code", name: "code" }, "chat_like"],
	semantics: "softmax",
	temperature: 0.5,
	default: "code",
	enabled: false,
};

describe("projection form round-trip", () => {
	test("score", () => {
		const form = projectionToForm(score);
		expect(validateProjectionForm(form, { isNew: true })).toEqual({});
		expect(formToProjection(form)).toEqual(score);
	});

	test("partition", () => {
		const form = projectionToForm(partition);
		expect(validateProjectionForm(form, { isNew: true })).toEqual({});
		expect(formToProjection(form)).toEqual(partition);
	});

	test("a partition without a default omits it", () => {
		const { default: _default, ...rest } = partition;
		expect(formToProjection(projectionToForm(rest))).not.toHaveProperty("default");
	});

	test("the empty form validates once named", () => {
		const form = { ...emptyProjectionForm(), name: "effort" };
		expect(validateProjectionForm(form, { isNew: true })).toEqual({});
		expect(validateProjectionForm({ ...form, type: "partition" }, { isNew: true })).toEqual({});
	});

	test("update body drops the name", () => {
		expect(projectionUpdateBody(score)).not.toHaveProperty("name");
		expect(projectionUpdateBody(score).inputs).toEqual(score.inputs);
	});
});

describe("projection validation", () => {
	const base = { ...emptyProjectionForm(), name: "effort" };
	const check = (changes: Partial<typeof base>, isNew = true) => validateProjectionForm({ ...base, ...changes }, { isNew });

	test("names", () => {
		expect(check({ name: "" }).name?.key).toBe("nameRequired");
		expect(check({ name: "Effort" }).name?.key).toBe("nameFormat");
		expect(check({ name: "1x" }).name?.key).toBe("nameFormat");
		expect(check({ name: `a${"b".repeat(64)}` }).name?.key).toBe("nameLength");
		expect(check({ name: "effort_p" }).name?.key).toBe("nameSuffix");
		// The name cannot change, so an edit does not check it.
		expect(check({ name: "" }, false).name).toBeUndefined();
	});

	test("score JSON", () => {
		expect(check({ inputs: "{" }).inputs?.key).toBe("json");
		expect(check({ inputs: "{}" }).inputs?.key).toBe("notArray");
		expect(check({ inputs: "[]" }).inputs?.key).toBe("inputsEmpty");
		expect(check({ inputs: '[{"signal":"a","cel":"b"}]' }).inputs).toEqual({ key: "inputSource", values: { index: 0 } });
		expect(check({ inputs: '[{"weight":1}]' }).inputs?.key).toBe("inputSource");
		expect(check({ bands: '[{"name":"ok"},{"lt":1}]' }).bands).toEqual({ key: "bandName", values: { index: 1 } });
		expect(check({ bands: "" }).bands).toBeUndefined();
		expect(check({ slope: "0" }).slope?.key).toBe("positive");
		expect(check({ slope: "" }).slope?.key).toBe("positive");
	});

	test("partition fields", () => {
		expect(check({ type: "partition", members: '["a"]' }).members?.key).toBe("membersTooFew");
		expect(check({ type: "partition", temperature: "-1" }).temperature?.key).toBe("positive");
		// Score fields are not checked for a partition.
		expect(check({ type: "partition", inputs: "{" }).inputs).toBeUndefined();
	});

	test("description length", () => {
		expect(check({ description: "x".repeat(501) }).description?.key).toBe("descriptionLength");
	});
});

describe("projectionCelNames", () => {
	test("uses the served names, else the projection's own", () => {
		expect(projectionCelNames({ ...score, cel: ["effort", "effort_low", "effort_low_p"] })).toEqual([
			"effort",
			"effort_low",
			"effort_low_p",
		]);
		expect(projectionCelNames(score)).toEqual(["effort"]);
	});
});
