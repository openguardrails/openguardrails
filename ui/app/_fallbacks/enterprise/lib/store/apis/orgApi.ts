// Organization, access profiles, RBAC, API keys and audit: the governance
// endpoints served under /api/governance (users, memberships, customer links,
// access profiles and their copies, roles, identity provider). Business units,
// projects, view-as and identity sync live in lib/store/apis/organizationApi.ts.
import { baseApi } from "@/lib/store/apis/baseApi";
import type {
	AccessProfile,
	AccessProfileEntityKind,
	AccessProfileVersion,
	GetEntityAccessProfileResponse,
	GetUserAccessProfilesResponse,
	MigrateResponse,
	ProfilePolicy,
	PropagateRequest,
	PropagateResponse,
	UserAccessProfile,
	UserLimitsResponse,
	VKCreationPolicyResponse,
} from "@enterprise/lib/types/accessProfile";
import type {
	ApiKey,
	AuditEvent,
	GroupMember,
	IdentityConfig,
	IdentityConfigUpdate,
	MyPermissionsResponse,
	RbacResourceInfo,
	Role,
	RoleRequest,
} from "@enterprise/lib/types/org";
import type { GetUsersResponse, Membership, User } from "@enterprise/lib/types/user";

const enc = encodeURIComponent;

export const ENTITY_SEGMENT: Record<AccessProfileEntityKind, string> = {
	team: "teams",
	business_unit: "business-units",
	customer: "customers",
};

export interface GetUsersParams {
	limit?: number;
	offset?: number;
	search?: string;
	role_id?: string;
	team_id?: string;
	business_unit_id?: string;
}

export interface UserRequest {
	name?: string;
	email?: string;
	role_id?: string | null;
	password?: string;
	active?: boolean;
	is_service_account?: boolean;
	team_ids?: string[];
	business_unit_ids?: string[];
}

export type AccessProfileRequest = ProfilePolicy & {
	name?: string;
	description?: string;
	is_active?: boolean;
	auto_rotation_interval?: string | null;
};

// A copy's live counters ride on `budget_lines`; consumers read them as `budgets`.
type RawCopy = Omit<UserAccessProfile, "budgets"> & { budget_lines?: UserAccessProfile["budgets"]; budgets?: unknown };
const liveCopy = <T extends RawCopy>(c: T) => ({ ...c, budgets: c.budget_lines ?? [] }) as unknown as UserAccessProfile;

export const orgApi = baseApi.injectEndpoints({
	overrideExisting: false,
	endpoints: (builder) => ({
		// ------------------------------------------------------------ users
		getUsers: builder.query<GetUsersResponse, GetUsersParams | void>({
			query: (params) => ({ url: "/governance/users", params: { ...(params ?? {}) } }),
			providesTags: ["Users"],
		}),
		getUser: builder.query<{ user: User }, string>({
			query: (id) => `/governance/users/${enc(id)}`,
			providesTags: (_r, _e, id) => [{ type: "Users", id }],
		}),
		getMe: builder.query<{ user: User; viewing_as: boolean }, void>({
			query: () => "/governance/users/me",
			providesTags: ["User"],
		}),
		getMyPermissions: builder.query<MyPermissionsResponse, void>({
			query: () => "/governance/users/me/permissions",
			providesTags: ["Permissions"],
		}),
		createUser: builder.mutation<{ user: User }, UserRequest>({
			query: (body) => ({ url: "/governance/users", method: "POST", body }),
			invalidatesTags: ["Users", "BusinessUnits", "Teams"],
		}),
		updateUser: builder.mutation<{ user: User }, { id: string; data: UserRequest }>({
			query: ({ id, data }) => ({ url: `/governance/users/${enc(id)}`, method: "PUT", body: data }),
			invalidatesTags: ["Users"],
		}),
		deleteUser: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/users/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["Users", "BusinessUnits", "Teams", "VirtualKeys"],
		}),
		setUserRole: builder.mutation<{ user: User }, { id: string; role_id: string | null }>({
			query: ({ id, role_id }) => ({ url: `/governance/users/${enc(id)}/role`, method: "PUT", body: { role_id } }),
			invalidatesTags: ["Users", "Roles", "UserGovernance"],
		}),
		setUserTeams: builder.mutation<{ user: User }, { id: string; team_ids: string[] }>({
			query: ({ id, team_ids }) => ({ url: `/governance/users/${enc(id)}/teams`, method: "PUT", body: { team_ids } }),
			invalidatesTags: ["Users", "Teams"],
		}),
		getUserCustomers: builder.query<
			{ customers: Array<{ id: string; name: string; via: Array<{ kind: string; id: string; name: string }> }> },
			string
		>({
			query: (id) => `/governance/users/${enc(id)}/customers`,
			providesTags: ["Users", "Customers"],
		}),
		getUserLimits: builder.query<UserLimitsResponse, string>({
			query: (id) => (id === "me" ? "/governance/users/me/limits" : `/governance/users/${enc(id)}/limits`),
			providesTags: ["UserGovernance"],
		}),

		// ---------------------------------------------------- memberships
		getTeamMembers: builder.query<{ members: GroupMember[] }, string>({
			query: (id) => `/governance/teams/${enc(id)}/members`,
			providesTags: ["Teams", "Users"],
		}),
		addTeamMember: builder.mutation<{ message: string }, { teamId: string; userId: string }>({
			query: ({ teamId, userId }) => ({ url: `/governance/teams/${enc(teamId)}/members`, method: "POST", body: { user_id: userId } }),
			invalidatesTags: ["Teams", "Users"],
		}),
		removeTeamMember: builder.mutation<{ message: string }, { teamId: string; userId: string }>({
			query: ({ teamId, userId }) => ({ url: `/governance/teams/${enc(teamId)}/members/${enc(userId)}`, method: "DELETE" }),
			invalidatesTags: ["Teams", "Users"],
		}),
		addTeamCustomer: builder.mutation<{ message: string }, { teamId: string; customerId: string }>({
			query: ({ teamId, customerId }) => ({
				url: `/governance/teams/${enc(teamId)}/customers`,
				method: "POST",
				body: { customer_id: customerId },
			}),
			invalidatesTags: ["Teams", "Customers"],
		}),
		removeTeamCustomer: builder.mutation<{ message: string }, { teamId: string; customerId: string }>({
			query: ({ teamId, customerId }) => ({ url: `/governance/teams/${enc(teamId)}/customers/${enc(customerId)}`, method: "DELETE" }),
			invalidatesTags: ["Teams", "Customers"],
		}),

		// --------------------------------------------------------- VK users
		getVirtualKeyUsers: builder.query<{ users: User[] }, string>({
			query: (id) => `/governance/virtual-keys/${enc(id)}/users`,
			providesTags: ["VirtualKeys", "Users"],
		}),
		attachVirtualKeyUsers: builder.mutation<{ message: string }, { vkId: string; data: { user_ids: string[]; preserve_usage?: boolean } }>({
			query: ({ vkId, data }) => ({ url: `/governance/virtual-keys/${enc(vkId)}/users`, method: "POST", body: data }),
			invalidatesTags: ["VirtualKeys", "Users"],
		}),
		detachVirtualKeyUser: builder.mutation<{ message: string }, { vkId: string; userId: string }>({
			query: ({ vkId, userId }) => ({ url: `/governance/virtual-keys/${enc(vkId)}/users/${enc(userId)}`, method: "DELETE" }),
			invalidatesTags: ["VirtualKeys", "Users"],
		}),

		// -------------------------------------------------- access profiles
		getAccessProfiles: builder.query<
			{ access_profiles: AccessProfile[]; total_count: number },
			{ search?: string; is_active?: boolean; limit?: number; offset?: number } | void
		>({
			query: (params) => ({ url: "/governance/access-profiles", params: { ...(params ?? {}) } }),
			providesTags: ["AccessProfiles"],
		}),
		getAccessProfile: builder.query<{ access_profile: AccessProfile }, string>({
			query: (id) => `/governance/access-profiles/${enc(id)}`,
			providesTags: (_r, _e, id) => [{ type: "AccessProfiles", id }],
		}),
		getAccessProfileVersions: builder.query<{ versions: AccessProfileVersion[] }, string>({
			query: (id) => `/governance/access-profiles/${enc(id)}/versions`,
			providesTags: (_r, _e, id) => [{ type: "AccessProfiles", id }],
		}),
		createAccessProfile: builder.mutation<{ access_profile: AccessProfile }, AccessProfileRequest>({
			query: (body) => ({ url: "/governance/access-profiles", method: "POST", body }),
			invalidatesTags: ["AccessProfiles"],
		}),
		updateAccessProfile: builder.mutation<{ access_profile: AccessProfile }, { id: string; data: AccessProfileRequest }>({
			query: ({ id, data }) => ({ url: `/governance/access-profiles/${enc(id)}`, method: "PUT", body: data }),
			invalidatesTags: ["AccessProfiles"],
		}),
		deleteAccessProfile: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/access-profiles/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["AccessProfiles", "Roles"],
		}),
		setAccessProfileActive: builder.mutation<{ access_profile: AccessProfile }, { id: string; active: boolean }>({
			query: ({ id, active }) => ({ url: `/governance/access-profiles/${enc(id)}/${active ? "activate" : "deactivate"}`, method: "PUT" }),
			invalidatesTags: ["AccessProfiles", "UserGovernance", "EntityAccessProfiles"],
		}),
		cloneAccessProfile: builder.mutation<{ access_profile: AccessProfile }, { id: string; name?: string; description?: string }>({
			query: ({ id, ...body }) => ({ url: `/governance/access-profiles/${enc(id)}/clone`, method: "POST", body }),
			invalidatesTags: ["AccessProfiles"],
		}),
		propagateAccessProfile: builder.mutation<PropagateResponse, { id: string; data: PropagateRequest }>({
			query: ({ id, data }) => ({ url: `/governance/access-profiles/${enc(id)}/propagate`, method: "POST", body: data }),
			invalidatesTags: (r) => (r?.applied ? ["AccessProfiles", "UserGovernance", "EntityAccessProfiles"] : []),
		}),
		attachAccessProfileRoles: builder.mutation<
			{ message: string; users_applied: number },
			{ id: string; role_ids: string[]; apply_to_existing?: boolean }
		>({
			query: ({ id, ...body }) => ({ url: `/governance/access-profiles/${enc(id)}/roles`, method: "POST", body }),
			invalidatesTags: ["AccessProfiles", "Roles", "UserGovernance", "Users", "VirtualKeys"],
		}),
		detachAccessProfileRole: builder.mutation<{ message: string; users_revoked: number }, { id: string; roleId: string }>({
			query: ({ id, roleId }) => ({ url: `/governance/access-profiles/${enc(id)}/roles/${enc(roleId)}`, method: "DELETE" }),
			invalidatesTags: ["AccessProfiles", "Roles", "UserGovernance", "Users", "VirtualKeys"],
		}),
		getUserAccessProfiles: builder.query<GetUserAccessProfilesResponse, string>({
			query: (userId) => `/governance/users/${enc(userId)}/access-profiles`,
			transformResponse: (r: { access_profiles: RawCopy[] }) => ({ access_profiles: r.access_profiles.map(liveCopy) }),
			providesTags: ["UserGovernance"],
		}),
		assignUserAccessProfile: builder.mutation<GetUserAccessProfilesResponse, { userId: string; accessProfileId: string }>({
			query: ({ userId, accessProfileId }) => ({
				url: `/governance/users/${enc(userId)}/access-profiles`,
				method: "POST",
				body: { access_profile_id: accessProfileId },
			}),
			invalidatesTags: ["UserGovernance", "Users", "VirtualKeys", "AccessProfiles"],
		}),
		removeUserAccessProfile: builder.mutation<
			{ message: string; deleted_vk_names: string[]; deleted_vk_count: number },
			{ userId: string; copyId: string }
		>({
			query: ({ userId, copyId }) => ({ url: `/governance/users/${enc(userId)}/access-profiles/${enc(copyId)}`, method: "DELETE" }),
			invalidatesTags: ["UserGovernance", "Users", "VirtualKeys", "AccessProfiles"],
		}),
		getMyVKCreationPolicy: builder.query<VKCreationPolicyResponse, void>({
			query: () => "/governance/users/me/vk-creation-policy",
			providesTags: ["UserGovernance"],
		}),
		getEntityAccessProfile: builder.query<GetEntityAccessProfileResponse, { entityType: AccessProfileEntityKind; entityId: string }>({
			query: ({ entityType, entityId }) => `/governance/${ENTITY_SEGMENT[entityType]}/${enc(entityId)}/access-profile`,
			transformResponse: (r: GetEntityAccessProfileResponse & { access_profile: RawCopy }) => ({
				...r,
				access_profile: { ...r.access_profile, budgets: r.access_profile.budget_lines ?? [] } as never,
			}),
			providesTags: (_r, _e, a) => [{ type: "EntityAccessProfiles", id: `${a.entityType}:${a.entityId}` }],
		}),
		attachEntityAccessProfile: builder.mutation<
			GetEntityAccessProfileResponse,
			{ entityType: AccessProfileEntityKind; entityId: string; accessProfileId: string }
		>({
			query: ({ entityType, entityId, accessProfileId }) => ({
				url: `/governance/${ENTITY_SEGMENT[entityType]}/${enc(entityId)}/access-profile`,
				method: "POST",
				body: { access_profile_id: accessProfileId },
			}),
			invalidatesTags: (_r, _e, a) => [
				{ type: "EntityAccessProfiles", id: `${a.entityType}:${a.entityId}` },
				"EntityAccessProfiles",
				"AccessProfiles",
				"Teams",
				"Customers",
				"BusinessUnits",
				"VirtualKeys",
			],
		}),
		detachEntityAccessProfile: builder.mutation<
			{ message: string; deleted_vk_count: number },
			{ entityType: AccessProfileEntityKind; entityId: string; virtualKeys?: "delete" | "preserve" }
		>({
			query: ({ entityType, entityId, virtualKeys }) => ({
				url: `/governance/${ENTITY_SEGMENT[entityType]}/${enc(entityId)}/access-profile`,
				method: "DELETE",
				params: virtualKeys ? { virtual_keys: virtualKeys } : undefined,
			}),
			invalidatesTags: ["EntityAccessProfiles", "AccessProfiles", "Teams", "Customers", "BusinessUnits", "VirtualKeys"],
		}),
		migrateEntityLimits: builder.mutation<
			MigrateResponse,
			{ entityType: AccessProfileEntityKind; entityId: string; dry_run?: boolean; access_profile_name?: string; providers?: "all" | "none" | string[] }
		>({
			query: ({ entityType, entityId, ...body }) => ({
				url: `/governance/${ENTITY_SEGMENT[entityType]}/${enc(entityId)}/access-profile/migrate`,
				method: "POST",
				body,
			}),
			invalidatesTags: (r) =>
				r && !r.dry_run ? ["EntityAccessProfiles", "AccessProfiles", "Teams", "Customers", "BusinessUnits", "Budgets", "RateLimits"] : [],
		}),

		// ----------------------------------------------------------- RBAC
		getRoles: builder.query<{ roles: Role[] }, void>({
			query: () => "/governance/rbac/roles",
			providesTags: ["Roles"],
		}),
		getRbacResources: builder.query<{ resources: RbacResourceInfo[] }, void>({
			query: () => "/governance/rbac/resources",
			providesTags: ["Resources"],
		}),
		createRole: builder.mutation<{ role: Role }, RoleRequest>({
			query: (body) => ({ url: "/governance/rbac/roles", method: "POST", body }),
			invalidatesTags: ["Roles"],
		}),
		updateRole: builder.mutation<{ role: Role }, { id: string; data: RoleRequest }>({
			query: ({ id, data }) => ({ url: `/governance/rbac/roles/${enc(id)}`, method: "PUT", body: data }),
			invalidatesTags: ["Roles", "Permissions", "Users"],
		}),
		deleteRole: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/rbac/roles/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["Roles"],
		}),
		duplicateRole: builder.mutation<{ role: Role }, { id: string; name?: string }>({
			query: ({ id, name }) => ({ url: `/governance/rbac/roles/${enc(id)}/duplicate`, method: "POST", body: name ? { name } : {} }),
			invalidatesTags: ["Roles"],
		}),

		// ------------------------------------------------------- identity
		getIdentityConfig: builder.query<IdentityConfig, void>({
			query: () => "/governance/identity",
			providesTags: ["SCIMProviders"],
		}),
		updateIdentityConfig: builder.mutation<{ identity: IdentityConfig }, IdentityConfigUpdate>({
			query: (body) => ({ url: "/governance/identity", method: "PUT", body }),
			invalidatesTags: ["SCIMProviders"],
		}),
		verifyIdentity: builder.mutation<
			{ ok: boolean; issuer?: string; jwks_keys?: number; authorization_endpoint?: string; token_endpoint?: string },
			IdentityConfigUpdate | void
		>({
			query: (body) => ({ url: "/governance/identity/verify", method: "POST", body: body ?? {} }),
		}),
		getOidcStatus: builder.query<{ enabled: boolean; provider?: string; login_url?: string }, void>({
			query: () => "/session/oidc/status",
		}),

		// ------------------------------------------------- API keys, audit
		getApiKeys: builder.query<{ api_keys: ApiKey[] }, void>({
			query: () => "/governance/api-keys",
			providesTags: ["APIKeys"],
		}),
		createApiKey: builder.mutation<{ api_key: ApiKey }, { name: string; user_id?: string; expires_at?: string }>({
			query: (body) => ({ url: "/governance/api-keys", method: "POST", body }),
			invalidatesTags: ["APIKeys"],
		}),
		deleteApiKey: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/api-keys/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["APIKeys"],
		}),
		getAuditLogs: builder.query<
			{ audit_logs: AuditEvent[]; total_count: number; limit: number; offset: number },
			{ limit?: number; offset?: number; action?: string; resource_id?: string } | void
		>({
			query: (params) => ({ url: "/governance/audit-logs", params: { ...(params ?? {}) } }),
			providesTags: ["AuditLogs"],
		}),
	}),
});

export type { Membership };

export const {
	useGetUsersQuery,
	useLazyGetUsersQuery,
	useGetUserQuery,
	useGetMeQuery,
	useGetMyPermissionsQuery,
	useCreateUserMutation,
	useUpdateUserMutation,
	useDeleteUserMutation,
	useSetUserRoleMutation,
	useSetUserTeamsMutation,
	useGetUserCustomersQuery,
	useGetUserLimitsQuery,
	useGetTeamMembersQuery,
	useAddTeamMemberMutation,
	useRemoveTeamMemberMutation,
	useAddTeamCustomerMutation,
	useRemoveTeamCustomerMutation,
	useGetVirtualKeyUsersQuery,
	useAttachVirtualKeyUsersMutation,
	useDetachVirtualKeyUserMutation,
	useGetAccessProfilesQuery,
	useGetAccessProfileQuery,
	useGetAccessProfileVersionsQuery,
	useCreateAccessProfileMutation,
	useUpdateAccessProfileMutation,
	useDeleteAccessProfileMutation,
	useSetAccessProfileActiveMutation,
	useCloneAccessProfileMutation,
	usePropagateAccessProfileMutation,
	useAttachAccessProfileRolesMutation,
	useDetachAccessProfileRoleMutation,
	useGetUserAccessProfilesQuery,
	useAssignUserAccessProfileMutation,
	useRemoveUserAccessProfileMutation,
	useGetMyVKCreationPolicyQuery,
	useGetEntityAccessProfileQuery,
	useAttachEntityAccessProfileMutation,
	useDetachEntityAccessProfileMutation,
	useMigrateEntityLimitsMutation,
	useGetRolesQuery,
	useGetRbacResourcesQuery,
	useCreateRoleMutation,
	useUpdateRoleMutation,
	useDeleteRoleMutation,
	useDuplicateRoleMutation,
	useGetApiKeysQuery,
	useCreateApiKeyMutation,
	useDeleteApiKeyMutation,
	useGetAuditLogsQuery,
	useGetIdentityConfigQuery,
	useUpdateIdentityConfigMutation,
	useVerifyIdentityMutation,
	useGetOidcStatusQuery,
} = orgApi;
