import { describe, expect, it } from "vitest";
import type { ClusterNode } from "@/lib/types/cluster";
import {
	distinctVersions,
	formatDuration,
	formatRtt,
	groupNodesByRegion,
	hasMixedVersions,
	healthBadgeVariant,
	nodeStateVariant,
	secondsSince,
} from "./clusterUtils";

function node(over: Partial<ClusterNode>): ClusterNode {
	return {
		node_id: "n",
		region: "us",
		address: "10.0.0.1:7946",
		state: "alive",
		version: "1.0.0",
		capabilities: [],
		started_at: "2026-12-01T00:00:00Z",
		last_seen: null,
		rtt_ms: null,
		is_self: false,
		is_leader: false,
		is_regional_leader: false,
		...over,
	};
}

describe("badge variants", () => {
	it("maps cluster health", () => {
		expect(healthBadgeVariant("HEALTHY")).toBe("success");
		expect(healthBadgeVariant("DEGRADED")).toBe("warning");
		expect(healthBadgeVariant("NOT_HEALTHY")).toBe("destructive");
		expect(healthBadgeVariant("STANDALONE")).toBe("secondary");
		expect(healthBadgeVariant(undefined)).toBe("secondary");
	});
	it("maps node state", () => {
		expect(nodeStateVariant("alive")).toBe("success");
		expect(nodeStateVariant("suspect")).toBe("warning");
		expect(nodeStateVariant("dead")).toBe("destructive");
		expect(nodeStateVariant("left")).toBe("secondary");
		expect(nodeStateVariant("joining")).toBe("secondary");
	});
});

describe("groupNodesByRegion", () => {
	it("sorts regions with blank last and puts self, then leader first", () => {
		const groups = groupNodesByRegion([
			node({ node_id: "c", region: "us" }),
			node({ node_id: "z", region: "" }),
			node({ node_id: "b", region: "us", is_leader: true }),
			node({ node_id: "d", region: "eu", state: "dead" }),
			node({ node_id: "a", region: "us", is_self: true }),
			node({ node_id: "e", region: "eu" }),
		]);
		expect(groups.map((g) => g.region)).toEqual(["eu", "us", ""]);
		expect(groups[0].nodes.map((n) => n.node_id)).toEqual(["e", "d"]);
		expect(groups[1].nodes.map((n) => n.node_id)).toEqual(["a", "b", "c"]);
	});
});

describe("version mix", () => {
	it("ignores left nodes and blank versions", () => {
		const nodes = [node({ version: "1.0.0" }), node({ version: "1.1.0", state: "left" }), node({ version: "" })];
		expect(distinctVersions(nodes)).toEqual(["1.0.0"]);
		expect(hasMixedVersions(nodes)).toBe(false);
	});
	it("flags two live versions", () => {
		expect(hasMixedVersions([node({ version: "1.0.0" }), node({ version: "1.1.0", state: "suspect" })])).toBe(true);
	});
});

describe("formatting", () => {
	it("formats durations", () => {
		expect(formatDuration(45)).toBe("45s");
		expect(formatDuration(600)).toBe("10m");
		expect(formatDuration(3 * 3600 + 5 * 60)).toBe("3h 5m");
		expect(formatDuration(7200)).toBe("2h");
		expect(formatDuration(2 * 86400 + 4 * 3600)).toBe("2d 4h");
		expect(formatDuration(-1)).toBe("");
		expect(formatDuration(null)).toBe("");
	});
	it("formats RTT", () => {
		expect(formatRtt(0.42)).toBe("0.4 ms");
		expect(formatRtt(12.6)).toBe("13 ms");
		expect(formatRtt(null)).toBe("");
	});
	it("measures time since", () => {
		const now = Date.parse("2026-12-03T00:01:00Z");
		expect(secondsSince("2026-12-03T00:00:00Z", now)).toBe(60);
		expect(secondsSince("not a date", now)).toBeNull();
		expect(secondsSince(null, now)).toBeNull();
	});
});
