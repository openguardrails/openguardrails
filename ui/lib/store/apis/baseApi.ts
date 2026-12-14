import i18n from "@/lib/i18n";
import { OpenGuardrailsErrorResponse } from "@/lib/types/config";
import { getApiBaseUrl } from "@/lib/utils/port";
import { createBaseQueryWithRefresh } from "@enterprise/lib/store/utils/baseQueryWithRefresh";
import { clearOAuthStorage } from "@enterprise/lib/store/utils/tokenManager";
import { getViewAsUserId } from "@/lib/store/utils/viewAs";
import { createApi, fetchBaseQuery } from "@reduxjs/toolkit/query/react";
import { toast } from "sonner";
import { getActiveTempToken, getSuppressGlobal401 } from "./tempToken";
import { getCurrentAppPath, stripBasePath } from "@/lib/utils/basePath";
import { buildLoginHref } from "@/lib/utils/loginGoto";

// Auth tokens are now stored in HTTP-only cookies (set by server)
// No client-side token needed — handled by credentials: "include"
export const getTokenFromStorage = (): Promise<string | null> => {
	return Promise.resolve(null);
};

// No-op: auth relies on HTTPOnly cookies set by the server.
export const setAuthToken = (_token: string | null) => {};

// Helper function to clear all auth-related storage
export const clearAuthStorage = () => {
	if (typeof window === "undefined") {
		return;
	}
	try {
		// Clear traditional auth token
		localStorage.removeItem("ogr-auth-token");

		// Clear OAuth tokens held by the token manager
		clearOAuthStorage();
	} catch (error) {
		console.error("Error clearing auth storage:", error);
	}
};

// Define the base query with authentication headers
const baseQuery = fetchBaseQuery({
	baseUrl: getApiBaseUrl(),
	credentials: "include",
	prepareHeaders: async (headers, { arg }) => {
		// Skip the JSON default for multipart/FormData uploads so the browser
		// can set Content-Type with the multipart boundary itself (e.g. uploadSkillFile).
		const isFormData = arg !== null && typeof arg === "object" && arg.body instanceof FormData;
		if (!isFormData && !headers.has("Content-Type")) {
			headers.set("Content-Type", "application/json");
		}
		// Automatically include token from localStorage in Authorization header
		const token = await getTokenFromStorage();
		if (token) {
			headers.set("Authorization", `Bearer ${token}`);
		}
		// Attach a temp token when a TempTokenScope wrapper is mounted. The
		// dashboard cookie (if present) still takes precedence on the server
		// side; the temp token is the fallback that rescues unauthenticated
		// browsers visiting a scoped page.
		const tempToken = getActiveTempToken();
		if (tempToken) {
			headers.set("X-OGR-Temp-Token", tempToken);
		}
		// While an admin views the gateway as another user, every call reads as that user.
		const viewAsUserId = getViewAsUserId();
		if (viewAsUserId) {
			headers.set("X-OGR-View-As", viewAsUserId);
		}
		return headers;
	},
});

// Wrap base query with the token refresh logic (a passthrough: sessions are cookies)
const baseQueryWithRefresh = createBaseQueryWithRefresh(baseQuery);

// Enhanced base query with error handling
const baseQueryWithErrorHandling: typeof baseQueryWithRefresh = async (args: any, api: any, extraOptions: any) => {
	// First apply refresh logic
	const result = await baseQueryWithRefresh(args, api, extraOptions);

	// Then handle other error types
	if (result.error) {
		const error = result.error as any;

		// Handle 401: no refresh is available, so sign in again
		if (error?.status === 401) {
			// When a TempTokenScope wrapper is active, the wrapped page handles
			// its own 401 display (an "invalid/expired link" view). Skip the
			// global redirect so the user stays on the page they opened.
			if (getSuppressGlobal401()) {
				return result;
			}
			clearAuthStorage();
			if (typeof window !== "undefined" && !stripBasePath(window.location.pathname).includes("/login")) {
				const goto = getCurrentAppPath();
				window.location.href = buildLoginHref(goto);
			}
			return result;
		}

		// Handle specific error types
		if (error?.status === "FETCH_ERROR") {
			// Network error
			return {
				...result,
				error: {
					...error,
					data: {
						error: {
							message: i18n.t("apiErrors.networkUnreachable"),
						},
					},
				},
			};
		}

		// Handle other errors with proper OpenGuardrailsErrorResponse format
		if (error?.data) {
			const errorData = error.data as OpenGuardrailsErrorResponse;
			if (errorData.error?.message) {
				return result;
			}
		}

		// Fallback error message
		return {
			...result,
			error: {
				...error,
				data: {
					error: {
						message: i18n.t("apiErrors.unexpected"),
					},
				},
			},
		};
	}

	return result;
};

// Create the base API
export const baseApi = createApi({
	reducerPath: "api",
	baseQuery: baseQueryWithErrorHandling,
	tagTypes: [
		"Datasheet",
		"Logs",
		"MCPLogs",
		"Providers",
		"MCPClients",
		"MCPClientOpenAPISpec",
		"Config",
		"CacheConfig",
		"VirtualKeys",
		"Teams",
		"Customers",
		"Budgets",
		"RateLimits",
		"UsageStats",
		"DebugStats",
		"HealthCheck",
		"DBKeys",
		"ProviderKeys",
		"Models",
		"BaseModels",
		"ModelConfigs",
		"ProviderGovernance",
		"Plugins",
		"SCIMProviders",
		"User",
		"Guardrails",
		"Sandboxes",
		"GuardrailPolicies",
		"GuardrailFindings",
		"GuardrailFindingsSettings",
		"ClusterNodes",
		"ClusterMetrics",
		"ClusterIncidents",
		"ClusterMonitorConfig",
		"ClusterStorage",
		"Cluster",
		"ClusterDiagnostics",
		"Users",
		"Roles",
		"Resources",
		"Operations",
		"Permissions",
		"APIKeys",
		"OAuth2Config",
		"RoutingRules",
		"Signals",
		"Projections",
		"RoutingLearning",
		"RoutingOutcomes",
		"ResponsesStore",
		"PricingOverrides",
		"MCPToolGroups",
		"VirtualMCPs",
		"AuditLogs",
		"UserGovernance",
		"LargePayloadConfig",
		"LoadBalancerConfig",
		"LoadBalancerHistory",
		"Sessions",
		"AccessProfiles",
		// The profile a team, business unit or customer holds. Separate from AccessProfiles so
		// attaching to one entity does not refetch every template list on the page.
		"EntityAccessProfiles",
		"Projects",
		"BusinessUnits",
		"AuthType",
		"MCPSessions",
		"MCPPerUserHeaderCredentials",
		"MCPLibrary",
		"ComplexityAnalyzerConfig",
		"ModelRouters",
		"Skills",
		"OAuth2Grants",
		"IDJAGClients",
		"WorkloadIdentities",
		"UserAgentMappings",
		"Branding",
		"Devices",
		"CircuitBreakerPolicies",
		"CircuitBreakerState",
		"AlertChannels",
		"AlertRules",
		"AlertHistory",
		"WebhookEndpoints",
		"WebhookDeliveries",
		"EdgeApps",
		"EdgeMCPServers",
		"EdgeConfig",
		"Notifications",
		"RSSFeeds",
		"RSSItems",
		"RSSSettings",
		"SidekiqJobs",
		"Agents",
		"AgentLogs",
		"Relays",
		"RelayLogs",
	],
	endpoints: () => ({}),
});

export const getErrorCode = (error: unknown): string | undefined => {
	if (typeof error !== "object" || !error || !("data" in error)) {
		return undefined;
	}
	const data = (error as { data?: OpenGuardrailsErrorResponse }).data;
	return typeof data?.error?.code === "string" ? data.error.code : undefined;
};

// Helper function to extract error message from RTK Query error
export const getErrorMessage = (error: unknown): string => {
	if (error === undefined || error === null) {
		return "An unexpected error occurred";
	}
	if (error instanceof Error) {
		return error.message;
	}
	if (
		typeof error === "object" &&
		error &&
		"data" in error &&
		error.data &&
		typeof error.data === "object" &&
		"error" in error.data &&
		error.data.error &&
		typeof error.data.error === "object" &&
		"message" in error.data.error &&
		typeof error.data.error.message === "string"
	) {
		return error.data.error.message.charAt(0).toUpperCase() + error.data.error.message.slice(1);
	}
	if (typeof error === "object" && error && "message" in error && typeof error.message === "string") {
		return error.message;
	}
	return "An unexpected error occurred";
};
