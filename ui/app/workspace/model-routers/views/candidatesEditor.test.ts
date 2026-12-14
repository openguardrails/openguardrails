import { describe, expect, it } from "vitest";
import type { TFunction } from "i18next";
import { DEFAULT_SELECTOR_FORM_VALUES, toSelectorForm, toSelectorPayload } from "@/app/workspace/complexity-router/formSchema";
import { EMPTY_CANDIDATE, toCandidateForms, toCandidatePayload, validateCandidates } from "./candidatesEditor";

const t = ((key: string) => key) as unknown as TFunction<"models">;

describe("candidates", () => {
	it("round-trips a saved candidate without tier or weight", () => {
		const saved = [
			{ provider: "openai", model: "gpt-4o-mini", description: "cheap", quality: 0.5, fallbacks: ["openai/gpt-4o"] },
			{ model: "local" },
		];
		const forms = toCandidateForms(saved);
		expect(forms[0]).toEqual({
			provider: "openai",
			model: "gpt-4o-mini",
			key_id: "",
			description: "cheap",
			quality: "0.5",
			fallbacks: "openai/gpt-4o",
		});
		expect(toCandidatePayload(forms)).toEqual(saved);
	});

	it("validates like the gateway", () => {
		const errors = validateCandidates(
			[
				{ ...EMPTY_CANDIDATE, provider: "a" },
				{ ...EMPTY_CANDIDATE, model: "q", quality: "2" },
				{ ...EMPTY_CANDIDATE, model: "m" },
				{ ...EMPTY_CANDIDATE, model: "M" },
				{ ...EMPTY_CANDIDATE, model: "x", fallbacks: "nope" },
			],
			t,
		);
		expect(errors).toEqual({
			0: "routing.modelRouters.candidates.modelRequired",
			1: "routing.modelRouters.candidates.qualityRange",
			3: "routing.modelRouters.candidates.duplicate",
			4: "routing.modelRouters.candidates.fallbackFormat",
		});
		const many = Array.from({ length: 21 }, (_, i) => ({ ...EMPTY_CANDIDATE, model: `m${i}` }));
		expect(validateCandidates(many, t).list).toBe("routing.modelRouters.candidates.tooMany");
	});
});

describe("selector blocks", () => {
	it("sends only the chosen classifier's block, unset values left out", () => {
		expect(toSelectorPayload("semantic", DEFAULT_SELECTOR_FORM_VALUES)).toEqual({});
		expect(toSelectorPayload("targets", DEFAULT_SELECTOR_FORM_VALUES)).toEqual({ system_one: {} });
		expect(toSelectorPayload("escalate", DEFAULT_SELECTOR_FORM_VALUES)).toEqual({
			escalate: { accept: { answer_check: { gte: 0.7 } }, order: "listed", on_error: "last_attempt" },
		});
		expect(toSelectorPayload("multi_factor", DEFAULT_SELECTOR_FORM_VALUES)).toEqual({
			multi_factor: {
				weights: { quality: 0.25, latency: 0.25, cost: 0.25, load: 0.25 },
				expected_output_tokens: 256,
				on_no_candidates: "cheapest",
			},
		});
	});

	it("reads a saved refusal check and limits back", () => {
		const form = toSelectorForm({
			keywords: { simple_keywords: [], medium_keywords: [], complex_keywords: [] },
			escalate: { accept: { refusal: false }, order: "cost", on_error: "fail" },
			multi_factor: { weights: { quality: 1 }, slo: { max_cost: 0.01 }, on_no_candidates: "fail" },
		});
		expect(form.escalate.accept).toBe("refusal");
		expect(toSelectorPayload("escalate", form).escalate).toEqual({ accept: { refusal: false }, order: "cost", on_error: "fail" });
		expect(toSelectorPayload("multi_factor", form).multi_factor).toEqual({
			weights: { quality: 1, latency: 0, cost: 0, load: 0 },
			slo: { max_cost: 0.01 },
			expected_output_tokens: 256,
			on_no_candidates: "fail",
		});
	});
});
