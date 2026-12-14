// Enterprise cluster settings, read-only: clustering is configured in config.json and
// takes a restart to change, so this view shows what the node runs with and how to change it.
import PageTitle from "@/components/pageTitle";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { useGetClusterConfigQuery } from "@/lib/store/apis/clusterApi";
import type { ClusterEffectiveConfig } from "@/lib/types/cluster";
import { Info } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { CLUSTER_DOCS_URL, ClusterError, ClusterStandaloneState, CodeBlock } from "./clusterShared";
import { SAMPLE_CLUSTER_CONFIG } from "./clusterUtils";

export function ClusterSettingsView() {
	const { t } = useTranslation("config");
	const { data, error, isLoading } = useGetClusterConfigQuery();

	return (
		<div className="flex w-full flex-col gap-4" data-testid="cluster-settings">
			<PageTitle title={t("cluster.settings.title")}>{t("cluster.settings.description")}</PageTitle>
			<Alert variant="info" data-testid="cluster-settings-readonly">
				<Info />
				<AlertTitle>{t("cluster.settings.readOnlyTitle")}</AlertTitle>
				<AlertDescription>
					<span>
						{t("cluster.settings.readOnlyBody")}{" "}
						<a href={CLUSTER_DOCS_URL} target="_blank" rel="noopener noreferrer" className="underline underline-offset-4">
							{t("cluster.docsLink")}
						</a>
					</span>
				</AlertDescription>
			</Alert>
			{error && !data ? <ClusterError error={error} /> : null}
			{isLoading ? <Skeleton className="h-64 w-full" /> : null}
			{data && !data.effective ? <ClusterStandaloneState status={data.status} /> : null}
			{data?.effective ? (
				<div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
					<EffectiveConfig effective={data.effective} />
					<div className="flex flex-col gap-4">
						<Card className="shadow-none" data-testid="cluster-settings-discovery">
							<CardHeader>
								<CardTitle className="text-sm">{t("cluster.settings.discoveryTypes")}</CardTitle>
							</CardHeader>
							<CardContent className="flex flex-col gap-2 text-xs">
								<BadgeRow label={t("cluster.settings.supported")} items={data.supported_discovery} variant="success" />
								<BadgeRow label={t("cluster.settings.planned")} items={data.planned_discovery} variant="secondary" />
							</CardContent>
						</Card>
						<Card className="shadow-none" data-testid="cluster-settings-capabilities">
							<CardHeader>
								<CardTitle className="text-sm">{t("cluster.settings.capabilitiesTitle")}</CardTitle>
							</CardHeader>
							<CardContent className="flex flex-col gap-2 text-xs">
								<BadgeRow label={t("cluster.settings.capabilities")} items={data.capabilities ?? []} variant="outline" />
								<BadgeRow label={t("cluster.settings.replicatedTables")} items={data.replicated_tables ?? []} variant="outline" />
							</CardContent>
						</Card>
					</div>
				</div>
			) : null}
			{data?.config ? (
				<Card className="shadow-none" data-testid="cluster-settings-config">
					<CardHeader>
						<CardTitle className="text-sm">{t("cluster.settings.configTitle")}</CardTitle>
						<p className="text-muted-foreground text-xs">{t("cluster.settings.configDescription")}</p>
					</CardHeader>
					<CardContent>
						<CodeBlock code={JSON.stringify({ cluster_config: data.config }, null, 2)} testId="cluster-settings-config-json" />
					</CardContent>
				</Card>
			) : data?.effective ? (
				<Card className="shadow-none">
					<CardHeader>
						<CardTitle className="text-sm">{t("cluster.standalone.sampleLabel")}</CardTitle>
					</CardHeader>
					<CardContent>
						<CodeBlock code={SAMPLE_CLUSTER_CONFIG} />
					</CardContent>
				</Card>
			) : null}
		</div>
	);
}

function BadgeRow({ label, items, variant }: { label: string; items: string[]; variant: "success" | "secondary" | "outline" }) {
	return (
		<div className="flex flex-wrap items-center gap-1.5">
			<span className="text-muted-foreground mr-1">{label}</span>
			{items.length === 0 ? <span className="text-muted-foreground">—</span> : null}
			{items.map((item) => (
				<Badge key={item} variant={variant} className="font-mono">
					{item}
				</Badge>
			))}
		</div>
	);
}

function EffectiveConfig({ effective: e }: { effective: ClusterEffectiveConfig }) {
	const { t } = useTranslation("config");
	const yesNo = (v: boolean) => (v ? t("cluster.yes") : t("cluster.no"));
	const discovery = typeof e.discovery === "string" ? e.discovery : JSON.stringify(e.discovery);
	const rows: Array<[string, string, ReactNode]> = [
		["node_id", t("cluster.settings.fields.nodeId"), e.node_id],
		["region", t("cluster.settings.fields.region"), e.region],
		["port", t("cluster.settings.fields.port"), e.port],
		["bind_address", t("cluster.settings.fields.bindAddress"), e.bind_address],
		["advertise_address", t("cluster.settings.fields.advertiseAddress"), e.advertise_address || "—"],
		["peers", t("cluster.settings.fields.peers"), e.peers?.length ? e.peers.join(", ") : "—"],
		["discovery", t("cluster.settings.fields.discovery"), discovery || "—"],
		["heartbeat_ms", t("cluster.settings.fields.heartbeat"), `${e.heartbeat_ms} ms`],
		["dead_after_seconds", t("cluster.settings.fields.deadAfter"), `${e.dead_after_seconds} s`],
		["success_threshold", t("cluster.settings.fields.successThreshold"), e.success_threshold],
		["failure_threshold", t("cluster.settings.fields.failureThreshold"), e.failure_threshold],
		["tls", t("cluster.settings.fields.tls"), yesNo(e.tls)],
		["mutual_tls", t("cluster.settings.fields.mutualTls"), yesNo(e.mutual_tls)],
		["forward_writes", t("cluster.settings.fields.forwardWrites"), yesNo(e.forward_writes)],
		["usage_interval_ms", t("cluster.settings.fields.usageInterval"), `${e.usage_interval_ms} ms`],
		["state_interval_seconds", t("cluster.settings.fields.stateInterval"), `${e.state_interval_seconds} s`],
		["replicate_interval_ms", t("cluster.settings.fields.replicateInterval"), `${e.replicate_interval_ms} ms`],
		["anti_entropy_seconds", t("cluster.settings.fields.antiEntropy"), `${e.anti_entropy_seconds} s`],
	];
	return (
		<Card className="shadow-none" data-testid="cluster-settings-effective">
			<CardHeader>
				<CardTitle className="text-sm">{t("cluster.settings.effectiveTitle")}</CardTitle>
				<p className="text-muted-foreground text-xs">{t("cluster.settings.effectiveDescription")}</p>
			</CardHeader>
			<CardContent>
				<dl className="grid grid-cols-[auto_1fr] gap-x-6 gap-y-1.5 text-xs">
					{rows.map(([key, label, value]) => (
						<div key={key} className="contents" data-testid={`cluster-setting-${key}`}>
							<dt className="text-muted-foreground" title={key}>
								{label}
							</dt>
							<dd className="font-mono break-all">{value}</dd>
						</div>
					))}
				</dl>
			</CardContent>
		</Card>
	);
}
