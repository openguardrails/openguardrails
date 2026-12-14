import type { RateLimit } from "@/lib/types/governance";

export interface AccessProfileBudgetLine {
	id: string;
	scope: string;
	max_limit: number;
	reset_duration: string;
	reset_config?: { quarter_start_month?: number };
	current_usage: number;
	last_reset: string;
	override_amount?: number;
	override_mode?: "cycles" | "forever";
	override_cycles_remaining?: number;
	effective_max_limit?: number;
	alert_thresholds?: number[];
}

export interface AccessProfileRateLimitLine {
	id?: string;
	scope?: string;
	token_max_limit?: number;
	token_reset_duration?: string;
	token_current_usage?: number;
	token_last_reset?: string;
	request_max_limit?: number;
	request_reset_duration?: string;
	request_current_usage?: number;
	request_last_reset?: string;
}

/** A budget line of a template: a limit and a window, no counters. */
export interface ProfileBudgetLine {
	id?: string;
	max_limit: number;
	reset_duration: string;
	reset_config?: { quarter_start_month?: number };
}

export interface ProfileRateLimit {
	token_max_limit?: number | null;
	token_reset_duration?: string | null;
	request_max_limit?: number | null;
	request_reset_duration?: string | null;
}

export interface ProfileProviderConfig {
	provider_name: string;
	all_models_allowed?: boolean;
	allowed_models?: string[];
	blacklisted_models?: string[];
	budgets?: ProfileBudgetLine[];
	rate_limit?: ProfileRateLimit | null;
	model_budgets?: Array<{ model: string; budgets: ProfileBudgetLine[] }>;
}

export interface ProfilePolicy {
	allow_all_providers?: boolean;
	provider_configs?: ProfileProviderConfig[];
	budgets?: ProfileBudgetLine[];
	rate_limit?: ProfileRateLimit | null;
	calendar_aligned?: boolean;
	mcp_configs?: Array<{ mcp_client_id?: string; mcp_client_name?: string; tools_to_execute?: string[] }>;
	virtual_mcps?: unknown[];
	relay_grants?: Array<{ relay_name?: string }>;
}

/** An access profile template. */
export interface AccessProfile extends ProfilePolicy {
	id: string;
	name: string;
	description: string;
	is_active: boolean;
	auto_rotation_interval?: string | null;
	next_rotation_at?: string | null;
	last_rotation_at?: string | null;
	version: number;
	user_count?: number;
	entities?: Array<{ entity_type: AccessProfileEntityKind; entity_id: string; copy_id: string }>;
	roles?: Array<{ role_id: string; role_name: string; access_profile_id: string; is_default: boolean }>;
	created_by?: string | null;
	created_at: string;
	updated_at: string;
}

export interface AccessProfileVersion {
	version: number;
	name: string;
	description: string;
	snapshot: AccessProfile;
	changed_by: string;
	created_at: string;
}

/** A user's copy of a profile, with live counters (`budgets` are the counters). */
export interface UserAccessProfile extends Omit<ProfilePolicy, "budgets" | "rate_limit"> {
	id: string;
	user_id: string;
	parent_profile_id?: string;
	access_profile_id?: string;
	virtual_key_ids?: string[];
	virtual_key_values?: Record<string, string>;
	name: string;
	source?: string;
	is_active: boolean;
	expires_at?: string;
	budgets?: AccessProfileBudgetLine[];
	rate_limit?: AccessProfileRateLimitLine;
	rate_limits?: AccessProfileRateLimitLine[];
	created_at: string;
	updated_at: string;
}

export interface GetUserAccessProfilesResponse {
	access_profiles: UserAccessProfile[];
}

export interface VKCreationPolicyResponse {
	has_access_profile: boolean;
	profile_name?: string;
	can_create_standalone?: boolean;
}

/** The entity kinds an access profile can be attached to. */
export type AccessProfileEntityKind = "team" | "business_unit" | "customer";

/** The copy of a profile a team, business unit or customer holds. */
export interface EntityAccessProfile {
	id: string;
	entity_type: AccessProfileEntityKind;
	entity_id: string;
	access_profile_id?: string;
	name: string;
	is_active: boolean;
	budgets?: AccessProfileBudgetLine[];
	rate_limit?: AccessProfileRateLimitLine;
	calendar_aligned?: boolean;
}

export interface GetEntityAccessProfileResponse {
	access_profile: EntityAccessProfile;
	virtual_keys: Array<{ id: string; name: string; is_active: boolean }>;
}

export interface PropagateRequest {
	fields: string[];
	dry_run?: boolean;
	user_ids?: string[];
	reset_usage?: boolean;
}

export interface PropagateResponse {
	affected_users: number;
	failed_users: number;
	skipped_users: number;
	affected_entities: number;
	user_ids: string[];
	fields: string[];
	applied: boolean;
}

export interface MigrateResponse {
	dry_run: boolean;
	plan: {
		access_profile_name: string;
		allow_all_providers: boolean;
		providers: string[];
		budgets: ProfileBudgetLine[];
		rate_limit?: ProfileRateLimit | null;
		not_carried: string[];
	};
}

export interface LimitsCounters {
	id: string;
	access_profile_id: string;
	name: string;
	source: string;
	active: boolean;
	budgets: Array<{
		id: string;
		scope: string;
		max_limit_usd: number;
		effective_max_limit_usd: number;
		current_usage_usd: number;
		remaining_usd: number;
		reset_duration: string;
	}>;
	rate_limits: Array<RateLimit & { scope: string }>;
}

export interface UserLimitsResponse {
	user_id: string;
	name: string;
	email: string;
	profiles: LimitsCounters[];
	groups: Array<{
		kind: AccessProfileEntityKind;
		id: string;
		name: string;
		access_profile: LimitsCounters | null;
		budgets: Array<{ id: string; max_limit: number; current_usage: number; reset_duration: string }>;
		rate_limit: RateLimit | null;
	}>;
}
