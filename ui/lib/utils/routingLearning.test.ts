import { describe, expect, it } from "vitest";
import {
	canRecordOutcome,
	formatCount,
	formatMean,
	isLearningMode,
	parseLearningFeedback,
	parseLearningTrace,
	sortArms,
} from "./routingLearning";

describe("parseLearningTrace", () => {
	it("reads an object or its JSON text", () => {
		const trace = { subject: "rule:r1", mode: "observe", action: "observe", proposal: "openai/gpt-4o" };
		expect(parseLearningTrace({ ogr_learning: trace })).toEqual(trace);
		expect(parseLearningTrace({ ogr_learning: JSON.stringify(trace) })).toEqual(trace);
	});

	it("is null when absent or malformed", () => {
		expect(parseLearningTrace(undefined)).toBeNull();
		expect(parseLearningTrace({})).toBeNull();
		expect(parseLearningTrace({ ogr_learning: "{not json" })).toBeNull();
		expect(parseLearningTrace({ ogr_learning: [1, 2] })).toBeNull();
	});
});

describe("parseLearningFeedback", () => {
	it("reads the automatic outcome a turn gave", () => {
		const feedback = { log_id: "log-1", value: 0, source: "turn_relation", reason: "reask" };
		expect(parseLearningFeedback({ ogr_learning_feedback: feedback })).toEqual(feedback);
		expect(parseLearningFeedback({ ogr_learning: {} })).toBeNull();
	});
});

describe("canRecordOutcome", () => {
	it("needs a learning trace, a routing rule or a model router", () => {
		expect(canRecordOutcome({ metadata: { ogr_learning: { subject: "rule:a" } } })).toBe(true);
		expect(canRecordOutcome({ routing_rule_id: "r1" })).toBe(true);
		expect(canRecordOutcome({ routing_rule: { id: "r1" } })).toBe(true);
		expect(canRecordOutcome({ model_router_id: "mf" })).toBe(true);
		expect(canRecordOutcome({ metadata: {} })).toBe(false);
	});
});

describe("isLearningMode", () => {
	it("accepts the three modes only", () => {
		expect(["off", "observe", "enforce"].every(isLearningMode)).toBe(true);
		expect(isLearningMode("sometimes")).toBe(false);
		expect(isLearningMode(undefined)).toBe(false);
	});
});

describe("sortArms", () => {
	it("puts candidates first, best posterior first", () => {
		const arm = (route: string, posterior_mean: number, candidate = true) => ({
			route,
			candidate,
			posterior_mean,
			successes: 0,
			failures: 0,
			samples: 0,
		});
		const sorted = sortArms([arm("a/old", 0.9, false), arm("a/low", 0.3), arm("a/high", 0.7), arm("a/also-high", 0.7)]);
		expect(sorted.map((a) => a.route)).toEqual(["a/also-high", "a/high", "a/low", "a/old"]);
	});
});

describe("formatting", () => {
	it("formats counts and means", () => {
		expect(formatCount(3)).toBe("3");
		expect(formatCount(2.5)).toBe("2.5");
		expect(formatCount(1.2345)).toBe("1.23");
		expect(formatCount(undefined)).toBe("0");
		expect(formatMean(0.5)).toBe("50.0%");
		expect(formatMean(null)).toBe("-");
	});
});
