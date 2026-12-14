// Organization endpoints: business units and a user's business units, projects, view-as,
// and identity sync (SCIM token, preview and reconcile of the mapping rules).
import { baseApi } from "@/lib/store/apis/baseApi";
import type { Budget } from "@/lib/types/governance";
import type { RateLimitDraft } from "@enterprise/components/org/limitsEditor";
import type { GroupMember } from "@enterprise/lib/types/org";
import type { User } from "@enterprise/lib/types/user";
import type { BusinessUnit, GetBusinessUnitsResponse } from "@/lib/types/businessUnit";
import type { IdentityPreview, IdentityReconcileResult } from "@/lib/types/identity";
import type { GetProjectsResponse, Project, ProjectMember, ProjectRequest } from "@/lib/types/project";

const enc = encodeURIComponent;

export interface BusinessUnitRequest {
	name?: string;
	customer_ids?: string[];
	budgets?: Array<Partial<Budget>>;
	rate_limit?: RateLimitDraft | null;
	calendar_aligned?: boolean;
	reset_budget_usage?: boolean;
}

export const organizationApi = baseApi.injectEndpoints({
	overrideExisting: false,
	endpoints: (builder) => ({
		// --------------------------------------------------- business units
		getBusinessUnits: builder.query<GetBusinessUnitsResponse, { limit?: number; offset?: number; search?: string } | void>({
			query: (params) => ({ url: "/governance/business-units", params: { ...(params ?? {}) } }),
			providesTags: ["BusinessUnits"],
		}),
		getBusinessUnit: builder.query<{ business_unit: BusinessUnit }, string>({
			query: (id) => `/governance/business-units/${enc(id)}`,
			providesTags: (_r, _e, id) => [{ type: "BusinessUnits", id }],
		}),
		createBusinessUnit: builder.mutation<{ business_unit: BusinessUnit }, BusinessUnitRequest>({
			query: (body) => ({ url: "/governance/business-units", method: "POST", body }),
			invalidatesTags: ["BusinessUnits"],
		}),
		updateBusinessUnit: builder.mutation<{ business_unit: BusinessUnit }, { id: string; data: BusinessUnitRequest }>({
			query: ({ id, data }) => ({ url: `/governance/business-units/${enc(id)}`, method: "PUT", body: data }),
			invalidatesTags: ["BusinessUnits"],
		}),
		deleteBusinessUnit: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/business-units/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["BusinessUnits", "Users", "VirtualKeys"],
		}),
		getBusinessUnitUsers: builder.query<{ users: GroupMember[] }, string>({
			query: (id) => `/governance/business-units/${enc(id)}/users`,
			providesTags: ["BusinessUnits", "Users"],
		}),
		addBusinessUnitUser: builder.mutation<{ message: string }, { buId: string; userId: string }>({
			query: ({ buId, userId }) => ({ url: `/governance/business-units/${enc(buId)}/users`, method: "POST", body: { user_id: userId } }),
			invalidatesTags: ["BusinessUnits", "Users"],
		}),
		removeBusinessUnitUser: builder.mutation<{ message: string }, { buId: string; userId: string }>({
			query: ({ buId, userId }) => ({ url: `/governance/business-units/${enc(buId)}/users/${enc(userId)}`, method: "DELETE" }),
			invalidatesTags: ["BusinessUnits", "Users"],
		}),
		addBusinessUnitCustomer: builder.mutation<{ message: string }, { buId: string; customerId: string }>({
			query: ({ buId, customerId }) => ({
				url: `/governance/business-units/${enc(buId)}/customers`,
				method: "POST",
				body: { customer_id: customerId },
			}),
			invalidatesTags: ["BusinessUnits", "Customers"],
		}),
		removeBusinessUnitCustomer: builder.mutation<{ message: string }, { buId: string; customerId: string }>({
			query: ({ buId, customerId }) => ({
				url: `/governance/business-units/${enc(buId)}/customers/${enc(customerId)}`,
				method: "DELETE",
			}),
			invalidatesTags: ["BusinessUnits", "Customers"],
		}),
		setUserBusinessUnits: builder.mutation<{ user: User }, { id: string; business_unit_ids: string[] }>({
			query: ({ id, business_unit_ids }) => ({
				url: `/governance/users/${enc(id)}/business-units`,
				method: "PUT",
				body: { business_unit_ids },
			}),
			invalidatesTags: ["Users", "BusinessUnits"],
		}),

		// --------------------------------------------------------- projects
		getProjects: builder.query<GetProjectsResponse, { limit?: number; offset?: number; search?: string } | void>({
			query: (params) => ({ url: "/governance/projects", params: { ...(params ?? {}) } }),
			providesTags: ["Projects"],
		}),
		getProject: builder.query<{ project: Project }, string>({
			query: (id) => `/governance/projects/${enc(id)}`,
			providesTags: (_r, _e, id) => [{ type: "Projects", id }],
		}),
		createProject: builder.mutation<{ project: Project }, ProjectRequest>({
			query: (body) => ({ url: "/governance/projects", method: "POST", body }),
			invalidatesTags: ["Projects"],
		}),
		updateProject: builder.mutation<{ project: Project }, { id: string; data: ProjectRequest }>({
			query: ({ id, data }) => ({ url: `/governance/projects/${enc(id)}`, method: "PUT", body: data }),
			invalidatesTags: ["Projects"],
		}),
		deleteProject: builder.mutation<{ message: string }, string>({
			query: (id) => ({ url: `/governance/projects/${enc(id)}`, method: "DELETE" }),
			invalidatesTags: ["Projects"],
		}),
		getProjectMembers: builder.query<{ members: ProjectMember[]; count: number }, string>({
			query: (id) => `/governance/projects/${enc(id)}/members`,
			providesTags: ["Projects"],
		}),
		addProjectMembers: builder.mutation<{ members: ProjectMember[] }, { id: string; user_ids?: string[]; team_id?: string }>({
			query: ({ id, ...body }) => ({ url: `/governance/projects/${enc(id)}/members`, method: "POST", body }),
			invalidatesTags: ["Projects"],
		}),
		removeProjectMember: builder.mutation<{ message: string }, { id: string; memberId: string }>({
			query: ({ id, memberId }) => ({ url: `/governance/projects/${enc(id)}/members/${enc(memberId)}`, method: "DELETE" }),
			invalidatesTags: ["Projects"],
		}),

		// ---------------------------------------------------------- view-as
		viewAs: builder.mutation<{ user_id: string; name: string; email: string }, string>({
			query: (user_id) => ({ url: "/governance/users/view-as", method: "POST", body: { user_id } }),
			invalidatesTags: ["AuditLogs"],
		}),

		// --------------------------------------------------- identity sync
		createScimToken: builder.mutation<{ token: string }, void>({
			query: () => ({ url: "/governance/identity/scim-token", method: "POST", body: {} }),
			invalidatesTags: ["SCIMProviders"],
		}),
		previewIdentitySync: builder.mutation<IdentityPreview, { user_id?: string; keep_missing?: boolean }>({
			query: (body) => ({ url: "/governance/identity/preview", method: "POST", body }),
		}),
		reconcileIdentity: builder.mutation<IdentityReconcileResult, { keep_missing?: boolean }>({
			query: (body) => ({ url: "/governance/identity/reconcile", method: "POST", body }),
			invalidatesTags: ["Users", "Teams", "BusinessUnits", "UserGovernance", "AuditLogs"],
		}),
	}),
});

export const {
	useGetBusinessUnitsQuery,
	useGetBusinessUnitQuery,
	useCreateBusinessUnitMutation,
	useUpdateBusinessUnitMutation,
	useDeleteBusinessUnitMutation,
	useGetBusinessUnitUsersQuery,
	useAddBusinessUnitUserMutation,
	useRemoveBusinessUnitUserMutation,
	useAddBusinessUnitCustomerMutation,
	useRemoveBusinessUnitCustomerMutation,
	useSetUserBusinessUnitsMutation,
	useGetProjectsQuery,
	useGetProjectQuery,
	useCreateProjectMutation,
	useUpdateProjectMutation,
	useDeleteProjectMutation,
	useGetProjectMembersQuery,
	useAddProjectMembersMutation,
	useRemoveProjectMemberMutation,
	useViewAsMutation,
	useCreateScimTokenMutation,
	usePreviewIdentitySyncMutation,
	useReconcileIdentityMutation,
} = organizationApi;
