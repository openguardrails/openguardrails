// Pure helpers for the Enterprise cluster views: badge colours, grouping, version mix, durations.
import type { ClusterHealth, ClusterNode, ClusterNodeState } from "@/lib/types/cluster";

export type BadgeVariant = "success" | "warning" | "destructive" | "secondary" | "outline";

/** HEALTHY green, DEGRADED amber, NOT_HEALTHY red, STANDALONE muted. */
export function healthBadgeVariant(health: ClusterHealth | string | undefined): BadgeVariant {
	switch (health) {
		case "HEALTHY":
			return "success";
		case "DEGRADED":
			return "warning";
		case "NOT_HEALTHY":
			return "destructive";
		default:
			return "secondary";
	}
}

/** alive green, suspect amber, dead red, joining and left muted. */
export function nodeStateVariant(state: ClusterNodeState | string | undefined): BadgeVariant {
	switch (state) {
		case "alive":
			return "success";
		case "suspect":
			return "warning";
		case "dead":
			return "destructive";
		default:
			return "secondary";
	}
}

const STATE_ORDER: Record<string, number> = { alive: 0, joining: 1, suspect: 2, dead: 3, left: 4 };

/**
 * Nodes grouped by region (regions sorted by name, blank region last), each group with
 * this node first, then the leader, then by state and node id.
 */
export function groupNodesByRegion(nodes: ClusterNode[]): Array<{ region: string; nodes: ClusterNode[] }> {
	const groups = new Map<string, ClusterNode[]>();
	for (const node of nodes) {
		const region = node.region ?? "";
		const list = groups.get(region);
		if (list) list.push(node);
		else groups.set(region, [node]);
	}
	const rank = (n: ClusterNode) => (n.is_self ? 0 : n.is_leader ? 1 : n.is_regional_leader ? 2 : 3);
	return [...groups.entries()]
		.sort(([a], [b]) => (a === "" ? 1 : b === "" ? -1 : a.localeCompare(b)))
		.map(([region, list]) => ({
			region,
			nodes: [...list].sort(
				(a, b) =>
					rank(a) - rank(b) ||
					(STATE_ORDER[a.state] ?? 9) - (STATE_ORDER[b.state] ?? 9) ||
					a.node_id.localeCompare(b.node_id),
			),
		}));
}

/** Distinct versions reported by members that are still in the cluster (left nodes do not count). */
export function distinctVersions(nodes: ClusterNode[]): string[] {
	const versions = new Set<string>();
	for (const node of nodes) {
		if (node.state === "left" || !node.version) continue;
		versions.add(node.version);
	}
	return [...versions].sort();
}

/** Whether the members run more than one version (a rolling upgrade, or one that stalled). */
export function hasMixedVersions(nodes: ClusterNode[]): boolean {
	return distinctVersions(nodes).length > 1;
}

/** A compact duration: "45s", "12m", "3h 5m", "2d 4h". Negative or missing values give "". */
export function formatDuration(seconds: number | null | undefined): string {
	if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return "";
	const s = Math.floor(seconds);
	if (s < 60) return `${s}s`;
	const m = Math.floor(s / 60);
	if (m < 60) return `${m}m`;
	const h = Math.floor(m / 60);
	if (h < 24) return m % 60 ? `${h}h ${m % 60}m` : `${h}h`;
	const d = Math.floor(h / 24);
	return h % 24 ? `${d}d ${h % 24}h` : `${d}d`;
}

/** Seconds from an ISO time to `now` (ms), or null when the time is missing or unparseable. */
export function secondsSince(iso: string | null | undefined, now: number = Date.now()): number | null {
	if (!iso) return null;
	const at = Date.parse(iso);
	if (Number.isNaN(at)) return null;
	return Math.max(0, (now - at) / 1000);
}

/** RTT in milliseconds, one decimal below 10 ms. Missing gives "". */
export function formatRtt(rtt: number | null | undefined): string {
	if (rtt == null || !Number.isFinite(rtt)) return "";
	return rtt < 10 ? `${rtt.toFixed(1)} ms` : `${Math.round(rtt)} ms`;
}

/** A minimal config.json block that turns clustering on, shown on the standalone and settings views. */
export const SAMPLE_CLUSTER_CONFIG = `{
  "cluster_config": {
    "enabled": true,
    "node_id": "ogr-1",
    "region": "us-west",
    "secret": "env.OGR_CLUSTER_SECRET",
    "peers": ["10.0.0.12:10101", "10.0.0.13:10101"],
    "gossip": { "port": 10101 }
  }
}`;
