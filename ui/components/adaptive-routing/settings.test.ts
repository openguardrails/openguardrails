import { describe, expect, it } from "vitest";
import type { AdaptiveRoutingConfig } from "@/lib/types/adaptiveRouting";
import { validConfig } from "./utils";

const base: AdaptiveRoutingConfig = {
	direction_selection_enabled: true,
	route_selection_enabled: true,
	append_fallbacks_to_pinned: false,
	reroute_failed_directions: false,
	reroute_target: "pool",
	prune_failed_fallbacks: false,
	history_enabled: true,
	history_retention_days: 7,
	snapshot_persist_interval_seconds: 300,
};

describe("adaptive routing settings", () => {
	it("accepts whole numbers in range only", () => {
		expect(validConfig(base)).toBe(true);
		expect(validConfig({ ...base, history_retention_days: 0 })).toBe(false);
		expect(validConfig({ ...base, history_retention_days: 31 })).toBe(false);
		expect(validConfig({ ...base, snapshot_persist_interval_seconds: 4 })).toBe(false);
		expect(validConfig({ ...base, snapshot_persist_interval_seconds: Number.NaN })).toBe(false);
		expect(validConfig({ ...base, history_retention_days: 1.5 })).toBe(false);
	});
});
