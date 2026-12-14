// Adaptive routing: settings, live state, held keys, dashboard history
// and incidents, as served under /api/adaptive-routing. Times are unix milliseconds.

export type DirectionState = "healthy" | "degraded" | "failed";
export type RouteState = "healthy" | "degraded" | "failed" | "recovering" | "unknown";
export type FailureClass =
	| "credential"
	| "quota"
	| "model_access"
	| "model_gone"
	| "region_blocked"
	| "rate_limit"
	| "transient"
	| "timeout"
	| "caller_fault"
	| "cancelled"
	| "unknown";

export const FAILURE_CLASSES: FailureClass[] = [
	"credential",
	"quota",
	"model_access",
	"model_gone",
	"region_blocked",
	"rate_limit",
	"transient",
	"timeout",
	"caller_fault",
	"cancelled",
	"unknown",
];

export type RerouteTarget = "pool" | "fallbacks";

export interface AdaptiveRoutingConfig {
	direction_selection_enabled: boolean;
	route_selection_enabled: boolean;
	append_fallbacks_to_pinned: boolean;
	reroute_failed_directions: boolean;
	reroute_target: RerouteTarget;
	prune_failed_fallbacks: boolean;
	history_enabled: boolean;
	history_retention_days: number;
	snapshot_persist_interval_seconds: number;
}

export interface HoldView {
	provider: string;
	key_id: string;
	key_name: string;
	/** null: the hold covers every model of the key. */
	model: string | null;
	reason: FailureClass;
	message: string;
	since: number;
	/** When the key is due for its next check. */
	until: number;
	checks: number;
	rung: number;
	wait_ms: number;
	probing: boolean;
	/** The wait came from the provider (retry hint). */
	provider_hint: boolean;
	from_peer: boolean;
}

export interface StateKey {
	key_id: string;
	key_name: string;
	state: RouteState;
	score: number;
	share: number;
	held: HoldView | null;
	requests: number;
	errors: number;
	latency_ms: number | null;
}

export interface StateProvider {
	provider: string;
	model: string;
	state: DirectionState;
	score: number;
	held_keys: number;
	keys: StateKey[];
}

export interface AdaptiveRoutingState {
	node: { id: string; region: string | null };
	generated_at: number;
	providers: StateProvider[];
	holds: HoldView[];
}

export interface ReleaseRequest {
	provider?: string;
	key_id?: string;
	model?: string;
}

export interface TimelineBucket {
	t: number;
	/** null: no data (no node was recording). */
	state: RouteState | DirectionState | null;
	held: null | "held" | "rate_limit";
	/** Share of the stretch with samples, 0..1. */
	coverage: number;
	score: number | null;
}

export interface TimelineKeyRow {
	key_id: string;
	key_name: string;
	state: RouteState;
	held: HoldView | null;
	buckets: TimelineBucket[];
}

export interface TimelineRow {
	provider: string;
	model: string;
	state: DirectionState;
	held_keys: number;
	buckets: TimelineBucket[];
	keys: TimelineKeyRow[];
}

export type IncidentStatus = "needs_attention" | "mitigated" | "recovering" | "resolved" | "waiting_for_traffic" | "no_longer_observed";
export type IncidentScope = "provider_model" | "key_model" | "key";

export const INCIDENT_STATUSES: IncidentStatus[] = [
	"needs_attention",
	"mitigated",
	"recovering",
	"resolved",
	"waiting_for_traffic",
	"no_longer_observed",
];

export interface IncidentRef {
	id: string;
	opened_at: number;
	ended_at: number | null;
	status: IncidentStatus;
	scope: IncidentScope;
	provider: string;
	model: string | null;
	key_id: string | null;
	key_name: string | null;
}

export interface DashboardFigures {
	incidents: number;
	needs_attention: number;
	requests_total: number;
	requests_saved: number;
	requests_failed: number;
	kept_on_failing: number;
	failed_by_class: Partial<Record<FailureClass, number>>;
	chosen_by_adaptive: number;
	provider_decisions: Record<string, number>;
	key_decisions: Record<string, number>;
}

export interface DashboardResponse {
	from: number;
	to: number;
	bucket_ms: number;
	retention_days: number;
	history_enabled: boolean;
	figures: DashboardFigures;
	rows: TimelineRow[];
	incidents: IncidentRef[];
}

export interface DashboardParams {
	from: number;
	to: number;
	buckets?: number;
	provider?: string;
	model?: string;
	held_only?: boolean;
}

export interface ScorePoint {
	t: number;
	score: number;
	error_penalty: number;
	latency_penalty: number;
	load_penalty: number;
	recovery_boost: number;
	state: RouteState | DirectionState;
}

export interface ScoreParams {
	provider: string;
	model: string;
	key_id?: string;
	from: number;
	to: number;
}

export interface Incident extends IncidentRef {
	duration_ms: number;
	reason: FailureClass;
	cause: string;
	worst_state: RouteState | DirectionState;
	state_now: RouteState | DirectionState;
	actions: { held_key: boolean; moved_traffic_off: boolean; less_traffic: boolean; checks: number };
	attention: null | { why: string; what_to_do: string };
}

export type IncidentSort = "attention" | "newest" | "oldest" | "longest" | "shortest";

export interface IncidentsParams {
	from: number;
	to: number;
	status?: string;
	provider?: string;
	model?: string;
	reason?: string;
	scope?: string;
	q?: string;
	sort?: IncidentSort;
}

export interface IncidentsResponse {
	incidents: Incident[];
	total: number;
	window_total: number;
	figures: {
		needs_attention: number;
		median_time_to_resolve_ms: number | null;
		longest_ongoing: { id: string; duration_ms: number } | null;
	};
	facets: Partial<Record<"status" | "provider" | "model" | "reason" | "scope" | "worst_state", Record<string, number>>>;
}

export interface IncidentDetail extends Incident {
	message: string | null;
	hold: HoldView | null;
	figures: { requests_failed: number; requests_saved: number; kept_on_failing: number; failed_checks: number; refused_again: number };
	recent_changes: { at: number; kind: "key_edited" | "key_removed" | "provider_removed" | "settings_changed"; detail: string }[];
	nodes: { node: string; region: string | null; state: RouteState | DirectionState; from_peer: boolean }[];
	events: { at: number; kind: "state" | "held" | "check" | "released" | "recovered" | "status"; detail: string }[];
	what_would_help: { text: string; link: string | null }[];
	settings: AdaptiveRoutingConfig;
}
