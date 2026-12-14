import type { IdentityProviderSettings } from "@enterprise/lib/types/org";

/** One mapping rule: when `attribute` has `value` (or the user is in SCIM group `value`), grant the target. */
export interface IdentityRule {
	attribute: string;
	value: string;
	role?: string;
	team?: string;
	businessUnit?: string;
	accessProfile?: string;
	attributeType?: "user" | "group";
}

/** The provider settings with the claim and mapping-rule fields. */
export interface IdentityMappingSettings extends IdentityProviderSettings {
	teamIdsField?: string;
	rolesField?: string;
	roleResolutionStrategy?: string;
	attributeRoleMappings?: IdentityRule[];
	attributeTeamMappings?: IdentityRule[];
	attributeBusinessUnitMappings?: IdentityRule[];
	attributeAccessProfileMappings?: IdentityRule[];
	claimsSyncMode?: "both" | "scim";
}

export interface IdentityPreview {
	users_considered: number;
	users_skipped: number;
	users_changing: number;
	sample: Array<Record<string, unknown>>;
}

export interface IdentityReconcileResult {
	users_changed: number;
	users_skipped: number;
	users_without_role: number;
}
