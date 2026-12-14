import { describe, expect, it } from "vitest";
import { albFields, formatDuration, parseExcluded, percent, stateDotClass, windowsWithin, worstState } from "./utils";

describe("adaptive routing utils", () => {
	it("picks the worst state", () => {
		expect(worstState(["healthy", "recovering", null])).toBe("recovering");
		expect(worstState(["degraded", "failed", "healthy"])).toBe("failed");
		expect(worstState([null, null])).toBeNull();
	});

	it("colours no data as a dashed dot", () => {
		expect(stateDotClass(null)).toContain("border-dashed");
		expect(stateDotClass("failed")).toBe("bg-red-500");
	});

	it("caps the windows to the retention", () => {
		expect(windowsWithin(7).map((w) => w.id)).toEqual(["1h", "6h", "24h", "7d"]);
		expect(windowsWithin(1).map((w) => w.id)).toEqual(["1h", "6h", "24h"]);
		expect(windowsWithin(undefined).map((w) => w.id)).toContain("30d");
	});

	it("formats durations and shares", () => {
		expect(formatDuration(45_000)).toBe("45s");
		expect(formatDuration(3 * 3_600_000 + 5 * 60_000)).toBe("3h 5m");
		expect(formatDuration(2 * 86_400_000)).toBe("2d");
		expect(formatDuration(null)).toBe("—");
		expect(percent(1, 3)).toBe("33.3%");
		expect(percent(1, 0)).toBe("0%");
	});

	it("reads the ogr_alb_ log metadata", () => {
		expect(albFields({ env: "prod" })).toBeNull();
		const f = albFields({
			ogr_alb_decision: "pinned_rerouted",
			ogr_alb_rerouted: "true",
			ogr_alb_excluded_providers: "openai:failed, azure:degraded",
			ogr_alb_excluded_keys: "prod-key-2:held rate_limit",
		});
		expect(f?.decision).toBe("pinned_rerouted");
		expect(f?.rerouted).toBe(true);
		expect(f?.fallbackAdded).toBe(false);
		expect(f?.excludedProviders).toEqual([
			{ name: "openai", why: "failed" },
			{ name: "azure", why: "degraded" },
		]);
		expect(f?.excludedKeys[0]).toEqual({ name: "prod-key-2", why: "held rate_limit" });
		expect(parseExcluded("")).toEqual([]);
	});
});
