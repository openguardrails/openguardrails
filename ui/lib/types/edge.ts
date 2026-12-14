export const EDGE_MODES = ["gateway", "passthrough", "block"] as const;
export type EdgeMode = (typeof EDGE_MODES)[number];
export type EdgeFailMode = "open" | "closed";

export const EDGE_APPROVALS = ["approved", "pending", "denied"] as const;
export type EdgeApproval = (typeof EDGE_APPROVALS)[number];
export type EdgeKind = "app" | "mcp";

export interface EdgeRouteRule {
	path: string;
	exact?: boolean;
	target?: string;
	provider?: string;
	subscription_target?: string;
	/** Check the prompt against the guardrails, then send the request to the vendor. */
	inspect?: "chatgpt" | "claude" | "cloudcode";
}

export interface EdgeDomainRule {
	host: string;
	port?: number;
	tls?: boolean;
	only_apps?: string[];
	mode: EdgeMode;
	routes: EdgeRouteRule[];
}

export interface EdgeSettings {
	interception: boolean;
	fail_mode: EdgeFailMode;
	poll_interval_seconds: number;
	pin_failure_ttl_seconds: number;
	allow_pending: boolean;
	/** Run devices' MCP servers behind Edge: denied ones do not start, tool calls pass the guardrails. */
	mcp_enforcement: boolean;
	domains: EdgeDomainRule[];
	apps: Record<string, EdgeMode>;
}

export interface EdgeCA {
	exists: boolean;
	cert_pem: string | null;
	fingerprint: string | null;
}

export interface EdgeCARequest {
	rotate: boolean;
	cert_pem?: string;
	private_key_pem?: string;
}

/** Answer to generating or importing: the only one with the private key. */
export interface EdgeNewCA {
	cert_pem: string;
	private_key_pem: string;
	fingerprint: string;
}

export interface EdgeDeviceApp {
	key: string;
	version: string;
	status: EdgeApproval;
}

export interface EdgeDeviceMCP {
	key: string;
	name: string;
	app: string;
	transport: string;
	tools: string[];
	status: EdgeApproval;
}

export interface EdgeDevice {
	id: string;
	hostname: string;
	platform: string;
	arch: string;
	agent_version: string;
	created_at: string;
	last_seen_at: string;
	/** Name of the virtual key the device's traffic is attributed to. */
	owner: string | null;
	os_version: string;
	hardware_id: string;
	apps: EdgeDeviceApp[];
	mcp_servers: EdgeDeviceMCP[];
}

export interface EdgeCatalogEntry {
	key: string;
	names: string[];
	transport: string;
	tools: string[];
	versions: string[];
	devices: number;
	status: EdgeApproval;
	note: string;
	updated_at: string | null;
}

export interface EdgeDecision {
	kind: EdgeKind;
	keys: string[];
	status: EdgeApproval;
}

export interface EdgeEnrollmentToken {
	id: string;
	name: string;
	virtual_key_set: boolean;
	max_uses: number;
	uses: number;
	expires_at: string;
	created_at: string;
}

export interface CreateEdgeTokenRequest {
	name: string;
	virtual_key?: string;
	max_uses: number;
	expires_in_seconds: number;
}
