import type { FindingFilter, FindingReviewRequest, FindingsSettings, GuardrailFinding } from "@/lib/types/guardrailFindings";
import type { AgentActionCatalogEntry, GuardrailPolicy, MyDataKind, PolicyTemplate } from "@/lib/types/guardrailPolicies";
import { baseApi } from "./baseApi";

/** Accepts a bare array or an object wrapping it under one of `keys` (list endpoints vary). */
export function unwrapList<T>(response: unknown, keys: string[]): T[] {
	if (Array.isArray(response)) return response as T[];
	if (response && typeof response === "object") {
		for (const key of keys) {
			const value = (response as Record<string, unknown>)[key];
			if (Array.isArray(value)) return value as T[];
		}
	}
	return [];
}

/** Query parameters without the unset filters. */
export function findingParams(f: FindingFilter): Record<string, string | number | boolean> {
	return Object.fromEntries(Object.entries(f).filter(([, v]) => v !== undefined && v !== "")) as Record<string, string | number | boolean>;
}

interface Approval {
	id: string;
	remaining_ms: number;
	request: {
		policy: string;
		target: string;
		agent?: string;
		session?: string;
		reason: string;
		calls: { name: string; arguments: unknown }[];
	};
}

const recordPath = (permissions?: boolean) => (permissions ? "/permissions/decisions" : "/guardrails/content/findings");
export const guardrailsApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getPermissionApprovals: builder.query<{ enabled: boolean; pending: Approval[] }, void>({
			query: () => ({ url: "/permissions/approvals" }),
			keepUnusedDataFor: 0,
		}),
		resolvePermissionApproval: builder.mutation<unknown, { id: string; approve: boolean }>({
			query: ({ id, approve }) => ({ url: `/permissions/approvals/${id}`, method: "PUT", body: { approve } }),
		}),
		getPermissionPolicies: builder.query<GuardrailPolicy[], void>({
			query: () => ({ url: "/permissions/policies" }),
			transformResponse: (response: unknown) => unwrapList<GuardrailPolicy>(response, ["policies", "data"]),
			providesTags: ["GuardrailPolicies"],
		}),
		// Saved by name: the same name replaces the policy.
		savePermissionPolicy: builder.mutation<GuardrailPolicy, GuardrailPolicy>({
			query: (body) => ({ url: `/permissions/policies/${encodeURIComponent(body.name)}`, method: "PUT", body }),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		renamePermissionPolicy: builder.mutation<GuardrailPolicy, { originalName: string; policy: GuardrailPolicy }>({
			query: ({ originalName, policy }) => ({
				url: `/permissions/policies/${encodeURIComponent(originalName)}`,
				method: "PATCH",
				body: policy,
			}),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		deletePermissionPolicy: builder.mutation<void, string>({
			query: (name) => ({ url: `/permissions/policies/${encodeURIComponent(name)}`, method: "DELETE" }),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		getGuardrailPolicies: builder.query<GuardrailPolicy[], void>({
			query: () => ({ url: "/guardrails/content/policies" }),
			transformResponse: (response: unknown) => unwrapList<GuardrailPolicy>(response, ["policies", "data"]),
			providesTags: ["GuardrailPolicies"],
		}),
		// Saved by name: the same name replaces the policy.
		saveGuardrailPolicy: builder.mutation<GuardrailPolicy, GuardrailPolicy>({
			query: (body) => ({ url: `/guardrails/content/policies/${encodeURIComponent(body.name)}`, method: "PUT", body }),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		renameGuardrailPolicy: builder.mutation<GuardrailPolicy, { originalName: string; policy: GuardrailPolicy }>({
			query: ({ originalName, policy }) => ({
				url: `/guardrails/content/policies/${encodeURIComponent(originalName)}`,
				method: "PATCH",
				body: policy,
			}),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		deleteGuardrailPolicy: builder.mutation<void, string>({
			query: (name) => ({ url: `/guardrails/content/policies/${encodeURIComponent(name)}`, method: "DELETE" }),
			invalidatesTags: ["GuardrailPolicies"],
		}),
		/** The built-in destructive-command catalog of the agent-action detector. */
		getAgentActionCatalog: builder.query<AgentActionCatalogEntry[], void>({
			query: () => ({ url: "/guardrails/agent-action/catalog" }),
			transformResponse: (response: unknown) => unwrapList<AgentActionCatalogEntry>(response, ["catalog", "data"]),
		}),
		/** What policies can be made from. */
		getPolicyTemplates: builder.query<PolicyTemplate[], void>({
			query: () => ({ url: "/guardrails/policy-templates" }),
			transformResponse: (response: unknown) => unwrapList<PolicyTemplate>(response, ["templates", "data"]),
		}),
		/** The kinds of personal data the privacy vault takes, with their default stand-ins. */
		getMyDataKinds: builder.query<MyDataKind[], void>({
			query: () => ({ url: "/guardrails/my-data/kinds" }),
			transformResponse: (response: unknown) => unwrapList<MyDataKind>(response, ["kinds", "data"]),
		}),
		/** What the guardrails flagged, newest first. */
		getGuardrailFindings: builder.query<{ findings: GuardrailFinding[]; count: number }, FindingFilter & { permissions?: boolean }>({
			query: ({ permissions, ...params }) => ({ url: recordPath(permissions), params: findingParams(params) }),
			transformResponse: (r: { findings?: GuardrailFinding[]; decisions?: GuardrailFinding[]; count: number }) => ({
				findings: r.decisions ?? r.findings ?? [],
				count: r.count,
			}),
			providesTags: ["GuardrailFindings"],
		}),
		reviewGuardrailFindings: builder.mutation<{ updated: number }, FindingReviewRequest & { permissions?: boolean }>({
			query: ({ permissions, ...body }) => ({ url: recordPath(permissions) + "/review", method: "POST", body }),
			invalidatesTags: ["GuardrailFindings"],
		}),
		/** The matching findings as JSON lines (text). */
		exportGuardrailFindings: builder.mutation<string, FindingFilter & { permissions?: boolean }>({
			query: ({ permissions, ...params }) => ({
				url: recordPath(permissions) + "/export",
				params: findingParams(params),
				responseHandler: "text",
			}),
		}),
		getFindingsSettings: builder.query<FindingsSettings, void>({
			query: () => ({ url: "/guardrails/findings/settings" }),
			providesTags: ["GuardrailFindingsSettings"],
		}),
		saveFindingsSettings: builder.mutation<FindingsSettings, Partial<FindingsSettings>>({
			query: (body) => ({ url: "/guardrails/findings/settings", method: "PUT", body }),
			invalidatesTags: ["GuardrailFindingsSettings"],
		}),
	}),
});

export const {
	useGetPermissionApprovalsQuery,
	useResolvePermissionApprovalMutation,
	useGetPermissionPoliciesQuery,
	useSavePermissionPolicyMutation,
	useRenamePermissionPolicyMutation,
	useDeletePermissionPolicyMutation,
	useGetGuardrailPoliciesQuery,
	useSaveGuardrailPolicyMutation,
	useRenameGuardrailPolicyMutation,
	useDeleteGuardrailPolicyMutation,
	useGetAgentActionCatalogQuery,
	useGetPolicyTemplatesQuery,
	useGetMyDataKindsQuery,
	useGetGuardrailFindingsQuery,
	useReviewGuardrailFindingsMutation,
	useExportGuardrailFindingsMutation,
	useGetFindingsSettingsQuery,
	useSaveFindingsSettingsMutation,
} = guardrailsApi;
