import i18n from "@/lib/i18n";
import { describe, expect, test } from "vitest";
import {
	analyzerConfigSchema,
	countCanonicalSemanticPhrases,
	DEFAULT_FORM_VALUES,
	getDecisionProviderState,
	isRouterConfigured,
	decisionGuidanceFormValues,
	decisionTimeoutFieldValue,
	shouldSeedLLMPrompt,
	toAnalyzerPayload,
	toFormValues,
} from "./formSchema";
import {
	DEFAULT_DECISION_CONFIG,
	MAX_DECISION_PREVIOUS_MESSAGE_COUNT,
	MAX_LLM_MESSAGE_HISTORY,
	MAX_LLM_PROMPT_CHARACTERS,
	MAX_SEMANTIC_MESSAGE_HISTORY,
	MAX_SEMANTIC_PHRASE_CHARACTERS,
	MAX_SEMANTIC_TIMEOUT_MS,
	type AnalyzerConfig,
	type DecisionGuidanceDefaults,
	type ModelRouter,
	defaultDecisionTimeout,
} from "@/lib/types/complexityRouter";
import type { ModelProvider } from "@/lib/types/config";
import type { DBKey } from "@/lib/types/governance";

// The default decision model, as the form holds it and the gateway receives it.
const DEFAULT_MODEL = { provider: DEFAULT_DECISION_CONFIG.provider, model: DEFAULT_DECISION_CONFIG.model };

describe("fallback prompt initialization", () => {
	test("initializes an untouched empty prompt", () => {
		expect(shouldSeedLLMPrompt(true, "default", "", false)).toBe(true);
	});
	test("does not refill an intentionally cleared prompt, including a late default response", () => {
		expect(shouldSeedLLMPrompt(true, "default", "", true)).toBe(false);
	});
	test("does not replace custom text or initialize a disabled fallback", () => {
		expect(shouldSeedLLMPrompt(true, "default", "custom", false)).toBe(false);
		expect(shouldSeedLLMPrompt(false, "default", "", false)).toBe(false);
		expect(shouldSeedLLMPrompt(true, "", "", false)).toBe(false);
	});
});

function phraseList(prefix: string, count: number): string[] {
	return Array.from({ length: count }, (_, index) => `${prefix}-${index}`);
}

function formValues(simpleCount: number, semantic: boolean) {
	return {
		...DEFAULT_FORM_VALUES,
		keywords: {
			simple_keywords: phraseList("simple", simpleCount),
			medium_keywords: ["medium"],
			complex_keywords: ["complex"],
		},
		semantic: semantic
			? {
					...DEFAULT_FORM_VALUES.semantic,
					provider: "openai",
					embedding_model: "text-embedding-3-small",
				}
			: { ...DEFAULT_FORM_VALUES.semantic },
	};
}

// Synthetic shipped guidance; the real defaults come from the status endpoint.
const DECISION_DEFAULTS: DecisionGuidanceDefaults = {
	criteria: {
		SIMPLE: {
			definition: "simple definition",
			signals: ["s-signal"],
			examples: ["s-example"],
		},
		MEDIUM: {
			definition: "medium definition",
			signals: ["m-signal"],
			examples: ["m-example"],
		},
		COMPLEX: {
			definition: "complex definition",
			signals: ["c-signal"],
			examples: ["c-example"],
		},
	},
};

const EMPTY_DECISION_GUIDANCE = decisionGuidanceFormValues();

describe("Decision complexity configuration", () => {
	test("defaults to one prior user message and a 1500ms timeout", () => {
		expect(DEFAULT_FORM_VALUES.decision).toEqual({
			...DEFAULT_MODEL,
			previous_message_count: 1,
			timeout: "1500ms",
			min_confidence: 0,
			...EMPTY_DECISION_GUIDANCE,
		});
	});

	test("restores the saved classifier and defaults an empty legacy value", () => {
		const saved: AnalyzerConfig = {
			keywords: {
				simple_keywords: ["simple"],
				medium_keywords: ["medium"],
				complex_keywords: ["complex"],
			},
			classifier: "decision",
		};
		expect(toFormValues(saved).classifier).toBe("decision");
		expect(toFormValues({ ...saved, classifier: "llm" }).classifier).toBe("llm");
		expect(toFormValues({ ...saved, classifier: "" as never }).classifier).toBe("semantic");
	});

	test("builds a valid Decision payload with the configured timeout", () => {
		const values = {
			...DEFAULT_FORM_VALUES,
			classifier: "decision" as const,
			keywords: {
				simple_keywords: ["simple"],
				medium_keywords: ["medium"],
				complex_keywords: ["complex"],
			},
			decision: {
				...DEFAULT_MODEL,
				previous_message_count: 1,
				timeout: "400ms",
				min_confidence: 0,
				...EMPTY_DECISION_GUIDANCE,
			},
		};
		const parsed = analyzerConfigSchema.safeParse(values);
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;

		const payload = toAnalyzerPayload(parsed.data);
		expect(payload.classifier).toBe("decision");
		expect(payload.decision).toEqual({ ...DEFAULT_MODEL, previous_message_count: 1, timeout: "400ms" });
		expect(payload.semantic).toBeUndefined();
	});

	test("hidden Decision fields do not block a semantic save without a Decision fallback", () => {
		const values = {
			...DEFAULT_FORM_VALUES,
			keywords: {
				simple_keywords: ["simple"],
				medium_keywords: ["medium"],
				complex_keywords: ["complex"],
			},
			decision: {
				provider: "",
				model: "",
				previous_message_count: Number.NaN,
				timeout: "",
				min_confidence: 0,
				...EMPTY_DECISION_GUIDANCE,
			},
		};
		const parsed = analyzerConfigSchema.safeParse(values);
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;

		const saved: AnalyzerConfig = { ...parsed.data, decision: { previous_message_count: 2, timeout: "900ms" } };
		expect(toAnalyzerPayload(parsed.data, saved).decision).toEqual(saved.decision);
		expect(toAnalyzerPayload(parsed.data).decision).toBeUndefined();
	});

	test("rejects invalid Decision fields when Decision is the semantic fallback", () => {
		const values = {
			...DEFAULT_FORM_VALUES,
			keywords: {
				simple_keywords: ["simple"],
				medium_keywords: ["medium"],
				complex_keywords: ["complex"],
			},
			semantic: { ...DEFAULT_FORM_VALUES.semantic, fallback: "decision" as const },
			decision: { ...DEFAULT_MODEL, previous_message_count: 9, timeout: "", min_confidence: 2, ...EMPTY_DECISION_GUIDANCE },
		};
		const parsed = analyzerConfigSchema.safeParse(values);
		expect(parsed.success).toBe(false);
		if (parsed.success) return;
		expect(parsed.error.issues.map((issue) => issue.path.join("."))).toEqual(
			expect.arrayContaining(["decision.previous_message_count", "decision.timeout", "decision.min_confidence"]),
		);
	});
});

describe("Decision complexity form state", () => {
	const keywords = { simple_keywords: ["simple"], medium_keywords: ["medium"], complex_keywords: ["complex"] };

	test("fills a partial saved Decision block with defaults", () => {
		// Older gateways may omit the count; the cast models that wire shape.
		const partial = { timeout: "900ms" } as AnalyzerConfig["decision"];
		expect(toFormValues({ keywords, classifier: "decision", decision: partial }).decision).toEqual({
			...DEFAULT_MODEL,
			previous_message_count: 1,
			timeout: "900ms",
			min_confidence: 0,
			...EMPTY_DECISION_GUIDANCE,
		});
		expect(
			toFormValues({
				keywords,
				classifier: "decision",
				decision: { previous_message_count: 0 },
			}).decision,
		).toEqual({
			...DEFAULT_MODEL,
			previous_message_count: 0,
			timeout: "1500ms",
			min_confidence: 0,
			...EMPTY_DECISION_GUIDANCE,
		});
	});

	test("keeps a saved min_confidence and writes it to the payload only when set", () => {
		const saved: AnalyzerConfig = {
			classifier: "decision",
			keywords: { simple_keywords: ["simple"], medium_keywords: ["medium"], complex_keywords: ["complex"] },
			decision: { ...DEFAULT_MODEL, previous_message_count: 1, timeout: "1500ms", min_confidence: 0.7 },
		};
		const values = toFormValues(saved);
		expect(values.decision.min_confidence).toBe(0.7);
		expect(toAnalyzerPayload(values, saved).decision?.min_confidence).toBe(0.7);

		values.decision.min_confidence = 0;
		expect(toAnalyzerPayload(values, saved).decision).not.toHaveProperty("min_confidence");
	});

	test("keeps a saved decision model and round-trips it to the payload", () => {
		const form = toFormValues({
			keywords,
			classifier: "decision",
			decision: { provider: "nimble", model: "nimble-latest", previous_message_count: 1, timeout: "1500ms" },
		});
		expect(form.decision.provider).toBe("nimble");
		expect(form.decision.model).toBe("nimble-latest");
		const parsed = analyzerConfigSchema.safeParse(form);
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;
		expect(toAnalyzerPayload(parsed.data).decision).toMatchObject({ provider: "nimble", model: "nimble-latest" });
	});

	test("rejects a blank decision provider or model while the decision model is in use", () => {
		const base = { ...DEFAULT_FORM_VALUES, classifier: "decision" as const, keywords };
		for (const blank of [{ provider: "" }, { model: "  " }]) {
			const parsed = analyzerConfigSchema.safeParse({ ...base, decision: { ...base.decision, ...blank } });
			expect(parsed.success).toBe(false);
			if (parsed.success) continue;
			expect(parsed.error.issues.map((issue) => issue.path.join("."))).toContain(`decision.${Object.keys(blank)[0]}`);
		}
	});

	test("sends the Decision block when Decision is the semantic fallback", () => {
		const values = {
			...DEFAULT_FORM_VALUES,
			keywords,
			semantic: {
				...DEFAULT_FORM_VALUES.semantic,
				provider: "openai",
				embedding_model: "text-embedding-3-small",
				fallback: "decision" as const,
			},
			decision: {
				...DEFAULT_MODEL,
				previous_message_count: 3,
				timeout: "700ms",
				min_confidence: 0,
				...EMPTY_DECISION_GUIDANCE,
			},
		};
		const parsed = analyzerConfigSchema.safeParse(values);
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;
		const payload = toAnalyzerPayload(parsed.data);
		expect(payload.classifier).toBe("semantic");
		expect(payload.decision).toEqual({ ...DEFAULT_MODEL, previous_message_count: 3, timeout: "700ms" });
	});

	test("allows session routing with Decision as the classifier and no semantic setup", () => {
		const values = { ...DEFAULT_FORM_VALUES, classifier: "decision" as const, keywords, session: { enabled: true } };
		expect(analyzerConfigSchema.safeParse(values).success).toBe(true);
		expect(
			analyzerConfigSchema.safeParse({
				...values,
				classifier: "semantic" as const,
			}).success,
		).toBe(false);
	});

	test("rejects out-of-range Decision history and non-positive timeouts when Decision is primary", () => {
		const base = {
			...DEFAULT_FORM_VALUES,
			classifier: "decision" as const,
			keywords,
		};
		for (const decision of [
			{ previous_message_count: 6, timeout: "1500ms" },
			{ previous_message_count: -1, timeout: "1500ms" },
			{ previous_message_count: 1.5, timeout: "1500ms" },
			{ previous_message_count: Number.NaN, timeout: "1500ms" },
			{ previous_message_count: 1, timeout: "0ms" },
			{ previous_message_count: 1, timeout: "" },
			{ previous_message_count: 1, timeout: "1500ms", min_confidence: 1.01 },
			{ previous_message_count: 1, timeout: "1500ms", min_confidence: -0.1 },
			{ previous_message_count: 1, timeout: "1500ms", min_confidence: Number.NaN },
		]) {
			expect(
				analyzerConfigSchema.safeParse({
					...base,
					decision: { ...DEFAULT_MODEL, min_confidence: 0, ...decision, ...EMPTY_DECISION_GUIDANCE },
				}).success,
			).toBe(false);
		}
	});
});

describe("Decision classification guidance", () => {
	const keywords = { simple_keywords: ["simple"], medium_keywords: ["medium"], complex_keywords: ["complex"] };
	const decisionValues = (guidance: ReturnType<typeof decisionGuidanceFormValues>) => ({
		...DEFAULT_FORM_VALUES,
		classifier: "decision" as const,
		keywords,
		decision: { ...DEFAULT_MODEL, previous_message_count: 1, timeout: "1500ms", min_confidence: 0, ...guidance },
	});

	test("seeds unset guidance from the shipped defaults", () => {
		expect(decisionGuidanceFormValues(undefined, DECISION_DEFAULTS)).toEqual({
			criteria: {
				SIMPLE: {
					definition: "simple definition",
					signals: ["s-signal"],
					examples: ["s-example"],
				},
				MEDIUM: {
					definition: "medium definition",
					signals: ["m-signal"],
					examples: ["m-example"],
				},
				COMPLEX: {
					definition: "complex definition",
					signals: ["c-signal"],
					examples: ["c-example"],
				},
			},
		});
	});

	test("keeps saved overrides field by field and defaults the rest", () => {
		const seeded = decisionGuidanceFormValues(
			{
				previous_message_count: 1,
				criteria: {
					MEDIUM: { signals: ["custom signal"] },
					SIMPLE: { definition: "custom definition" },
				},
			},
			DECISION_DEFAULTS,
		);
		expect(seeded.criteria.MEDIUM).toEqual({
			definition: "medium definition",
			signals: ["custom signal"],
			examples: ["m-example"],
		});
		expect(seeded.criteria.SIMPLE).toEqual({
			definition: "custom definition",
			signals: ["s-signal"],
			examples: ["s-example"],
		});
	});

	test("sends seeded guidance for the gateway to reduce against its defaults", () => {
		const parsed = analyzerConfigSchema.safeParse(decisionValues(decisionGuidanceFormValues(undefined, DECISION_DEFAULTS)));
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;
		const payload = toAnalyzerPayload(parsed.data);
		expect(payload.decision?.criteria?.COMPLEX).toEqual({
			definition: "complex definition",
			signals: ["c-signal"],
			examples: ["c-example"],
		});
	});

	test("omits unseeded guidance so the gateway sends its defaults", () => {
		const parsed = analyzerConfigSchema.safeParse(decisionValues(EMPTY_DECISION_GUIDANCE));
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;
		expect(toAnalyzerPayload(parsed.data).decision).toEqual({
			...DEFAULT_MODEL,
			previous_message_count: 1,
			timeout: "1500ms",
		});
	});

	test("rejects an emptied definition or list once guidance is seeded", () => {
		const seeded = decisionGuidanceFormValues(undefined, DECISION_DEFAULTS);
		const emptiedList = analyzerConfigSchema.safeParse(
			decisionValues({
				...seeded,
				criteria: {
					...seeded.criteria,
					SIMPLE: { ...seeded.criteria.SIMPLE, signals: [] },
				},
			}),
		);
		expect(emptiedList.success).toBe(false);
		if (emptiedList.success) return;
		expect(emptiedList.error.issues.map((issue) => issue.path.join("."))).toContain("decision.criteria.SIMPLE.signals");
		const emptiedDefinition = analyzerConfigSchema.safeParse(
			decisionValues({
				...seeded,
				criteria: {
					...seeded.criteria,
					SIMPLE: { ...seeded.criteria.SIMPLE, definition: " " },
				},
			}),
		);
		expect(emptiedDefinition.success).toBe(false);
		if (emptiedDefinition.success) return;
		expect(emptiedDefinition.error.issues.map((issue) => issue.path.join("."))).toContain("decision.criteria.SIMPLE.definition");
	});

	test("rejects guidance past the gateway's size bounds", () => {
		const seeded = decisionGuidanceFormValues(undefined, DECISION_DEFAULTS);
		const tooMany = Array.from({ length: 13 }, (_, i) => `signal ${i}`);
		expect(
			analyzerConfigSchema.safeParse(
				decisionValues({
					...seeded,
					criteria: {
						...seeded.criteria,
						MEDIUM: { ...seeded.criteria.MEDIUM, signals: tooMany },
					},
				}),
			).success,
		).toBe(false);
		expect(
			analyzerConfigSchema.safeParse(
				decisionValues({
					...seeded,
					criteria: {
						...seeded.criteria,
						MEDIUM: { ...seeded.criteria.MEDIUM, signals: ["x".repeat(301)] },
					},
				}),
			).success,
		).toBe(false);
		expect(
			analyzerConfigSchema.safeParse(
				decisionValues({
					...seeded,
					criteria: {
						...seeded.criteria,
						MEDIUM: { ...seeded.criteria.MEDIUM, definition: "x".repeat(501) },
					},
				}),
			).success,
		).toBe(false);
	});

	test("shows the saved Decision timeout as editable milliseconds", () => {
		expect(defaultDecisionTimeout("ngila")).toBe("5000ms");
		expect(defaultDecisionTimeout("typesafe")).toBe("1500ms");
		expect(decisionTimeoutFieldValue("400ms")).toBe("400");
		expect(decisionTimeoutFieldValue("1.5s")).toBe(1500);
		expect(decisionTimeoutFieldValue(undefined)).toBe(1500);
		expect(decisionTimeoutFieldValue("")).toBe("");
	});
});

describe("router configuration state", () => {
	test("treats Decision as configured without a semantic block", () => {
		expect(
			isRouterConfigured({
				keywords: {
					simple_keywords: [],
					medium_keywords: [],
					complex_keywords: [],
				},
				classifier: "decision",
			}),
		).toBe(true);
	});

	test("treats the llm classifier as configured once it has its model", () => {
		const keywords = { simple_keywords: ["a"], medium_keywords: ["b"], complex_keywords: ["c"] };
		expect(isRouterConfigured({ keywords, classifier: "llm" })).toBe(false);
		expect(isRouterConfigured({ keywords, classifier: "llm", llm: { provider: "openai", model: "gpt-4o-mini" } })).toBe(true);
	});

	test("does not treat phrases alone as configured", () => {
		expect(
			isRouterConfigured({
				keywords: {
					simple_keywords: ["a"],
					medium_keywords: ["b"],
					complex_keywords: ["c"],
				},
			}),
		).toBe(false);
		expect(isRouterConfigured(undefined)).toBe(false);
	});
});

describe("decision model provider state", () => {
	const provider = (overrides: Partial<ModelProvider> = {}) =>
		({ name: "typesafe", provider_status: "active", ...overrides }) as ModelProvider;
	const key = (overrides: Partial<DBKey> = {}) => ({ provider: "typesafe", ...overrides }) as DBKey;

	test("reports a missing provider", () => {
		expect(getDecisionProviderState([], [key()], "typesafe")).toBe("missing");
		expect(getDecisionProviderState(undefined, undefined, "typesafe")).toBe("missing");
		expect(getDecisionProviderState([provider()], [key()], "nimble")).toBe("missing");
	});

	test("reports a provider that failed to initialise", () => {
		expect(getDecisionProviderState([provider({ provider_status: "error" } as Partial<ModelProvider>)], [key()], "typesafe")).toBe(
			"failing",
		);
	});

	test("requires an enabled key on the selected provider, treating an omitted flag as enabled", () => {
		expect(getDecisionProviderState([provider()], [key({ enabled: false } as Partial<DBKey>)], "typesafe")).toBe("no-enabled-key");
		expect(getDecisionProviderState([provider()], [key({ provider: "openai" } as Partial<DBKey>)], "typesafe")).toBe("no-enabled-key");
		expect(getDecisionProviderState([provider()], [key()], "typesafe")).toBe("configured");
		expect(
			getDecisionProviderState(
				[provider()],
				[key({ enabled: false } as Partial<DBKey>), key({ enabled: true } as Partial<DBKey>)],
				"typesafe",
			),
		).toBe("configured");
	});

	test("checks the selected custom provider and accepts a keyless one without keys", () => {
		const nimble = provider({ name: "nimble", custom_provider_config: { base_provider_type: "typesafe" } } as Partial<ModelProvider>);
		const laya = provider({
			name: "Laya",
			custom_provider_config: { base_provider_type: "typesafe", is_key_less: true },
		} as Partial<ModelProvider>);
		expect(getDecisionProviderState([provider(), nimble], [key()], "nimble")).toBe("no-enabled-key");
		expect(getDecisionProviderState([provider(), nimble], [key({ provider: "nimble" } as Partial<DBKey>)], "nimble")).toBe("configured");
		expect(getDecisionProviderState([laya], [], "Laya")).toBe("configured");
	});

	test("ignores a model-listing failure", () => {
		const cloudflare = provider({ name: "cloudflare", status: "list_models_failed" } as Partial<ModelProvider>);
		expect(getDecisionProviderState([cloudflare], [key({ provider: "cloudflare" } as Partial<DBKey>)], "cloudflare")).toBe("configured");
		const laya = provider({
			name: "Laya",
			status: "list_models_failed",
			custom_provider_config: { base_provider_type: "typesafe", is_key_less: true },
		} as Partial<ModelProvider>);
		expect(getDecisionProviderState([laya], [], "Laya")).toBe("configured");
	});
});

describe("decision model providers", () => {
	const keywords = { simple_keywords: ["simple"], medium_keywords: ["medium"], complex_keywords: ["complex"] };

	test("leaves OpenRouter's decision model to the decisions listing", () => {
		// The picker offers only the models /api/models marks as serving decisions, so the
		// schema accepts any OpenRouter model rather than a fixed list.
		const base = { ...DEFAULT_FORM_VALUES, classifier: "decision" as const, keywords };
		const parse = (model: string) =>
			analyzerConfigSchema.safeParse({ ...base, decision: { ...base.decision, provider: "openrouter", model } });
		expect(parse("~typesafe/jev-latest").success).toBe(true);
		expect(parse("cloudflare/clef").success).toBe(true);
	});
});

describe("semantic complexity phrase limit", () => {
	test("accepts exactly 750 canonical phrases", () => {
		expect(analyzerConfigSchema.safeParse(formValues(748, true)).success).toBe(true);
	});

	test("rejects 751 canonical phrases with tier counts", () => {
		const result = analyzerConfigSchema.safeParse(formValues(749, true));
		expect(result.success).toBe(false);
		if (result.success) return;
		expect(result.error.issues.some((issue) => issue.message.includes("751 phrases (Simple=749, Medium=1, Complex=1)"))).toBe(true);
	});

	test("does not count blanks and same-tier duplicates twice", () => {
		const values = formValues(748, true);
		values.keywords.simple_keywords.push(" SIMPLE-0 ", "");
		expect(countCanonicalSemanticPhrases(values.keywords).total).toBe(750);
		expect(analyzerConfigSchema.safeParse(values).success).toBe(true);
	});

	test("does not cap a form that will omit the semantic block", () => {
		expect(analyzerConfigSchema.safeParse(formValues(750, false)).success).toBe(true);
	});
});
describe("llm classifier", () => {
	const keywords = { simple_keywords: ["a"], medium_keywords: ["b"], complex_keywords: ["c"] };

	test("needs its model and names the classifier in the error", () => {
		const parsed = analyzerConfigSchema.safeParse({ ...DEFAULT_FORM_VALUES, classifier: "llm", keywords });
		expect(parsed.success).toBe(false);
		const paths = parsed.success ? [] : parsed.error.issues.map((issue) => issue.path.join("."));
		expect(paths).toEqual(expect.arrayContaining(["llm.provider", "llm.model"]));
	});

	test("saves with its model and needs no semantic block", () => {
		const values = {
			...DEFAULT_FORM_VALUES,
			classifier: "llm" as const,
			keywords,
			session: { enabled: true },
			llm: { ...DEFAULT_FORM_VALUES.llm, provider: "openai", model: "gpt-4o-mini" },
		};
		expect(analyzerConfigSchema.safeParse(values).success).toBe(true);
		const payload = toAnalyzerPayload(values);
		expect(payload.classifier).toBe("llm");
		expect(payload.llm).toMatchObject({ provider: "openai", model: "gpt-4o-mini" });
		expect(payload.semantic).toBeUndefined();
	});
});
describe("complexity config payload", () => {
	test("never sends a suggestions block, even when the saved config carries one", () => {
		const saved = {
			classifier: "semantic",
			keywords: { simple_keywords: ["simple"], medium_keywords: ["medium"], complex_keywords: ["complex"] },
			semantic: { provider: "openai", embedding_model: "text-embedding-3-small" },
			suggestions: { enabled: true },
		} as AnalyzerConfig;
		expect(toAnalyzerPayload(toFormValues(saved), saved)).not.toHaveProperty("suggestions");
	});
});

describe("a model router's classifier form", () => {
	const keywords = { simple_keywords: ["hi"], medium_keywords: ["summarize this"], complex_keywords: ["prove this"] };
	const base = { ...DEFAULT_FORM_VALUES, keywords };
	const embedding = { ...base.semantic, provider: "openai", embedding_model: "text-embedding-3-small" };
	const llmModel = { ...base.llm, provider: "openai", model: "gpt-4o-mini" };
	// The fields a submit of these values marks invalid.
	const invalid = (values: unknown) => {
		const parsed = analyzerConfigSchema.safeParse(values);
		return parsed.success ? [] : [...new Set(parsed.error.issues.map((issue) => issue.path.join(".")))].sort();
	};

	test("saves with phrases alone: a classifier not set up yet is not an error", () => {
		expect(invalid(base)).toEqual([]);
	});

	test("needs at least one phrase in each tier, and names the tier left empty", () => {
		expect(invalid({ ...base, keywords: { ...keywords, simple_keywords: [] } })).toEqual(["keywords.simple_keywords"]);
		expect(invalid({ ...base, keywords: { simple_keywords: [], medium_keywords: [], complex_keywords: [] } })).toEqual([
			"keywords.complex_keywords",
			"keywords.medium_keywords",
			"keywords.simple_keywords",
		]);
	});

	test("refuses the same phrase in two tiers, on the tier that repeats it, whatever its case or spacing", () => {
		expect(invalid({ ...base, keywords: { ...keywords, complex_keywords: ["prove this", " HI "] } })).toEqual([
			"keywords.complex_keywords",
		]);
		// Repeated inside one tier, the gateway keeps one; that is not an error.
		expect(invalid({ ...base, keywords: { ...keywords, simple_keywords: ["hi", "Hi "] } })).toEqual([]);
	});

	test("holds a phrase to the length the gateway accepts", () => {
		const phrase = (length: number) => ({ ...base, keywords: { ...keywords, medium_keywords: ["m".repeat(length)] } });
		expect(invalid(phrase(MAX_SEMANTIC_PHRASE_CHARACTERS))).toEqual([]);
		expect(invalid(phrase(MAX_SEMANTIC_PHRASE_CHARACTERS + 1))).toEqual(["keywords.medium_keywords"]);
	});

	test("an embedding provider and model are picked together or not at all", () => {
		expect(invalid({ ...base, semantic: { ...base.semantic, provider: "openai" } })).toEqual(["semantic.embedding_model"]);
		expect(invalid({ ...base, semantic: { ...base.semantic, embedding_model: "text-embedding-3-small" } })).toEqual(["semantic.provider"]);
		expect(invalid({ ...base, semantic: { ...base.semantic, provider: "openai", embedding_model: "   " } })).toEqual([
			"semantic.embedding_model",
		]);
		expect(invalid({ ...base, semantic: embedding })).toEqual([]);
	});

	test("session routing on the semantic classifier waits for its embedding model", () => {
		expect(invalid({ ...base, session: { enabled: true } })).toEqual(["session.enabled"]);
		expect(invalid({ ...base, session: { enabled: true }, semantic: embedding })).toEqual([]);
	});

	test("the similarity floor runs from 0 up to, but not including, 1", () => {
		const floor = (min_similarity: number) => invalid({ ...base, semantic: { ...embedding, min_similarity } });
		expect(floor(0)).toEqual([]);
		expect(floor(0.99)).toEqual([]);
		expect(floor(1)).toEqual(["semantic.min_similarity"]);
		expect(floor(-0.01)).toEqual(["semantic.min_similarity"]);
		// An emptied number field.
		expect(floor(Number.NaN)).toEqual(["semantic.min_similarity"]);
	});

	test("the embedding message history is a whole number within the gateway's range", () => {
		const history = (message_history_count: number) => invalid({ ...base, semantic: { ...embedding, message_history_count } });
		expect(history(1)).toEqual([]);
		expect(history(MAX_SEMANTIC_MESSAGE_HISTORY)).toEqual([]);
		expect(history(0)).toEqual(["semantic.message_history_count"]);
		expect(history(MAX_SEMANTIC_MESSAGE_HISTORY + 1)).toEqual(["semantic.message_history_count"]);
		expect(history(1.5)).toEqual(["semantic.message_history_count"]);
		expect(history(Number.NaN)).toEqual(["semantic.message_history_count"]);
	});

	test("the embedding timeout is a positive duration the gateway can hold", () => {
		const timeout = (value: string) => invalid({ ...base, semantic: { ...embedding, timeout: value } });
		expect(timeout("1ms")).toEqual([]);
		expect(timeout("0.5ms")).toEqual([]);
		expect(timeout(`${MAX_SEMANTIC_TIMEOUT_MS}ms`)).toEqual([]);
		expect(timeout("")).toEqual(["semantic.timeout"]);
		expect(timeout("0ms")).toEqual(["semantic.timeout"]);
		expect(timeout("-5ms")).toEqual(["semantic.timeout"]);
		expect(timeout("250")).toEqual(["semantic.timeout"]);
		expect(timeout("soon")).toEqual(["semantic.timeout"]);
		expect(timeout(`${MAX_SEMANTIC_TIMEOUT_MS + 1000}ms`)).toEqual(["semantic.timeout"]);
	});

	test("an llm fallback for the semantic classifier needs its provider and model", () => {
		const withFallback = { ...base, semantic: { ...embedding, fallback: "llm" as const } };
		expect(invalid(withFallback)).toEqual(["llm.model", "llm.provider"]);
		expect(invalid({ ...withFallback, llm: { ...base.llm, provider: "openai" } })).toEqual(["llm.model"]);
		expect(invalid({ ...withFallback, llm: llmModel })).toEqual([]);
	});

	test("an llm left half picked does not block the save while the llm is not in use", () => {
		// Picking the llm's provider clears its model, and the llm's fields are
		// only on screen while it is the classifier or the semantic fallback. Once
		// another classifier is chosen, an error on them has nowhere to show, and
		// the half-picked block is not sent anyway: toAnalyzerPayload drops it.
		const halfPicked = { ...base.llm, provider: "openai" };
		expect.soft(invalid({ ...base, classifier: "decision", llm: halfPicked }), "the decision model is the classifier").toEqual([]);
		expect
			.soft(invalid({ ...base, semantic: { ...embedding, fallback: "none" }, llm: halfPicked }), "semantic without a fallback")
			.toEqual([]);
	});

	test("the llm classifier's history, timeout and prompt stay within the gateway's bounds", () => {
		const llm = (changes: Partial<typeof llmModel>) => invalid({ ...base, classifier: "llm", llm: { ...llmModel, ...changes } });
		expect(llm({})).toEqual([]);
		expect(llm({ message_history_count: MAX_LLM_MESSAGE_HISTORY })).toEqual([]);
		expect(llm({ message_history_count: MAX_LLM_MESSAGE_HISTORY + 1 })).toEqual(["llm.message_history_count"]);
		expect(llm({ message_history_count: 0 })).toEqual(["llm.message_history_count"]);
		expect(llm({ message_history_count: 2.5 })).toEqual(["llm.message_history_count"]);
		expect(llm({ timeout: "0ms" })).toEqual(["llm.timeout"]);
		expect(llm({ timeout: "" })).toEqual(["llm.timeout"]);
		expect(llm({ prompt: "" }), "an empty prompt means the gateway's own").toEqual([]);
		expect(llm({ prompt: "p".repeat(MAX_LLM_PROMPT_CHARACTERS) })).toEqual([]);
		expect(llm({ prompt: "p".repeat(MAX_LLM_PROMPT_CHARACTERS + 1) })).toEqual(["llm.prompt"]);
	});

	test("the decision model accepts the ends of its history and confidence ranges", () => {
		const decision = (changes: Partial<typeof base.decision>) =>
			invalid({ ...base, classifier: "decision", decision: { ...base.decision, ...changes } });
		expect(decision({})).toEqual([]);
		expect(decision({ previous_message_count: 0 })).toEqual([]);
		expect(decision({ previous_message_count: MAX_DECISION_PREVIOUS_MESSAGE_COUNT })).toEqual([]);
		expect(decision({ min_confidence: 0 })).toEqual([]);
		expect(decision({ min_confidence: 1 })).toEqual([]);
		expect(decision({ previous_message_count: MAX_DECISION_PREVIOUS_MESSAGE_COUNT + 1, min_confidence: 1.01 })).toEqual([
			"decision.min_confidence",
			"decision.previous_message_count",
		]);
	});

	test("each classifier asks for its own model, and an unknown classifier is refused", () => {
		expect(invalid({ ...base, classifier: "decision" })).toEqual([]);
		expect(invalid({ ...base, classifier: "llm" })).toEqual(["llm.model", "llm.provider"]);
		expect(invalid({ ...base, classifier: "llm", llm: llmModel })).toEqual([]);
		expect(invalid({ ...base, classifier: "telepathy" })).toEqual(["classifier"]);
	});
});

describe("what a model router's classifier save sends", () => {
	const keywords = { simple_keywords: ["hi"], medium_keywords: ["summarize this"], complex_keywords: ["prove this"] };
	// What GET /routing/model-routers/defaults hands the creation wizard.
	const builtIn: AnalyzerConfig = { classifier: "semantic", keywords };
	// A router as the gateway returns it: identity, classifier, models and routing together.
	const savedRouter: ModelRouter = {
		id: "support-desk",
		name: "Support",
		description: "Customer tickets",
		classifier: "semantic",
		keywords,
		semantic: { provider: "openai", embedding_model: "text-embedding-3-small", fallback: "llm" },
		llm: { provider: "openai", model: "gpt-4o-mini" },
		targets: [{ tier: "SIMPLE", provider: "openai", model: "gpt-4o-mini", weight: 1 }],
		routing: { enabled: true, scope: "team", scope_id: "team-1", cel_expression: "model == 'gpt-4o'", priority: 3 },
	};

	test("a new router's body is its name, description and classifier: no id, no models, no routing", () => {
		// The wizard saves nothing until its last step, then sends the classifier
		// draft with the name and description; models and routing are set on the
		// router's own page afterwards.
		const payload = toAnalyzerPayload(toFormValues(builtIn), undefined);
		expect(Object.keys(payload).sort()).toEqual(["classifier", "keywords"]);
		const body = { ...payload, name: "Support", description: "" };
		expect(Object.keys(body).sort()).toEqual(["classifier", "description", "keywords", "name"]);
	});

	test("a new router carries the classifier that was set up in the wizard, and only that one", () => {
		const values = {
			...toFormValues(builtIn),
			classifier: "llm" as const,
			llm: { ...DEFAULT_FORM_VALUES.llm, provider: "openai", model: "gpt-4o-mini" },
		};
		const payload = toAnalyzerPayload(values, undefined);
		expect(Object.keys(payload).sort()).toEqual(["classifier", "keywords", "llm"]);
		expect(payload.llm).toMatchObject({ provider: "openai", model: "gpt-4o-mini" });
	});

	test("a new router has nothing saved to fall back on, so a classifier left blank is left out", () => {
		const payload = toAnalyzerPayload({ ...toFormValues(builtIn), classifier: "decision" as const }, undefined);
		expect(payload).not.toHaveProperty("semantic");
		expect(payload).not.toHaveProperty("llm");
		expect(payload).not.toHaveProperty("suggestions");
		expect(payload).not.toHaveProperty("session");
		expect(payload.decision).toMatchObject(DEFAULT_MODEL);
	});

	test("the form never holds a saved router's name, models or routing", () => {
		expect(Object.keys(toFormValues(savedRouter)).sort()).toEqual([
			"classifier",
			"decision",
			"keywords",
			"llm",
			// The candidate classifiers' blocks (system_one, multi_factor, escalate).
			"selector",
			"semantic",
			"session",
			// The signal a "signal" classifier reads is classifier configuration.
			"signal",
		]);
	});

	test("a classifier save does not write back the router's name, models or routing", () => {
		// Each is saved on its own endpoint; a rename, a models save or the on/off
		// switch made since this page loaded must not be undone by this one.
		const payload = toAnalyzerPayload(toFormValues(savedRouter), savedRouter);
		for (const field of ["id", "name", "description", "targets", "routing"]) {
			expect(payload, field).not.toHaveProperty(field);
		}
		expect(payload.semantic).toMatchObject({ provider: "openai", embedding_model: "text-embedding-3-small", fallback: "llm" });
		expect(payload.llm).toMatchObject({ provider: "openai", model: "gpt-4o-mini" });
	});

	test("a save from the page keeps the stored embedding and llm setup the form holds blank", () => {
		// The endpoint replaces the whole classifier config, so a block the form
		// could not fill must go back as it is stored, not be dropped.
		const values = { ...toFormValues(savedRouter), semantic: DEFAULT_FORM_VALUES.semantic, llm: DEFAULT_FORM_VALUES.llm };
		const payload = toAnalyzerPayload(values, savedRouter);
		expect(payload.semantic).toEqual(savedRouter.semantic);
		expect(payload.llm).toEqual(savedRouter.llm);
	});

	test("an llm block left half picked is not sent: the stored one is kept, and a new router sends none", () => {
		const values = { ...toFormValues(savedRouter), llm: { ...DEFAULT_FORM_VALUES.llm, provider: "anthropic" } };
		expect(toAnalyzerPayload(values, savedRouter).llm).toEqual(savedRouter.llm);
		expect(toAnalyzerPayload(values, undefined)).not.toHaveProperty("llm");
	});

	test("changing the classifier of a saved router keeps its other classifiers' settings for a switch back", () => {
		const values = { ...toFormValues(savedRouter), classifier: "decision" as const };
		const payload = toAnalyzerPayload(values, savedRouter);
		expect(payload.classifier).toBe("decision");
		expect(payload.semantic).toMatchObject({ provider: "openai", embedding_model: "text-embedding-3-small" });
		expect(payload.llm).toMatchObject({ provider: "openai", model: "gpt-4o-mini" });
		expect(payload.decision).toMatchObject(DEFAULT_MODEL);
	});

	test("session routing is sent only while it is on", () => {
		const values = toFormValues(savedRouter);
		expect(toAnalyzerPayload(values, savedRouter)).not.toHaveProperty("session");
		expect(toAnalyzerPayload({ ...values, session: { enabled: true } }, savedRouter).session).toEqual({ enabled: true });
	});
});

describe("signal classifier", () => {
	const keywords = { simple_keywords: ["a"], medium_keywords: ["b"], complex_keywords: ["c"] };

	test("needs a signal, and sends it without a session block", () => {
		const values = { ...DEFAULT_FORM_VALUES, keywords, classifier: "signal" as const, session: { enabled: true } };
		expect(analyzerConfigSchema.safeParse(values).success).toBe(false);
		const parsed = analyzerConfigSchema.safeParse({ ...values, signal: "domain" });
		expect(parsed.success).toBe(true);
		if (!parsed.success) return;
		const payload = toAnalyzerPayload(parsed.data);
		expect(payload.classifier).toBe("signal");
		expect(payload.signal).toBe("domain");
		expect(payload.session).toBeUndefined();
	});

	test("reads back from a saved router and counts as configured", () => {
		const saved = { keywords, classifier: "signal" as const, signal: "domain" };
		expect(toFormValues(saved).classifier).toBe("signal");
		expect(toFormValues(saved).signal).toBe("domain");
		expect(isRouterConfigured(saved)).toBe(true);
		expect(isRouterConfigured({ ...saved, signal: "" })).toBe(false);
	});

	test("other classifiers do not send the signal", () => {
		const parsed = analyzerConfigSchema.safeParse({ ...DEFAULT_FORM_VALUES, keywords, classifier: "decision", signal: "domain" });
		expect(parsed.success).toBe(true);
		if (parsed.success) expect(toAnalyzerPayload(parsed.data).signal).toBeUndefined();
	});
});
