import type { Budget, RateLimit } from "@/lib/types/governance";

export type ProjectAccessRule = "intersect" | "union";
export type ProjectAccountingMode = "both" | "project_only" | "principal_only";
export type ProjectMembershipMode = "explicit" | "open";
export type ProjectSplitPolicy = "none" | "equal";
export type ProjectStatus = "active" | "disabled" | "expired";

export interface ProjectProviderConfig {
	provider_name: string;
	all_models_allowed?: boolean;
	allowed_models?: string[];
	blacklisted_models?: string[];
	key_ids?: string[];
	weight?: number | null;
	budgets?: Array<Partial<Budget>>;
	rate_limit?: Partial<RateLimit> | null;
}

export interface Project {
	id: string;
	name: string;
	description?: string;
	is_active: boolean;
	expires_at?: string | null;
	membership_mode: ProjectMembershipMode;
	access_rule: ProjectAccessRule;
	accounting_mode: ProjectAccountingMode;
	split_policy: ProjectSplitPolicy;
	calendar_aligned?: boolean;
	disable_content_logging?: boolean | null;
	provider_configs: ProjectProviderConfig[];
	budgets?: Budget[];
	rate_limit?: RateLimit | null;
	mcp_configs?: Array<Record<string, unknown>>;
	virtual_mcps?: Array<Record<string, unknown>>;
	relay_grants?: Array<{ relay_name: string }>;
	member_count: number;
	visible_member_count: number;
	status: ProjectStatus;
	permits_nothing: boolean;
	empty_roster: boolean;
	use_headers: Record<string, string>;
	created_at: string;
	updated_at: string;
}

export interface ProjectBudgetShare {
	id: string;
	source_budget_id: string;
	scope?: string;
	max_limit: number;
	current_usage: number;
	reset_duration: string;
}

export interface ProjectMember {
	id: string;
	project_id: string;
	user_id: string;
	user_name: string;
	user_email: string;
	budget_shares: ProjectBudgetShare[];
	rate_limit_shares: Array<Record<string, unknown>>;
	created_at?: string;
}

export interface GetProjectsResponse {
	projects: Project[];
	count: number;
	total_count: number;
	limit: number;
	offset: number;
}

export interface ProjectRequest {
	name?: string;
	description?: string;
	is_active?: boolean;
	expires_at?: string | null;
	membership_mode?: ProjectMembershipMode;
	access_rule?: ProjectAccessRule;
	accounting_mode?: ProjectAccountingMode;
	split_policy?: ProjectSplitPolicy;
	calendar_aligned?: boolean;
	disable_content_logging?: boolean | null;
	provider_configs?: ProjectProviderConfig[];
	budgets?: Array<Partial<Budget>>;
	rate_limit?: Partial<RateLimit> | null;
	reset_budget_usage?: boolean;
}
