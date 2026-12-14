export interface GroupMember {
	user_id: string;
	user_name: string;
	user_email: string;
	source: string;
	synced: boolean;
	created_at: string;
}

export interface RbacPermission {
	id: number;
	resource: string;
	operation: string;
}

export type DacScope = "own-data" | "team-data" | "business-unit-data" | "customer-data" | "all-data";

export interface Role {
	id: string;
	name: string;
	description: string;
	is_system_role: boolean;
	dac: DacScope;
	entity_dac: Record<string, DacScope>;
	permissions: RbacPermission[];
	permission_count: number;
	user_count: number;
	access_profiles: Array<{ id: string; name: string }>;
	created_at: string;
	updated_at: string;
}

export interface RbacResourceInfo {
	id: number;
	name: string;
	operations: string[];
	supports_dac: boolean;
}

export interface RoleRequest {
	name?: string;
	description?: string;
	dac?: DacScope;
	entity_dac?: Record<string, DacScope>;
	permissions?: Array<{ resource: string; operation: string }>;
}

export interface ApiKey {
	id: string;
	name: string;
	user_id: string;
	user_email?: string | null;
	prefix: string;
	expires_at?: string | null;
	created_at: string;
	value?: string;
}

export interface AuditEvent {
	id: string;
	action: string;
	actor_id: string;
	actor_email: string;
	resource_type: string;
	resource_id: string;
	details: unknown;
	timestamp: string;
}

export interface MyPermissionsResponse {
	permissions: Record<string, Record<string, boolean>>;
	role_dac: DacScope;
	entity_dac: Record<string, DacScope>;
	is_local_admin: boolean;
}

/**
 * Provider settings (camelCase, as Bifrost's scim_config.config). Secrets come back as "<redacted>".
 * The claim and mapping-rule fields are typed in lib/types/identity.ts.
 */
export interface IdentityProviderSettings {
	clientId?: string;
	clientSecret?: string;
	audience?: string;
	issuerUrl?: string;
	tenantId?: string;
	cloud?: string;
	serverUrl?: string;
	realm?: string;
	domain?: string;
	scopes?: string;
	userIdField?: string;
	minSessionDuration?: string;
	[key: string]: unknown;
}

export interface IdentityConfig {
	enabled: boolean;
	provider: string;
	config: IdentityProviderSettings;
	trusted_networks?: Array<{ cidr: string; [key: string]: unknown }>;
	issuer?: string | null;
	callback_url?: string;
	scim?: { enabled: boolean; base_url: string; token_set: boolean; token_prefix?: string | null };
	/** The role a user signing in for the first time gets; null refuses users an admin has not added. */
	default_role_id?: string | null;
	updated_at?: string;
}

export interface IdentityConfigUpdate {
	enabled?: boolean;
	provider?: string;
	config?: IdentityProviderSettings;
	scim_enabled?: boolean;
	default_role_id?: string | null;
	trusted_networks?: Array<{ cidr: string }>;
}
