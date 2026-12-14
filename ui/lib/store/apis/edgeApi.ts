import {
	CreateEdgeTokenRequest,
	EdgeCA,
	EdgeCARequest,
	EdgeCatalogEntry,
	EdgeDecision,
	EdgeDevice,
	EdgeEnrollmentToken,
	EdgeNewCA,
	EdgeSettings,
} from "@/lib/types/edge";
import { baseApi } from "./baseApi";

export const edgeApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getEdgeSettings: builder.query<EdgeSettings, void>({
			query: () => ({ url: "/edge/config" }),
			providesTags: ["EdgeApps"],
		}),
		updateEdgeSettings: builder.mutation<EdgeSettings, EdgeSettings>({
			query: (body) => ({ url: "/edge/config", method: "PUT", body }),
			invalidatesTags: ["EdgeApps"],
		}),
		getEdgeCA: builder.query<EdgeCA, void>({
			query: () => ({ url: "/edge/ca" }),
			providesTags: ["EdgeApps"],
		}),
		generateEdgeCA: builder.mutation<EdgeNewCA, EdgeCARequest>({
			query: (body) => ({ url: "/edge/ca", method: "POST", body }),
			invalidatesTags: ["EdgeApps"],
		}),
		getEdgeApps: builder.query<{ apps: EdgeCatalogEntry[] }, void>({
			query: () => ({ url: "/edge/apps" }),
			providesTags: ["EdgeMCPServers"],
		}),
		getEdgeMCPServers: builder.query<{ mcp_servers: EdgeCatalogEntry[] }, void>({
			query: () => ({ url: "/edge/mcp-servers" }),
			providesTags: ["EdgeMCPServers"],
		}),
		decideEdge: builder.mutation<void, EdgeDecision>({
			query: (body) => ({ url: "/edge/approvals", method: "POST", body }),
			invalidatesTags: ["EdgeMCPServers", "Devices"],
		}),
		getEdgeDevices: builder.query<{ devices: EdgeDevice[] }, void>({
			query: () => ({ url: "/edge/devices" }),
			providesTags: ["Devices"],
		}),
		revokeEdgeDevice: builder.mutation<void, string>({
			query: (id) => ({ url: `/edge/devices/${encodeURIComponent(id)}`, method: "DELETE" }),
			invalidatesTags: ["Devices"],
		}),
		getEdgeTokens: builder.query<{ enrollment_tokens: EdgeEnrollmentToken[] }, void>({
			query: () => ({ url: "/edge/enrollment-tokens" }),
			providesTags: ["Devices"],
		}),
		createEdgeToken: builder.mutation<{ enrollment_token: EdgeEnrollmentToken; token: string }, CreateEdgeTokenRequest>({
			query: (body) => ({ url: "/edge/enrollment-tokens", method: "POST", body }),
			invalidatesTags: ["Devices"],
		}),
		deleteEdgeToken: builder.mutation<void, string>({
			query: (id) => ({ url: `/edge/enrollment-tokens/${encodeURIComponent(id)}`, method: "DELETE" }),
			invalidatesTags: ["Devices"],
		}),
	}),
});

export const {
	useGetEdgeSettingsQuery,
	useUpdateEdgeSettingsMutation,
	useGetEdgeCAQuery,
	useGenerateEdgeCAMutation,
	useGetEdgeAppsQuery,
	useGetEdgeMCPServersQuery,
	useDecideEdgeMutation,
	useGetEdgeDevicesQuery,
	useRevokeEdgeDeviceMutation,
	useGetEdgeTokensQuery,
	useCreateEdgeTokenMutation,
	useDeleteEdgeTokenMutation,
} = edgeApi;
