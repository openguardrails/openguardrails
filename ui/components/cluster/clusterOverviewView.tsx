// Enterprise cluster overview: health and leadership at a glance, the member table grouped
// by region, and a Diagnostics tab. Polls every 5 s so state changes show up on their own.
import PageTitle, { type PageTag } from "@/components/pageTitle";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { useGetClusterNodesQuery } from "@/lib/store/apis/clusterApi";
import type { ClusterHealth, ClusterNode, ClusterStatusClustered } from "@/lib/types/cluster";
import { Crown, GitBranch, MapPin } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ClusterDiagnosticsView } from "./clusterDiagnosticsView";
import { ClusterError, ClusterHealthBadge, ClusterStandaloneState, NodeStateBadge, StatTile } from "./clusterShared";
import { distinctVersions, formatDuration, formatRtt, groupNodesByRegion, secondsSince } from "./clusterUtils";

export const CLUSTER_POLL_MS = 5000;

const HEALTH_TONE: Record<ClusterHealth, PageTag["tone"]> = {
	HEALTHY: "success",
	DEGRADED: "warning",
	NOT_HEALTHY: "danger",
	STANDALONE: "neutral",
};

export function ClusterOverviewView() {
	const { t } = useTranslation("config");
	const { data, error, isLoading } = useGetClusterNodesQuery(undefined, { pollingInterval: CLUSTER_POLL_MS, skipPollingIfUnfocused: true });
	const status = data?.status;
	const tags: PageTag[] = status
		? [
				{
					label: t(`cluster.health.${status.cluster_health}`, { defaultValue: status.cluster_health }),
					tone: HEALTH_TONE[status.cluster_health] ?? "neutral",
					"data-testid": "cluster-health-tag",
				},
			]
		: [];

	return (
		<div className="flex w-full flex-col gap-4" data-testid="cluster-overview">
			<PageTitle title={t("cluster.overview.title")} tags={tags}>
				{t("cluster.overview.description")}
			</PageTitle>
			{error && !data ? <ClusterError error={error} /> : null}
			{isLoading ? <Skeleton className="h-64 w-full" /> : null}
			{status && !status.enabled ? <ClusterStandaloneState status={status} /> : null}
			{status?.enabled ? (
				<Tabs defaultValue="topology" className="w-full">
					<TabsList>
						<TabsTrigger value="topology" data-testid="cluster-tab-topology">
							{t("cluster.tabs.topology")}
						</TabsTrigger>
						<TabsTrigger value="diagnostics" data-testid="cluster-tab-diagnostics">
							{t("cluster.tabs.diagnostics")}
						</TabsTrigger>
					</TabsList>
					<TabsContent value="topology" className="mt-4 flex flex-col gap-4">
						<ClusterSummary status={status} />
						<ClusterNodesTable nodes={data?.nodes ?? []} seeds={data?.seeds ?? []} />
					</TabsContent>
					<TabsContent value="diagnostics" className="mt-4">
						<ClusterDiagnosticsView />
					</TabsContent>
				</Tabs>
			) : null}
		</div>
	);
}

function ClusterSummary({ status }: { status: ClusterStatusClustered }) {
	const { t } = useTranslation("config");
	return (
		<div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-6" data-testid="cluster-summary">
			<StatTile
				label={t("cluster.summary.health")}
				value={<ClusterHealthBadge health={status.cluster_health} />}
				hint={t("cluster.summary.mode", { mode: status.mode })}
				testId="cluster-summary-health"
			/>
			<StatTile
				label={t("cluster.summary.members")}
				value={t("cluster.summary.healthyOf", { healthy: status.healthy_members, total: status.members })}
				testId="cluster-summary-members"
			/>
			<StatTile
				label={t("cluster.summary.leader")}
				value={status.leader ?? "—"}
				hint={status.is_leader ? t("cluster.summary.thisNodeLeads") : undefined}
				testId="cluster-summary-leader"
			/>
			<StatTile
				label={t("cluster.summary.thisNode")}
				value={status.node_id}
				hint={t("cluster.summary.uptime", { uptime: formatDuration(status.uptime_seconds) })}
				testId="cluster-summary-self"
			/>
			<StatTile
				label={t("cluster.summary.region")}
				value={status.region || "—"}
				hint={status.regional_leader ? t("cluster.summary.regionalLeader", { node: status.regional_leader }) : undefined}
				testId="cluster-summary-region"
			/>
			<StatTile
				label={t("cluster.summary.version")}
				value={status.version}
				hint={t("cluster.summary.protocolPort", { protocol: status.protocol, port: status.cluster_port })}
				testId="cluster-summary-version"
			/>
		</div>
	);
}

function ClusterNodesTable({ nodes, seeds }: { nodes: ClusterNode[]; seeds: string[] }) {
	const { t } = useTranslation("config");
	const versions = distinctVersions(nodes);
	const groups = groupNodesByRegion(nodes);
	const now = Date.now();
	return (
		<div className="flex flex-col gap-3">
			{versions.length > 1 ? (
				<Alert variant="warning" data-testid="cluster-mixed-versions">
					<GitBranch />
					<AlertTitle>{t("cluster.nodes.mixedVersionsTitle")}</AlertTitle>
					<AlertDescription>{t("cluster.nodes.mixedVersionsBody", { versions: versions.join(", ") })}</AlertDescription>
				</Alert>
			) : null}
			<div className="rounded-sm border">
				<Table data-testid="cluster-nodes-table">
					<TableHeader>
						<TableRow>
							<TableHead>{t("cluster.nodes.columns.node")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.state")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.address")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.version")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.rtt")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.lastSeen")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.lastError")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{groups.length === 0 ? (
							<TableRow>
								<TableCell colSpan={7} className="text-muted-foreground py-8 text-center">
									{t("cluster.nodes.empty")}
								</TableCell>
							</TableRow>
						) : null}
						{groups.map((group) => [
							<TableRow key={`region-${group.region}`} className="bg-muted/40 hover:bg-muted/40" data-testid={`cluster-region-${group.region || "none"}`}>
								<TableCell colSpan={7} className="py-1.5 text-xs font-medium">
									<span className="inline-flex items-center gap-1">
										<MapPin className="h-3 w-3" />
										{group.region || t("cluster.nodes.noRegion")}
										<span className="text-muted-foreground font-normal">
											· {t("cluster.nodes.regionCount", { n: group.nodes.length })}
										</span>
									</span>
								</TableCell>
							</TableRow>,
							...group.nodes.map((node) => {
								const seen = secondsSince(node.last_seen, now);
								return (
									<TableRow key={node.node_id} data-testid={`cluster-node-row-${node.node_id}`}>
										<TableCell className="font-medium">
											<div className="flex flex-wrap items-center gap-1.5">
												<span className="font-mono text-xs">{node.node_id}</span>
												{node.is_self ? (
													<Badge variant="outline" data-testid="cluster-node-self">
														{t("cluster.nodes.self")}
													</Badge>
												) : null}
												{node.is_leader ? (
													<Badge variant="default" data-testid="cluster-node-leader">
														<Crown />
														{t("cluster.nodes.leader")}
													</Badge>
												) : null}
												{node.is_regional_leader && !node.is_leader ? (
													<Badge variant="outline" data-testid="cluster-node-regional-leader">
														{t("cluster.nodes.regionalLeader")}
													</Badge>
												) : null}
											</div>
										</TableCell>
										<TableCell>
											<NodeStateBadge state={node.state} testId={`cluster-node-state-${node.node_id}`} />
										</TableCell>
										<TableCell className="font-mono text-xs">{node.address}</TableCell>
										<TableCell className="font-mono text-xs">{node.version || "—"}</TableCell>
										<TableCell className="text-xs">{formatRtt(node.rtt_ms) || "—"}</TableCell>
										<TableCell className="text-xs" title={node.last_seen ?? undefined}>
											{node.is_self ? t("cluster.nodes.now") : seen == null ? "—" : t("cluster.ago", { duration: formatDuration(seen) })}
										</TableCell>
										<TableCell className="max-w-64 truncate text-xs text-red-700 dark:text-red-300" title={node.last_error ?? undefined}>
											{node.last_error || ""}
										</TableCell>
									</TableRow>
								);
							}),
						])}
					</TableBody>
				</Table>
			</div>
			{seeds.length > 0 ? (
				<div className="text-muted-foreground text-xs" data-testid="cluster-seeds">
					{t("cluster.nodes.seeds", { seeds: seeds.join(", ") })}
				</div>
			) : null}
		</div>
	);
}
