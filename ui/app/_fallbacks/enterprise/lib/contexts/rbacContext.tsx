import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import { useGetMyPermissionsQuery } from "@enterprise/lib/store/apis/orgApi";
import { createContext, useCallback, useContext, useMemo } from "react";

// RBAC Resource Names (must match backend definitions)
export enum RbacResource {
	GuardrailsConfig = "GuardrailsConfig",
	GuardrailsProviders = "GuardrailsProviders",
	GuardrailRules = "GuardrailRules",
	UserProvisioning = "UserProvisioning",
	Cluster = "Cluster",
	Settings = "Settings",
	Users = "Users",
	Logs = "Logs",
	Observability = "Observability",
	Dashboard = "Dashboard",
	VirtualKeys = "VirtualKeys",
	ModelProvider = "ModelProvider",
	Plugins = "Plugins",
	MCPGateway = "MCPGateway",
	AgentGateway = "AgentGateway",
	AgentLogs = "AgentLogs",
	Relays = "Relays",
	RelayLogs = "RelayLogs",
	MCPToolGroups = "MCPToolGroups",
	VirtualMCPs = "VirtualMCPs",
	MCPLogs = "MCPLogs",
	AdaptiveRouter = "AdaptiveRouter",
	AuditLogs = "AuditLogs",
	Customers = "Customers",
	BusinessUnits = "BusinessUnits",
	Teams = "Teams",
	RBAC = "RBAC",
	Governance = "Governance",
	RoutingRules = "RoutingRules",
	Routers = "Routers",
	AccessProfiles = "AccessProfiles",
	Projects = "Projects",
	APIKeys = "APIKeys",
	Inference = "Inference",
	Metrics = "Metrics",
	FeatureFlags = "FeatureFlags",
	CircuitBreaker = "CircuitBreaker",
	Devices = "Devices",
	Inventory = "Inventory",
	EdgeConfig = "EdgeConfig",
	SkillsRepository = "SkillsRepository",
	Notifications = "Notifications",
	BackgroundJobs = "BackgroundJobs",
	Alerting = "Alerting",
	Datasheet = "Datasheet",
	Sandboxes = "Sandboxes",
	SandboxConfig = "SandboxConfig",
}

// RBAC Operation Names (must match backend definitions)
export enum RbacOperation {
	Read = "Read",
	View = "View",
	Create = "Create",
	Update = "Update",
	Delete = "Delete",
	Reveal = "Reveal",
	Download = "Download",
	CreateStandalone = "CreateStandalone",
	ViewAs = "ViewAs",
}

interface RbacContextType {
	isAllowed: (resource: RbacResource, operation: RbacOperation) => boolean;
	permissions: Record<string, Record<string, boolean>>;
	isLoading: boolean;
	refetch: () => void;
}

const allowAll: RbacContextType = {
	isAllowed: () => true,
	permissions: {},
	isLoading: false,
	refetch: () => {},
};

const RbacContext = createContext<RbacContextType | null>(null);

/**
 * Permissions of the signed-in user (or the user being viewed as), from
 * GET /api/governance/users/me/permissions. With dashboard auth off, or for the
 * local admin, everything is allowed. Signed-out visitors are not probed: the
 * pages they reach answer 401 and send them to the login page anyway.
 *
 * The server enforces every permission; this only shapes what the dashboard offers.
 */
export function RbacProvider({ children }: { children: React.ReactNode }) {
	const { data: auth, isLoading: authLoading } = useIsAuthEnabledQuery();
	const probe = !!auth?.is_auth_enabled && !!auth?.has_valid_token;
	const { data, isLoading, isError, refetch } = useGetMyPermissionsQuery(undefined, { skip: !probe });
	const permissions = useMemo(() => data?.permissions ?? {}, [data]);
	const unrestricted = !probe || isError || !!data?.is_local_admin;
	const isAllowed = useCallback(
		(resource: RbacResource, operation: RbacOperation) => unrestricted || !!permissions[resource]?.[operation],
		[unrestricted, permissions],
	);
	const value = useMemo<RbacContextType>(
		() => ({
			isAllowed,
			permissions,
			isLoading: authLoading || (probe && isLoading),
			refetch: () => {
				if (probe) void refetch();
			},
		}),
		[isAllowed, permissions, authLoading, probe, isLoading, refetch],
	);
	return <RbacContext.Provider value={value}>{children}</RbacContext.Provider>;
}

/** Whether the current user may perform `operation` on `resource`. */
export function useRbac(resource: RbacResource, operation: RbacOperation): boolean {
	const ctx = useContext(RbacContext);
	return ctx ? ctx.isAllowed(resource, operation) : true;
}

/** The full RBAC context (allow-all outside the provider). */
export function useRbacContext(): RbacContextType {
	return useContext(RbacContext) ?? allowAll;
}
