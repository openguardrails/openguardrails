// Clustering: the shapes /api/cluster/* answer with.

export type ClusterHealth = "HEALTHY" | "DEGRADED" | "NOT_HEALTHY" | "STANDALONE";
export type ClusterNodeState = "joining" | "alive" | "suspect" | "dead" | "left";

/** This node's view of the cluster while clustering runs. */
export interface ClusterStatusClustered {
	enabled: true;
	mode: "mesh";
	node_id: string;
	region: string;
	version: string;
	protocol: number | string;
	cluster_health: Exclude<ClusterHealth, "STANDALONE">;
	members: number;
	healthy_members: number;
	leader: string | null;
	regional_leader: string | null;
	is_leader: boolean;
	is_regional_leader: boolean;
	cluster_port: number;
	uptime_seconds: number;
}

/** A node that does not cluster (not configured, or clustering failed to start). */
export interface ClusterStatusStandalone {
	enabled: false;
	configured: boolean;
	mode: "standalone";
	cluster_health: "STANDALONE";
	members: number;
	healthy_members: number;
	reason: string;
}

export type ClusterStatus = ClusterStatusClustered | ClusterStatusStandalone;

export interface ClusterNode {
	node_id: string;
	region: string;
	address: string;
	state: ClusterNodeState;
	state_since?: string | null;
	version: string;
	capabilities: string[];
	started_at: string;
	last_seen: string | null;
	rtt_ms: number | null;
	last_error?: string | null;
	is_self: boolean;
	is_leader: boolean;
	is_regional_leader: boolean;
}

export interface ClusterNodesResponse {
	nodes: ClusterNode[];
	seeds: string[];
	status: ClusterStatus;
}

export interface ClusterProbePeerResult {
	node_id: string;
	address: string;
	state: ClusterNodeState | string;
	version: string;
	ok?: boolean;
	rtt_ms?: number | null;
	config_in_sync?: boolean;
	error?: string | null;
	skipped?: boolean | string;
}

export interface ClusterProbeResult {
	probe_id: string;
	ran_at: string;
	node_id: string;
	leader: string | null;
	results: ClusterProbePeerResult[];
	summary: { peers: number; acked: number; failed: number; skipped: number };
}

export interface ClusterEvent {
	at: string;
	kind: string;
	node: string | null;
	message: string;
}

export interface ClusterReplicationStats {
	tables: string[];
	digest: string;
	backlog: number;
	rows_sent: number;
	rows_applied: number;
	rows_stale: number;
	conflicts: number;
	send_failures: number;
	anti_entropy_runs: number;
	anti_entropy_repairs: number;
	last_sync: string | null;
}

export interface ClusterLeaderTask {
	runs: number;
	skipped_as_follower: number;
	last_run: string | null;
	last_error: string | null;
}

export interface ClusterDiagnosticsClustered {
	node_id: string;
	last_run: ClusterProbeResult | null;
	events: ClusterEvent[];
	replication: ClusterReplicationStats;
	usage: {
		deltas_sent: number;
		deltas_received: number;
		states_merged: number;
		usage_interval_ms: number;
		state_interval_seconds: number;
	};
	forwarding: { enabled: boolean; forwarded: number; failures: number };
	discovery: { methods: string[] | string; last_run: string | null; found: string[]; errors: number | string[] };
	leader_tasks: Record<string, ClusterLeaderTask>;
}

export type ClusterDiagnostics = ClusterDiagnosticsClustered | { status: ClusterStatusStandalone };

export interface ClusterEffectiveConfig {
	node_id: string;
	region: string;
	port: number;
	bind_address: string;
	advertise_address: string;
	peers: string[];
	discovery: unknown;
	heartbeat_ms: number;
	dead_after_seconds: number;
	success_threshold: number;
	failure_threshold: number;
	tls: boolean;
	mutual_tls: boolean;
	forward_writes: boolean;
	usage_interval_ms: number;
	state_interval_seconds: number;
	replicate_interval_ms: number;
	anti_entropy_seconds: number;
}

export interface ClusterConfigResponse {
	config: Record<string, unknown> | null;
	effective?: ClusterEffectiveConfig;
	capabilities?: string[];
	replicated_tables?: string[];
	status?: ClusterStatusStandalone;
	supported_discovery: string[];
	planned_discovery: string[];
}
