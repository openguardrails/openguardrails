// Adaptive routing: settings, live state, held keys, dashboard history and incidents.
import { baseApi } from "@/lib/store/apis/baseApi";
import type {
	AdaptiveRoutingConfig,
	AdaptiveRoutingState,
	DashboardParams,
	DashboardResponse,
	HoldView,
	IncidentDetail,
	IncidentsParams,
	IncidentsResponse,
	ReleaseRequest,
	ScoreParams,
	ScorePoint,
} from "@/lib/types/adaptiveRouting";

/** Drops empty values so they are not sent as `?provider=`. */
function clean<T extends object>(params: T): Record<string, string | number | boolean> {
	const out: Record<string, string | number | boolean> = {};
	for (const [k, v] of Object.entries(params)) {
		if (v === undefined || v === null || v === "" || v === false) continue;
		out[k] = v as string | number | boolean;
	}
	return out;
}

export const adaptiveRoutingApi = baseApi.injectEndpoints({
	overrideExisting: false,
	endpoints: (builder) => ({
		getAdaptiveRoutingConfig: builder.query<AdaptiveRoutingConfig, void>({
			query: () => "/adaptive-routing/config",
			providesTags: ["LoadBalancerConfig"],
		}),
		updateAdaptiveRoutingConfig: builder.mutation<AdaptiveRoutingConfig, AdaptiveRoutingConfig>({
			query: (body) => ({ url: "/adaptive-routing/config", method: "PUT", body }),
			invalidatesTags: ["LoadBalancerConfig", "LoadBalancerHistory"],
		}),
		getAdaptiveRoutingState: builder.query<AdaptiveRoutingState, void>({
			query: () => "/adaptive-routing/state",
			providesTags: ["LoadBalancerHistory"],
		}),
		getAdaptiveRoutingHolds: builder.query<{ holds: HoldView[] }, void>({
			query: () => "/adaptive-routing/holds",
			providesTags: ["LoadBalancerHistory"],
		}),
		releaseAdaptiveRoutingHolds: builder.mutation<{ released: number; message: string }, ReleaseRequest>({
			query: (body) => ({ url: "/adaptive-routing/conditions/clear", method: "POST", body }),
			invalidatesTags: ["LoadBalancerHistory"],
		}),
		getAdaptiveRoutingDashboard: builder.query<DashboardResponse, DashboardParams>({
			query: (params) => ({ url: "/adaptive-routing/dashboard", params: clean(params) }),
			providesTags: ["LoadBalancerHistory"],
		}),
		getAdaptiveRoutingScore: builder.query<{ points: ScorePoint[] }, ScoreParams>({
			query: (params) => ({ url: "/adaptive-routing/score", params: clean(params) }),
			providesTags: ["LoadBalancerHistory"],
		}),
		getAdaptiveRoutingIncidents: builder.query<IncidentsResponse, IncidentsParams>({
			query: (params) => ({ url: "/adaptive-routing/incidents", params: clean(params) }),
			providesTags: ["LoadBalancerHistory"],
		}),
		getAdaptiveRoutingIncident: builder.query<IncidentDetail, string>({
			query: (id) => `/adaptive-routing/incidents/${encodeURIComponent(id)}`,
			providesTags: ["LoadBalancerHistory"],
		}),
	}),
});

export const {
	useGetAdaptiveRoutingConfigQuery,
	useUpdateAdaptiveRoutingConfigMutation,
	useGetAdaptiveRoutingStateQuery,
	useGetAdaptiveRoutingHoldsQuery,
	useReleaseAdaptiveRoutingHoldsMutation,
	useGetAdaptiveRoutingDashboardQuery,
	useGetAdaptiveRoutingScoreQuery,
	useGetAdaptiveRoutingIncidentsQuery,
	useGetAdaptiveRoutingIncidentQuery,
} = adaptiveRoutingApi;
