/**
 * Projections, the vLLM Semantic Router import and the routing rules test:
 * /api/routing/projections, /api/routing/import/vllm-sr, /api/routing/rules/test.
 */

import type { Projection, ProjectionListResponse } from "@/lib/types/projections";
import type {
	RoutingRulesTestRequest,
	RoutingRulesTestResult,
	VllmSrImportRequest,
	VllmSrImportResponse,
} from "@/lib/types/routingActions";
import { baseApi } from "./baseApi";

export const projectionsApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getProjections: builder.query<ProjectionListResponse, void>({
			query: () => ({ url: "/routing/projections", method: "GET" }),
			providesTags: ["Projections"],
		}),
		createProjection: builder.mutation<Projection, Projection>({
			query: (body) => ({ url: "/routing/projections", method: "POST", body }),
			transformResponse: (response: { projection: Projection }) => response.projection,
			invalidatesTags: ["Projections"],
		}),
		updateProjection: builder.mutation<Projection, { name: string; data: Partial<Omit<Projection, "name">> }>({
			query: ({ name, data }) => ({ url: `/routing/projections/${encodeURIComponent(name)}`, method: "PUT", body: data }),
			transformResponse: (response: { projection: Projection }) => response.projection,
			invalidatesTags: ["Projections"],
		}),
		deleteProjection: builder.mutation<void, string>({
			query: (name) => ({ url: `/routing/projections/${encodeURIComponent(name)}`, method: "DELETE" }),
			invalidatesTags: ["Projections"],
		}),
		// A dry run writes nothing; applying replaces what an earlier import under the same name created.
		importVllmSr: builder.mutation<VllmSrImportResponse, VllmSrImportRequest>({
			query: (body) => ({ url: "/routing/import/vllm-sr", method: "POST", body }),
			invalidatesTags: (result) => (result?.applied ? ["Signals", "Projections", "RoutingRules"] : []),
		}),
		// Evaluates the routing rules for a sample request without sending it.
		testRoutingRules: builder.mutation<RoutingRulesTestResult, RoutingRulesTestRequest>({
			query: (body) => ({ url: "/routing/rules/test", method: "POST", body }),
		}),
	}),
});

export const {
	useGetProjectionsQuery,
	useCreateProjectionMutation,
	useUpdateProjectionMutation,
	useDeleteProjectionMutation,
	useImportVllmSrMutation,
	useTestRoutingRulesMutation,
} = projectionsApi;
