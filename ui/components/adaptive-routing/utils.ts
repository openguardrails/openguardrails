// Pure helpers for the adaptive routing views: state colours, time windows and the
// `ogr_alb_*` request-log metadata. Kept free of React and store imports so tests can use them.
import type { AdaptiveRoutingConfig, DirectionState, RouteState, TimelineBucket } from "@/lib/types/adaptiveRouting";
import { useSyncExternalStore } from "react";

export type AnyState = RouteState | DirectionState;

/** Worst first: what a dot shows when a stretch held several states. */
export const STATE_SEVERITY: Record<AnyState, number> = { failed: 4, degraded: 3, recovering: 2, healthy: 1, unknown: 0 };

/** Background of a timeline dot or legend swatch for a state. */
export function stateDotClass(state: AnyState | null): string {
	switch (state) {
		case "healthy":
			return "bg-emerald-500";
		case "degraded":
			return "bg-amber-400";
		case "failed":
			return "bg-red-500";
		case "recovering":
			return "bg-blue-500";
		case "unknown":
			return "bg-zinc-300 dark:bg-zinc-600";
		default:
			return "border border-dashed border-zinc-400 bg-transparent";
	}
}

/** Badge colours for a state chip. */
export function stateBadgeClass(state: AnyState | null | undefined): string {
	switch (state) {
		case "healthy":
			return "border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-800 dark:bg-emerald-950/30 dark:text-emerald-400";
		case "degraded":
			return "border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-800 dark:bg-amber-950/30 dark:text-amber-400";
		case "failed":
			return "border-red-200 bg-red-50 text-red-700 dark:border-red-800 dark:bg-red-950/30 dark:text-red-400";
		case "recovering":
			return "border-blue-200 bg-blue-50 text-blue-700 dark:border-blue-800 dark:bg-blue-950/30 dark:text-blue-400";
		default:
			return "border-border bg-muted/50 text-muted-foreground";
	}
}

/** Hatching over a held dot: red for a refusal, amber for a rate limit. */
export function heldHatchStyle(held: TimelineBucket["held"]): { backgroundImage: string } | undefined {
	if (!held) return undefined;
	const colour = held === "rate_limit" ? "rgba(245,158,11,0.95)" : "rgba(220,38,38,0.95)";
	return { backgroundImage: `repeating-linear-gradient(45deg, ${colour} 0 2px, transparent 2px 4px)` };
}

/** The worst of several states (null for none). */
export function worstState(states: (AnyState | null)[]): AnyState | null {
	let worst: AnyState | null = null;
	for (const s of states) {
		if (s && (worst === null || STATE_SEVERITY[s] > STATE_SEVERITY[worst])) worst = s;
	}
	return worst;
}

export const WINDOWS = [
	{ id: "1h", ms: 3_600_000 },
	{ id: "6h", ms: 6 * 3_600_000 },
	{ id: "24h", ms: 24 * 3_600_000 },
	{ id: "7d", ms: 7 * 86_400_000 },
	{ id: "30d", ms: 30 * 86_400_000 },
] as const;
export type WindowId = (typeof WINDOWS)[number]["id"];

/** The windows the history retention can fill (the shortest always). */
export function windowsWithin(retentionDays: number | undefined): (typeof WINDOWS)[number][] {
	const limit = (retentionDays ?? 30) * 86_400_000;
	return WINDOWS.filter((w, i) => i === 0 || w.ms <= limit);
}

export function windowMs(id: WindowId): number {
	return WINDOWS.find((w) => w.id === id)?.ms ?? WINDOWS[0].ms;
}

/** A compact duration: 45s, 12m, 3h 5m, 2d 4h. */
export function formatDuration(ms: number | null | undefined): string {
	if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) return "—";
	const s = Math.round(ms / 1000);
	if (s < 60) return `${s}s`;
	const m = Math.floor(s / 60);
	if (m < 60) return `${m}m`;
	const h = Math.floor(m / 60);
	if (h < 24) return m % 60 ? `${h}h ${m % 60}m` : `${h}h`;
	const d = Math.floor(h / 24);
	return h % 24 ? `${d}d ${h % 24}h` : `${d}d`;
}

export function percent(part: number, whole: number): string {
	if (!whole) return "0%";
	return `${Math.round((part / whole) * 1000) / 10}%`;
}

// ------------------------------------------------------------ request logs

export const ALB_PREFIX = "ogr_alb_";

export interface AlbLogFields {
	decision?: string;
	keyDecision?: string;
	directionState?: string;
	routeState?: string;
	failureClass?: string;
	rerouted: boolean;
	rerouteTarget?: string;
	fallbackAdded: boolean;
	requestedProvider?: string;
	requestedModel?: string;
	excludedProviders: { name: string; why: string }[];
	excludedKeys: { name: string; why: string }[];
	region?: string;
}

/** Splits "openai:failed,azure:degraded" into names and reasons. */
export function parseExcluded(value: unknown): { name: string; why: string }[] {
	if (typeof value !== "string" || !value.trim()) return [];
	return value
		.split(",")
		.map((part) => part.trim())
		.filter(Boolean)
		.map((part) => {
			const i = part.indexOf(":");
			return i < 0 ? { name: part, why: "" } : { name: part.slice(0, i), why: part.slice(i + 1) };
		});
}

/** The adaptive routing fields of a log's metadata, or null when it has none. */
export function albFields(metadata: Record<string, unknown> | null | undefined): AlbLogFields | null {
	if (!metadata || !Object.keys(metadata).some((k) => k.startsWith(ALB_PREFIX))) return null;
	const str = (k: string) => {
		const v = metadata[ALB_PREFIX + k];
		return typeof v === "string" && v ? v : v === undefined || v === null ? undefined : String(v);
	};
	return {
		decision: str("decision"),
		keyDecision: str("key_decision"),
		directionState: str("direction_state"),
		routeState: str("route_state"),
		failureClass: str("failure_class"),
		rerouted: str("rerouted") === "true",
		rerouteTarget: str("reroute_target"),
		fallbackAdded: str("fallback_added") === "true",
		requestedProvider: str("requested_provider"),
		requestedModel: str("requested_model"),
		excludedProviders: parseExcluded(metadata[ALB_PREFIX + "excluded_providers"]),
		excludedKeys: parseExcluded(metadata[ALB_PREFIX + "excluded_keys"]),
		region: str("region"),
	};
}

// ------------------------------------------------- view shared by both pages

/** Window, Live and filters shared by the dashboard and the incidents page, so moving between them keeps the view. */
export interface SharedView {
	window: WindowId;
	live: boolean;
	provider: string;
	model: string;
	heldOnly: boolean;
}

let shared: SharedView = { window: "24h", live: false, provider: "", model: "", heldOnly: false };
const listeners = new Set<() => void>();

export function setSharedView(patch: Partial<SharedView>): void {
	shared = { ...shared, ...patch };
	for (const l of listeners) l();
}

export function useSharedView(): SharedView {
	return useSyncExternalStore(
		(l) => {
			listeners.add(l);
			return () => listeners.delete(l);
		},
		() => shared,
		() => shared,
	);
}

// ---------------------------------------------------------------- settings

export const RANGES = {
	history_retention_days: [1, 30],
	snapshot_persist_interval_seconds: [5, 86400],
} as const;

/** Whether a draft can be saved: every number is a whole number in range. */
export function validConfig(c: AdaptiveRoutingConfig): boolean {
	return (Object.keys(RANGES) as (keyof typeof RANGES)[]).every((k) => {
		const v = c[k];
		return Number.isInteger(v) && v >= RANGES[k][0] && v <= RANGES[k][1];
	});
}
