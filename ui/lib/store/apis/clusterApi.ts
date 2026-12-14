// Clustering: status, members, diagnostics and the read-only cluster config.
import { baseApi } from "@/lib/store/apis/baseApi";
import type {
	ClusterConfigResponse,
	ClusterDiagnostics,
	ClusterNodesResponse,
	ClusterProbeResult,
	ClusterStatus,
} from "@/lib/types/cluster";

export const clusterApi = baseApi.injectEndpoints({
	overrideExisting: false,
	endpoints: (builder) => ({
		getClusterStatus: builder.query<ClusterStatus, void>({
			query: () => "/cluster/status",
			providesTags: ["Cluster"],
		}),
		getClusterNodes: builder.query<ClusterNodesResponse, void>({
			query: () => "/cluster/nodes",
			providesTags: ["Cluster", "ClusterNodes"],
		}),
		getClusterDiagnostics: builder.query<ClusterDiagnostics, void>({
			query: () => "/cluster/diagnostics",
			providesTags: ["ClusterDiagnostics"],
		}),
		runClusterDiagnostics: builder.mutation<ClusterProbeResult, void>({
			query: () => ({ url: "/cluster/diagnostics", method: "POST" }),
			invalidatesTags: ["ClusterDiagnostics"],
		}),
		getClusterConfig: builder.query<ClusterConfigResponse, void>({
			query: () => "/cluster/config",
			providesTags: ["Cluster"],
		}),
	}),
});

export const {
	useGetClusterStatusQuery,
	useGetClusterNodesQuery,
	useGetClusterDiagnosticsQuery,
	useRunClusterDiagnosticsMutation,
	useGetClusterConfigQuery,
} = clusterApi;
