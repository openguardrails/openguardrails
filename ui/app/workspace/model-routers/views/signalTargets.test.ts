import type { AnalyzerConfig } from "@/lib/types/complexityRouter";
import type { Signal } from "@/lib/types/signals";
import { describe, expect, test } from "vitest";
import { newRouterDefaults } from "./newRouterDefaults";
import { signalTargetGroups } from "./signalTargets";
import { toTierTargetForms, toTierTargetPayload, validateTierTargets } from "./tierTargetsEditor";
import type { TFunction } from "i18next";

const t = ((key: string) => key) as unknown as TFunction<"models">;

const domain: Signal = {
	name: "domain",
	question: {
		type: "choice",
		instructions: "Which domain?",
		choices: [{ key: "code", description: "Code" }, { key: "math" }],
	},
};

describe("signal router targets", () => {
	test("saved targets keyed by choice key load and save as keys", () => {
		const forms = toTierTargetForms([{ key: "code", provider: "anthropic", model: "claude-sonnet", weight: 1 }]);
		expect(forms[0].tier).toBe("code");
		expect(JSON.parse(JSON.stringify(toTierTargetPayload(forms, true)))).toEqual([
			{ key: "code", provider: "anthropic", model: "claude-sonnet", weight: 1, fallbacks: [] },
		]);
		expect(toTierTargetPayload(forms)[0]).toHaveProperty("tier", "code");
	});

	test("one group per choice key, then keys the signal no longer offers", () => {
		const saved = toTierTargetForms([
			{ key: "math", model: "m", weight: 1 },
			{ key: "legal", model: "l", weight: 1 },
		]);
		expect(signalTargetGroups(domain, saved, "stale").map((group) => [group.value, group.description, group.testKey])).toEqual([
			["code", "Code", "key-code"],
			["math", undefined, "key-math"],
			["legal", "stale", "key-legal"],
		]);
		expect(signalTargetGroups(undefined, [], "stale")).toEqual([]);
	});

	test("weights are checked per key", () => {
		const forms = toTierTargetForms([
			{ key: "code", model: "a", weight: 0.5 },
			{ key: "math", model: "b", weight: 1 },
		]);
		expect(validateTierTargets(forms, t, ["code", "math"])).toEqual({ code: "routing.modelRouters.models.weightsMustSum" });
	});
});

describe("newRouterDefaults", () => {
	const config: AnalyzerConfig = {
		keywords: { simple_keywords: ["a"], medium_keywords: ["b"], complex_keywords: ["c"] },
		classifier: "semantic",
		decision: { provider: "typesafe", model: "jev-latest", previous_message_count: 2, timeout: "1500ms" },
	};

	test("starts on the decision classifier with the System-1 model", () => {
		const result = newRouterDefaults(config, "ngila/ngila-judge");
		expect(result.classifier).toBe("decision");
		expect(result.decision).toEqual({ provider: "ngila", model: "ngila-judge", previous_message_count: 2, timeout: "5000ms" });
		expect(result.keywords).toBe(config.keywords);
	});

	test("keeps a timeout that was set on purpose", () => {
		const result = newRouterDefaults({ ...config, decision: { ...config.decision!, timeout: "3s" } }, "vllm/judge");
		expect(result.decision?.timeout).toBe("3s");
		expect(result.decision?.provider).toBe("vllm");
	});

	test("a malformed model keeps the gateway's decision block", () => {
		expect(newRouterDefaults(config, "nonsense").decision).toEqual(config.decision);
	});
});
