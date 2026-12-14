// Small pieces the Enterprise cluster views share: badges, stat tiles, code blocks and the
// "this node is not clustered" state.
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent } from "@/components/ui/card";
import { getErrorMessage } from "@/lib/store/apis/baseApi";
import { cn } from "@/lib/utils";
import type { ClusterHealth, ClusterNodeState, ClusterStatusStandalone } from "@/lib/types/cluster";
import { AlertCircle, Network } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { healthBadgeVariant, nodeStateVariant, SAMPLE_CLUSTER_CONFIG } from "./clusterUtils";

export const CLUSTER_DOCS_URL = "https://openguardrails.com/docs/enterprise/clustering";

export function ClusterHealthBadge({ health, testId }: { health: ClusterHealth | string; testId?: string }) {
	const { t } = useTranslation("config");
	return (
		<Badge variant={healthBadgeVariant(health)} data-testid={testId ?? "cluster-health-badge"} data-health={health}>
			{t(`cluster.health.${health}`, { defaultValue: health })}
		</Badge>
	);
}

export function NodeStateBadge({ state, testId }: { state: ClusterNodeState | string; testId?: string }) {
	const { t } = useTranslation("config");
	return (
		<Badge variant={nodeStateVariant(state)} data-testid={testId} data-state={state}>
			{t(`cluster.state.${state}`, { defaultValue: state })}
		</Badge>
	);
}

export function StatTile({ label, value, hint, testId }: { label: string; value: ReactNode; hint?: ReactNode; testId?: string }) {
	return (
		<Card className="gap-1 py-3 shadow-none" data-testid={testId}>
			<CardContent className="px-4">
				<div className="text-muted-foreground text-xs">{label}</div>
				<div className="mt-1 truncate text-lg font-semibold">{value}</div>
				{hint ? <div className="text-muted-foreground mt-0.5 truncate text-xs">{hint}</div> : null}
			</CardContent>
		</Card>
	);
}

export function CodeBlock({ code, className, testId }: { code: string; className?: string; testId?: string }) {
	return (
		<pre
			className={cn("bg-muted/50 overflow-x-auto rounded-sm border p-3 font-mono text-xs leading-relaxed", className)}
			data-testid={testId}
		>
			{code}
		</pre>
	);
}

/** Shown when this node runs on its own: why, and the config.json block that turns clustering on. */
export function ClusterStandaloneState({ status }: { status?: ClusterStatusStandalone }) {
	const { t } = useTranslation("config");
	return (
		<div className="mx-auto flex max-w-2xl flex-col items-center gap-4 py-12 text-center" data-testid="cluster-standalone-state">
			<Network className="text-muted-foreground h-14 w-14" strokeWidth={1} />
			<div>
				<h2 className="text-lg font-semibold">{t("cluster.standalone.title")}</h2>
				<p className="text-muted-foreground mt-1 text-sm">
					{status?.configured ? t("cluster.standalone.configuredBody") : t("cluster.standalone.body")}
				</p>
			</div>
			{status?.reason ? (
				<Alert variant={status.configured ? "warning" : "info"} className="text-left" data-testid="cluster-standalone-reason">
					<AlertCircle />
					<AlertTitle>{t("cluster.standalone.reason")}</AlertTitle>
					<AlertDescription>{status.reason}</AlertDescription>
				</Alert>
			) : null}
			<div className="w-full text-left">
				<div className="text-muted-foreground mb-1 text-xs">{t("cluster.standalone.sampleLabel")}</div>
				<CodeBlock code={SAMPLE_CLUSTER_CONFIG} testId="cluster-sample-config" />
				<p className="text-muted-foreground mt-2 text-xs">{t("cluster.standalone.restartHint")}</p>
			</div>
			<a href={CLUSTER_DOCS_URL} target="_blank" rel="noopener noreferrer" className="text-primary text-sm underline-offset-4 hover:underline">
				{t("cluster.docsLink")}
			</a>
		</div>
	);
}

export function ClusterError({ error }: { error: unknown }) {
	const { t } = useTranslation("config");
	return (
		<Alert variant="destructive" data-testid="cluster-error">
			<AlertCircle />
			<AlertTitle>{t("cluster.loadError")}</AlertTitle>
			<AlertDescription>{getErrorMessage(error)}</AlertDescription>
		</Alert>
	);
}

/** An ISO time as a local date and time in the UI language, or a dash. */
export function useFormatTime() {
	const { i18n } = useTranslation();
	return (iso: string | null | undefined) => {
		if (!iso) return "—";
		const d = new Date(iso);
		return Number.isNaN(d.getTime()) ? iso : d.toLocaleString(i18n.language);
	};
}
