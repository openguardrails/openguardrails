import {
	BadgeCheck,
	BookOpenText,
	BookUser,
	Bot,
	BoxIcon,
	Boxes,
	BrainCircuit,
	Building,
	Building2,
	ChartColumnBig,
	ChevronsLeftRightEllipsis,
	CircuitBoard,
	Construction,
	DatabaseZap,
	FileSpreadsheet,
	Gavel,
	GitCompareArrows,
	Globe,
	Hexagon,
	History,
	House,
	KeyRound,
	Landmark,
	LaptopMinimalCheck,
	LayoutGrid,
	Logs,
	Megaphone,
	Network,
	Palette,
	Plug,
	Puzzle,
	ScrollText,
	Server,
	Settings,
	Settings2Icon,
	ShieldCheck,
	Shuffle,
	Radar,
	Sigma,
	Siren,
	SlidersHorizontal,
	Split,
	SquareKanban,
	SquareTerminal,
	Telescope,
	ToolCase,
	TrendingUp,
	TriangleAlert,
	UserRoundCheck,
	Users,
	Wallet,
	WalletCards,
	Waypoints,
	Webhook,
} from "lucide-react";

import { useGetCoreConfigQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { useMemo } from "react";
import { useTranslation } from "react-i18next";
import i18n from "@/lib/i18n";

import type { NavItem } from "./navItem";

export { getNavItemHref, type NavItem } from "./navItem";

// Custom MCP Icon Component
export const MCPIcon = ({ className, label }: { className?: string; label?: string }) => {
	const resolvedLabel = label ?? i18n.t("sidebar.mcpIconTitle", { ns: "shell" });
	return (
		<svg
			className={className}
			fill="currentColor"
			fillRule="evenodd"
			height="1em"
			style={{ flex: "none", lineHeight: 1 }}
			viewBox="0 0 24 24"
			width="1em"
			xmlns="http://www.w3.org/2000/svg"
			aria-label={resolvedLabel}
		>
			<title>{resolvedLabel}</title>
			<path d="M15.688 2.343a2.588 2.588 0 00-3.61 0l-9.626 9.44a.863.863 0 01-1.203 0 .823.823 0 010-1.18l9.626-9.44a4.313 4.313 0 016.016 0 4.116 4.116 0 011.204 3.54 4.3 4.3 0 013.609 1.18l.05.05a4.115 4.115 0 010 5.9l-8.706 8.537a.274.274 0 000 .393l1.788 1.754a.823.823 0 010 1.18.863.863 0 01-1.203 0l-1.788-1.753a1.92 1.92 0 010-2.754l8.706-8.538a2.47 2.47 0 000-3.54l-.05-.049a2.588 2.588 0 00-3.607-.003l-7.172 7.034-.002.002-.098.097a.863.863 0 01-1.204 0 .823.823 0 010-1.18l7.273-7.133a2.47 2.47 0 00-.003-3.537z" />
			<path d="M14.485 4.703a.823.823 0 000-1.18.863.863 0 00-1.204 0l-7.119 6.982a4.115 4.115 0 000 5.9 4.314 4.314 0 006.016 0l7.12-6.982a.823.823 0 000-1.18.863.863 0 00-1.204 0l-7.119 6.982a2.588 2.588 0 01-3.61 0 2.47 2.47 0 010-3.54l7.12-6.982z" />
		</svg>
	);
};

/**
 * The workspace navigation tree, with `hasAccess` resolved against the caller's RBAC
 * permissions and feature flags. The sidebar and the command palette both render from
 * this, so a page added here shows up in both.
 */
/**
 * Bifrost OSS pages whose backend is not ported to the OpenGuardrails Rust
 * gateway yet. They are hidden so nobody lands on a broken page; remove an
 * entry here when its API ships.
 */
const NOT_YET_PORTED = new Set<string>([
	"/workspace/oauth-grants",
	"/workspace/config/gateways",
	// Bifrost features with no OpenGuardrails backend yet; their pages are placeholders.
	"/workspace/circuit-breaker",
	"/workspace/alerting",
	// The gateway stores the global proxy settings but does not apply them to outbound requests yet.
	"/workspace/config/proxy",
]);

/**
 * Pages for running OpenGuardrails across an organization: people and their
 * permissions, clusters, white-labelling. A builder's own
 * machine (deployment_mode "builder") does not show them; the pages stay
 * reachable by URL, and switching to enterprise brings them back.
 */
export const ENTERPRISE_ONLY = new Set<string>([
	"/workspace/governance/org-chart",
	"/workspace/governance/users",
	"/workspace/governance/teams",
	"/workspace/governance/business-units",
	"/workspace/governance/customers",
	"/workspace/scim",
	"/workspace/governance/rbac",
	"/workspace/governance/access-profiles",
	"/workspace/governance/projects",
	"/workspace/audit-logs",
	"/workspace/cluster",
	"/workspace/config/branding",
]);

function withoutHidden(items: NavItem[], hidden: Set<string>): NavItem[] {
	return items
		.filter((item) => !hidden.has(item.url))
		.map((item) => (item.subItems ? { ...item, subItems: withoutHidden(item.subItems, hidden) } : item));
}

export function useNavItems(): NavItem[] {
	const { t } = useTranslation("shell");
	const hasLogsAccess = useRbac(RbacResource.Logs, RbacOperation.View);
	const hasObservabilityAccess = useRbac(RbacResource.Observability, RbacOperation.View);
	// Alerting is currently surfaced under the existing governance permission
	// until enterprise alerting gets its own RBAC resource.
	const hasAlertingAccess = useRbac(RbacResource.Governance, RbacOperation.View);
	const hasDashboardAccess = useRbac(RbacResource.Dashboard, RbacOperation.View);
	const hasModelProvidersAccess = useRbac(RbacResource.ModelProvider, RbacOperation.View);
	const hasDatasheetAccess = useRbac(RbacResource.Datasheet, RbacOperation.View);
	const hasMCPGatewayAccess = useRbac(RbacResource.MCPGateway, RbacOperation.View);
	const hasAgentGatewayAccess = useRbac(RbacResource.AgentGateway, RbacOperation.View);
	const hasAgentLogsAccess = useRbac(RbacResource.AgentLogs, RbacOperation.View);
	const hasRelaysAccess = useRbac(RbacResource.Relays, RbacOperation.View);
	const hasRelayLogsAccess = useRbac(RbacResource.RelayLogs, RbacOperation.View);
	const hasVirtualMCPsAccess = useRbac(RbacResource.VirtualMCPs, RbacOperation.View);
	const hasMCPLogsAccess = useRbac(RbacResource.MCPLogs, RbacOperation.View);
	const hasPluginsAccess = useRbac(RbacResource.Plugins, RbacOperation.View);
	const hasUsersAccess = useRbac(RbacResource.Users, RbacOperation.View);
	const hasUserProvisioningAccess = useRbac(RbacResource.UserProvisioning, RbacOperation.View);
	const hasAuditLogsAccess = useRbac(RbacResource.AuditLogs, RbacOperation.View);
	const hasCustomersAccess = useRbac(RbacResource.Customers, RbacOperation.View);
	const hasTeamsAccess = useRbac(RbacResource.Teams, RbacOperation.View);
	const hasBusinessUnitsAccess = useRbac(RbacResource.BusinessUnits, RbacOperation.View);
	const hasRbacAccess = useRbac(RbacResource.RBAC, RbacOperation.View);
	const hasVirtualKeysAccess = useRbac(RbacResource.VirtualKeys, RbacOperation.View);
	const hasGovernanceLegacyAccess = useRbac(RbacResource.Governance, RbacOperation.View);
	const hasRoutingRulesAccess = useRbac(RbacResource.RoutingRules, RbacOperation.View);
	const hasRoutersAccess = useRbac(RbacResource.Routers, RbacOperation.View);
	const canReviewCalls = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Update);
	const hasGuardrailsConfigAccess = useRbac(RbacResource.GuardrailsConfig, RbacOperation.View);
	const hasCircuitBreakerAccess = useRbac(RbacResource.CircuitBreaker, RbacOperation.View);
	const hasClusterConfigAccess = useRbac(RbacResource.Cluster, RbacOperation.View);
	const isAdaptiveRoutingAllowed = useRbac(RbacResource.AdaptiveRouter, RbacOperation.View);
	const hasSettingsAccess = useRbac(RbacResource.Settings, RbacOperation.View);
	const hasAPIKeyAccess = useRbac(RbacResource.APIKeys, RbacOperation.View);
	const hasSkillsRepositoryAccess = useRbac(RbacResource.SkillsRepository, RbacOperation.View);
	const hasDevicesAccess = useRbac(RbacResource.Devices, RbacOperation.View);
	const hasInventoryAccess = useRbac(RbacResource.Inventory, RbacOperation.View);
	const hasEdgeConfigAccess = useRbac(RbacResource.EdgeConfig, RbacOperation.View);
	const hasSandboxes = useRbac(RbacResource.Sandboxes, RbacOperation.View);
	const hasAnyEdgeControlAccess = hasDevicesAccess || hasInventoryAccess || hasEdgeConfigAccess;
	const hasAccessProfilesAccess = useRbac(RbacResource.AccessProfiles, RbacOperation.View);
	const hasProjectsAccess = useRbac(RbacResource.Projects, RbacOperation.View);
	const hasAnyGovernanceAccess =
		hasVirtualKeysAccess ||
		hasTeamsAccess ||
		hasUsersAccess ||
		hasCustomersAccess ||
		hasBusinessUnitsAccess ||
		hasRbacAccess ||
		hasAccessProfilesAccess ||
		hasProjectsAccess ||
		hasGovernanceLegacyAccess;
	const { data: coreConfig } = useGetCoreConfigQuery({});
	const isDbConnected = coreConfig?.is_db_connected ?? false;

	const items = useMemo(
		() => [
			{
				id: "home",
				title: t("nav.home"),
				url: "/workspace/home",
				icon: House,
				description: t("navDesc.home"),
				hasAccess: true,
			},
			{
				id: "permissions",
				title: t("nav.permissions"),
				url: "/workspace/permissions",
				icon: KeyRound,
				hasAccess: hasGuardrailsConfigAccess,
				subItems: [
					{
						id: "permissions.policies",
						title: t("nav.permissionPolicies"),
						url: "/workspace/permissions",
						icon: ShieldCheck,
						hasAccess: hasGuardrailsConfigAccess,
					},
					{
						id: "permissions.approvals",
						title: t("nav.permissionApprovals"),
						url: "/workspace/permissions/approvals",
						icon: BadgeCheck,
						hasAccess: hasGuardrailsConfigAccess && canReviewCalls,
					},
					{
						id: "permissions.decisions",
						title: t("nav.permissionDecisions"),
						url: "/workspace/permissions/decisions",
						icon: History,
						hasAccess: hasGuardrailsConfigAccess && hasLogsAccess,
					},
				],
			},
			{
				id: "guardrails",
				title: t("nav.guardrails"),
				url: "/workspace/guardrails",
				icon: Construction,
				hasAccess: hasGuardrailsConfigAccess,
				subItems: [
					{
						id: "guardrails.policies",
						title: t("nav.guardrailPolicies"),
						url: "/workspace/guardrails",
						icon: ShieldCheck,
						hasAccess: hasGuardrailsConfigAccess,
					},
					{
						id: "guardrails.findings",
						title: t("nav.guardrailFindings"),
						url: "/workspace/guardrails/findings",
						icon: TriangleAlert,
						description: t("navDesc.guardrailFindings"),
						hasAccess: hasGuardrailsConfigAccess && hasLogsAccess,
					},
				],
			},
			{
				id: "sandboxes",
				title: t("nav.sandboxes"),
				description: t("navDesc.sandboxes"),
				url: "/workspace/sandboxes",
				icon: BoxIcon,
				hasAccess: hasSandboxes,
				subItems: [
					{
						id: "sandboxes.instances",
						title: t("nav.sandboxInstances"),
						url: "/workspace/sandboxes",
						icon: Boxes,
						hasAccess: hasSandboxes,
					},
					{
						id: "sandboxes.templates",
						title: t("nav.sandboxTemplates"),
						url: "/workspace/sandboxes/templates",
						icon: LayoutGrid,
						hasAccess: hasSandboxes,
					},
					{
						id: "sandboxes.runtimes",
						title: t("nav.sandboxRuntimes"),
						url: "/workspace/sandboxes/runtimes",
						icon: Server,
						hasAccess: hasSandboxes,
					},
					{ id: "sandboxes.network", title: t("nav.network"), url: "/workspace/sandboxes/network", icon: Network, hasAccess: hasSandboxes },
					{
						id: "sandboxes.settings",
						title: t("nav.sandboxSettings"),
						url: "/workspace/sandboxes/settings",
						icon: Settings,
						hasAccess: hasSandboxes,
					},
				],
			},
			{
				id: "edge-control",
				title: t("nav.edgeControl"),
				description: t("navDesc.edgeControl"),
				url: "/workspace/edge-control",
				icon: Hexagon,
				hasAccess: hasAnyEdgeControlAccess,
				subItems: [
					{
						id: "edge.devices",
						title: t("nav.devices"),
						url: "/workspace/edge-control/devices",
						icon: LaptopMinimalCheck,
						hasAccess: hasDevicesAccess,
					},
					{
						id: "edge.applications",
						title: t("nav.edgeApplications"),
						url: "/workspace/edge-control/applications",
						icon: LayoutGrid,
						hasAccess: hasInventoryAccess,
					},
					{
						id: "edge.mcp",
						title: t("nav.edgeMCP"),
						url: "/workspace/edge-control/mcp-servers",
						icon: Server,
						hasAccess: hasInventoryAccess,
					},
					{
						id: "edge.network",
						title: t("nav.network"),
						url: "/workspace/edge-control/network",
						icon: Network,
						hasAccess: hasEdgeConfigAccess,
					},
					{
						id: "edge.settings",
						title: t("nav.edgeSettings"),
						url: "/workspace/edge-control/config",
						icon: Settings,
						hasAccess: hasEdgeConfigAccess,
					},
				],
			},
			{
				id: "observability",
				title: t("nav.observability"),
				url: "/workspace/logs",
				icon: Telescope,
				description: t("navDesc.observability"),
				hasAccess:
					hasLogsAccess ||
					hasDashboardAccess ||
					hasMCPLogsAccess ||
					hasAgentLogsAccess ||
					hasRelayLogsAccess ||
					hasObservabilityAccess ||
					hasSettingsAccess,
				subItems: [
					{
						id: "observability.dashboard",
						title: t("nav.dashboard"),
						url: "/workspace/dashboard",
						icon: ChartColumnBig,
						hasAccess: hasDashboardAccess,
					},
					{
						id: "observability.llm-logs",
						title: t("nav.llmLogs"),
						url: "/workspace/logs",
						icon: Logs,
						hasAccess: hasLogsAccess,
					},
					{
						id: "observability.mcp-logs",
						title: t("nav.mcpLogs"),
						url: "/workspace/mcp-logs",
						icon: (props: { className?: string }) => <MCPIcon {...props} label={t("sidebar.mcpIconTitle")} />,
						hasAccess: hasMCPLogsAccess,
					},
					{
						id: "observability.agent-logs",
						title: t("nav.agentLogs"),
						url: "/workspace/agent-logs",
						icon: Bot,
						description: t("navDesc.agentLogs"),
						hasAccess: hasAgentLogsAccess,
					},
					{
						id: "observability.relay-logs",
						title: t("nav.relayLogs"),
						url: "/workspace/relay-logs",
						icon: Waypoints,
						description: t("navDesc.relayLogs"),
						hasAccess: hasRelayLogsAccess,
					},
					{
						id: "observability.connectors",
						title: t("nav.connectors"),
						url: "/workspace/observability",
						icon: ChevronsLeftRightEllipsis,
						hasAccess: hasObservabilityAccess,
					},
					{
						id: "observability.logs-settings",
						title: t("nav.logsSettings"),
						url: "/workspace/config/logging",
						icon: Settings,
						hasAccess: hasSettingsAccess,
					},
				],
			},
			{
				id: "models",
				title: t("nav.models"),
				url: "/workspace/providers",
				icon: BoxIcon,
				hasAccess: true,
				subItems: [
					{
						id: "models.catalog",
						testId: "model-catalog",
						title: t("nav.modelCatalog"),
						url: "/workspace/model-catalog",
						icon: LayoutGrid,
						hasAccess: hasModelProvidersAccess,
					},
					{
						id: "models.providers",
						title: t("nav.modelProviders"),
						url: "/workspace/providers",
						icon: Boxes,
						hasAccess: hasModelProvidersAccess,
					},
					{
						id: "models.budgets",
						title: t("nav.budgetsLimits"),
						url: "/workspace/model-limits",
						icon: Wallet,
						hasAccess: hasGovernanceLegacyAccess,
					},
					{
						id: "models.routing-rules",
						title: t("nav.routingRules"),
						url: "/workspace/routing-rules",
						icon: Network,
						hasAccess: hasRoutingRulesAccess,
					},
					{
						id: "models.signals",
						title: t("nav.signals"),
						url: "/workspace/signals",
						icon: Radar,
						// Signals are read by routing rules and share their permission.
						hasAccess: hasRoutingRulesAccess,
					},
					{
						id: "models.projections",
						title: t("nav.projections"),
						url: "/workspace/projections",
						icon: Sigma,
						// Projections are read by routing rules and share their permission.
						hasAccess: hasRoutingRulesAccess,
					},
					{
						id: "models.router-learning",
						title: t("nav.routerLearning"),
						url: "/workspace/router-learning",
						icon: BrainCircuit,
						// Learning belongs to routing rules and model routers and shares the routing rules permission.
						hasAccess: hasRoutingRulesAccess,
					},
					{
						id: "models.complexity-router",
						title: t("nav.complexityRouter"),
						url: "/workspace/complexity-router",
						icon: GitCompareArrows,
						// The Complexity Router APIs are gated on Governance.
						hasAccess: hasGovernanceLegacyAccess,
					},
					{
						id: "models.routers",
						title: t("nav.routers"),
						url: "/workspace/model-routers",
						icon: Split,
						hasAccess: hasRoutersAccess,
					},
					{
						id: "models.circuit-breaker",
						title: t("nav.circuitBreaker"),
						url: "/workspace/circuit-breaker",
						icon: CircuitBoard,
						hasAccess: hasCircuitBreakerAccess,
					},
					{
						id: "models.pricing-overrides",
						title: t("nav.pricingOverrides"),
						url: "/workspace/custom-pricing/overrides",
						icon: SlidersHorizontal,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "models.datasheet",
						testId: "datasheet",
						title: t("nav.datasheet"),
						url: "/workspace/datasheet-editor",
						icon: FileSpreadsheet,
						hasAccess: hasDatasheetAccess,
					},
					{
						id: "models.settings",
						title: t("nav.modelSettings"),
						url: "/workspace/custom-pricing",
						icon: Settings,
						hasAccess: hasSettingsAccess,
					},
				],
			},
			{
				id: "mcp",
				title: t("nav.mcpGateway"),
				testId: "mcp-gateway", // keep the pre-rename E2E selector stable
				icon: MCPIcon,
				description: t("navDesc.mcpGateway"),
				url: "/workspace/mcp-gateway",
				hasAccess: hasMCPGatewayAccess || hasVirtualMCPsAccess,
				subItems: [
					{
						id: "mcp.catalog",
						title: t("nav.mcpCatalog"),
						url: "/workspace/mcp-registry",
						icon: LayoutGrid,
						hasAccess: hasMCPGatewayAccess,
					},
					{
						id: "mcp.library",
						title: t("nav.mcpLibrary"),
						url: "/workspace/mcp-registry/library",
						icon: Boxes,
						hasAccess: hasMCPGatewayAccess,
					},
					{
						id: "mcp.virtual-mcps",
						title: t("nav.virtualMcps"),
						url: "/workspace/virtual-mcps",
						icon: ToolCase,
						description: t("navDesc.virtualMcps"),
						hasAccess: hasVirtualMCPsAccess,
						testId: "tool-groups", // keep the pre-rename E2E selector stable
					},
					{
						id: "mcp.auth-sessions",
						title: t("nav.authSessions"),
						url: "/workspace/mcp-sessions",
						icon: KeyRound,
						hasAccess: hasMCPGatewayAccess,
					},
					{
						id: "mcp.oauth-grants",
						title: t("nav.oauthGrants"),
						url: "/workspace/oauth-grants",
						icon: ShieldCheck,
						hasAccess: hasMCPGatewayAccess,
					},
					{
						id: "mcp.settings",
						title: t("nav.mcpSettings"),
						url: "/workspace/mcp-settings",
						icon: Settings,
						hasAccess: hasMCPGatewayAccess,
					},
				],
			},
			{
				id: "agents",
				title: t("nav.agents"),
				url: "/workspace/agent-gateway",
				icon: Bot,
				description: t("navDesc.agents"),
				hasAccess: hasAgentGatewayAccess,
				subItems: [
					{
						id: "agents.catalog",
						title: t("nav.agentCatalog"),
						url: "/workspace/agent-gateway",
						icon: LayoutGrid,
						description: t("navDesc.agentCatalog"),
						hasAccess: hasAgentGatewayAccess,
					},
					{
						id: "agents.push-configurations",
						title: t("nav.pushConfigurations"),
						url: "/workspace/agent-gateway/push-configs",
						icon: Webhook,
						description: t("navDesc.pushConfigurations"),
						hasAccess: hasAgentGatewayAccess,
					},
					{
						id: "agents.settings",
						title: t("nav.agentSettings"),
						url: "/workspace/config/agent-gateway",
						icon: Settings,
						description: t("navDesc.agentSettings"),
						hasAccess: hasSettingsAccess,
					},
				],
			},
			{
				id: "relays",
				title: t("nav.relays"),
				url: "/workspace/relays",
				icon: Waypoints,
				description: t("navDesc.relays"),
				hasAccess: hasRelaysAccess,
			},
			{
				id: "plugins",
				title: t("nav.plugins"),
				url: "/workspace/plugins",
				icon: Puzzle,
				hasAccess: hasPluginsAccess,
			},
			{
				id: "alerting",
				title: t("nav.alerting"),
				url: "/workspace/alerting",
				icon: Siren,
				hasAccess: hasAlertingAccess,
				subItems: [
					{
						id: "alerting.channels",
						title: t("nav.channels"),
						url: "/workspace/alerting/channels",
						icon: Megaphone,
						hasAccess: hasAlertingAccess,
					},
					{
						id: "alerting.rules",
						title: t("nav.rules"),
						url: "/workspace/alerting/rules",
						icon: Gavel,
						hasAccess: hasAlertingAccess,
					},
					{
						id: "alerting.history",
						title: t("nav.history"),
						url: "/workspace/alerting/history",
						icon: History,
						hasAccess: hasAlertingAccess,
					},
				],
			},
			{
				id: "governance",
				title: t("nav.governance"),
				url: "/workspace/governance",
				icon: Landmark,
				hasAccess: hasAnyGovernanceAccess,
				subItems: [
					{
						id: "governance.virtual-keys",
						title: t("nav.virtualKeys"),
						url: "/workspace/governance/virtual-keys",
						icon: KeyRound,
						hasAccess: hasVirtualKeysAccess,
					},
					{
						id: "governance.org-chart",
						title: t("nav.orgChart"),
						url: "/workspace/governance/org-chart",
						icon: Network,
						description: t("navDesc.orgChart"),
						// The chart is read from business units down, so it follows the Business Units entry.
						hasAccess: hasBusinessUnitsAccess,
						new: true,
					},
					{
						id: "governance.users",
						title: t("nav.users"),
						url: "/workspace/governance/users",
						icon: Users,
						hasAccess: hasUsersAccess,
					},
					{
						id: "governance.teams",
						title: t("nav.teams"),
						url: "/workspace/governance/teams",
						icon: Building,
						hasAccess: hasTeamsAccess,
					},
					{
						id: "governance.business-units",
						title: t("nav.businessUnits"),
						url: "/workspace/governance/business-units",
						icon: Building2,
						hasAccess: hasBusinessUnitsAccess,
					},
					{
						id: "governance.customers",
						title: t("nav.customers"),
						url: "/workspace/governance/customers",
						icon: WalletCards,
						hasAccess: hasCustomersAccess,
					},
					{
						id: "governance.user-provisioning",
						title: t("nav.userProvisioning"),
						url: "/workspace/scim",
						icon: BookUser,
						hasAccess: hasUserProvisioningAccess,
					},
					{
						id: "governance.rbac",
						title: t("nav.rolesPermissions"),
						url: "/workspace/governance/rbac",
						icon: UserRoundCheck,
						hasAccess: hasRbacAccess,
					},
					{
						id: "governance.access-profiles",
						title: t("nav.accessProfiles"),
						url: "/workspace/governance/access-profiles",
						icon: ShieldCheck,
						hasAccess: hasAccessProfilesAccess,
					},
					{
						id: "governance.projects",
						title: t("nav.projects"),
						url: "/workspace/governance/projects",
						icon: SquareKanban,
						description: t("navDesc.projects"),
						hasAccess: hasProjectsAccess,
					},
					{
						id: "governance.audit-logs",
						title: t("nav.auditLogs"),
						url: "/workspace/audit-logs",
						icon: ScrollText,
						hasAccess: hasAuditLogsAccess,
					},
				],
			},
			{
				id: "webhooks",
				title: t("nav.webhooks"),
				url: "/workspace/webhooks",
				icon: Webhook,
				hasAccess: hasGovernanceLegacyAccess,
			},
			{
				id: "cluster",
				title: t("nav.cluster"),
				url: "/workspace/cluster",
				icon: Network,
				description: t("navDesc.cluster"),
				hasAccess: hasClusterConfigAccess,
				subItems: [
					{
						id: "cluster.nodes",
						title: t("nav.clusterNodes"),
						url: "/workspace/cluster/overview",
						icon: Server,
						description: t("navDesc.clusterNodes"),
						hasAccess: hasClusterConfigAccess,
					},
					{
						id: "cluster.settings",
						title: t("nav.settings"),
						url: "/workspace/cluster/settings",
						icon: Settings,
						description: t("navDesc.clusterSettings"),
						// The settings API sits under the Settings resource; saving also needs Settings update.
						hasAccess: hasClusterConfigAccess && hasSettingsAccess,
					},
				],
			},
			{
				id: "adaptive-routing",
				title: t("nav.adaptiveRouting"),
				url: "/workspace/adaptive-routing",
				icon: Shuffle,
				hasAccess: isAdaptiveRoutingAllowed,
				subItems: [
					{
						id: "adaptive.dashboard",
						title: t("nav.adaptiveRoutingDashboard"),
						url: "/workspace/adaptive-routing",
						icon: ChartColumnBig,
						hasAccess: isAdaptiveRoutingAllowed,
					},
					{
						id: "adaptive.incidents",
						title: t("nav.incidents"),
						url: "/workspace/adaptive-routing/incidents",
						icon: TriangleAlert,
						description: t("navDesc.adaptiveRoutingIncidents"),
						hasAccess: isAdaptiveRoutingAllowed,
					},
					{
						id: "adaptive.settings",
						title: t("nav.adaptiveRoutingSettings"),
						url: "/workspace/adaptive-routing/settings",
						icon: Settings,
						hasAccess: isAdaptiveRoutingAllowed,
					},
				],
			},
			...(isDbConnected
				? [
						{
							id: "skills",
							title: t("nav.skills"),
							url: "/workspace/skills-repo",
							icon: BookOpenText,
							description: t("navDesc.skills"),
							hasAccess: hasSkillsRepositoryAccess || hasSettingsAccess,
							subItems: [
								{
									id: "skills.repository",
									title: t("nav.skillsRepository"),
									url: "/workspace/skills-repo",
									icon: BookOpenText,
									description: t("navDesc.skillsRepository"),
									hasAccess: hasSkillsRepositoryAccess,
								},
								{
									id: "skills.settings",
									title: t("nav.skillsSettings"),
									url: "/workspace/config/skills",
									icon: Settings,
									description: t("navDesc.skillsSettings"),
									hasAccess: hasSettingsAccess,
								},
							],
						},
					]
				: []),
			{
				id: "settings",
				title: t("nav.settings"),
				url: "/workspace/config",
				icon: Settings2Icon,
				description: t("navDesc.settings"),
				hasAccess: hasSettingsAccess || hasAuditLogsAccess || hasUserProvisioningAccess,
				subItems: [
					{
						id: "settings.client",
						title: t("nav.clientSettings"),
						url: "/workspace/config/client-settings",
						icon: Settings,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.compatibility",
						title: t("nav.compatibility"),
						url: "/workspace/config/compatibility",
						icon: Plug,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.caching",
						title: t("nav.caching"),
						url: "/workspace/config/caching",
						icon: DatabaseZap,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.security",
						title: t("nav.security"),
						url: "/workspace/config/security",
						icon: ShieldCheck,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.gateways",
						title: t("nav.gateways"),
						url: "/workspace/config/gateways",
						icon: SquareTerminal,
						description: t("navDesc.gateways"),
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.proxy",
						title: t("nav.proxy"),
						url: "/workspace/config/proxy",
						icon: Globe,
						description: t("navDesc.proxy"),
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.api-keys",
						title: t("nav.apiKeys"),
						url: "/workspace/config/api-keys",
						icon: KeyRound,
						hasAccess: hasAPIKeyAccess,
					},
					{
						id: "settings.performance",
						title: t("nav.performanceTuning"),
						url: "/workspace/config/performance-tuning",
						icon: TrendingUp,
						hasAccess: hasSettingsAccess,
					},
					{
						id: "settings.branding",
						title: t("nav.branding"),
						url: "/workspace/config/branding",
						icon: Palette,
						description: t("navDesc.branding"),
						hasAccess: hasSettingsAccess,
					},
				],
			},
		],
		[
			t,
			hasDatasheetAccess,
			hasLogsAccess,
			hasAPIKeyAccess,
			hasObservabilityAccess,
			hasAlertingAccess,
			hasDashboardAccess,
			hasModelProvidersAccess,
			hasMCPGatewayAccess,
			hasAgentGatewayAccess,
			hasAgentLogsAccess,
			hasVirtualMCPsAccess,
			hasMCPLogsAccess,
			hasRelaysAccess,
			hasRelayLogsAccess,
			hasPluginsAccess,
			hasUsersAccess,
			hasUserProvisioningAccess,
			hasAuditLogsAccess,
			hasCustomersAccess,
			hasTeamsAccess,
			hasBusinessUnitsAccess,
			hasRbacAccess,
			hasVirtualKeysAccess,
			hasGovernanceLegacyAccess,
			hasAnyGovernanceAccess,
			hasRoutingRulesAccess,
			hasRoutersAccess,
			hasGuardrailsConfigAccess,
			canReviewCalls,
			hasCircuitBreakerAccess,
			hasClusterConfigAccess,
			isAdaptiveRoutingAllowed,
			hasSettingsAccess,
			hasSkillsRepositoryAccess,
			hasAccessProfilesAccess,
			hasProjectsAccess,
			hasDevicesAccess,
			hasInventoryAccess,
			hasEdgeConfigAccess,
			hasAnyEdgeControlAccess,
			hasSandboxes,
			isDbConnected,
		],
	);

	const isBuilder = coreConfig?.client_config?.deployment_mode === "builder";
	// Memoized: the sidebar effects depend on this array, and a fresh one every render loops them.
	return useMemo(
		() => withoutHidden(items, isBuilder ? new Set([...NOT_YET_PORTED, ...ENTERPRISE_ONLY]) : NOT_YET_PORTED),
		[items, isBuilder],
	);
}
