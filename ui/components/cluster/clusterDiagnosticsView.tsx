// Enterprise cluster diagnostics: run a probe of every peer (reachable, RTT, config in sync),
// and read this node's replication, usage, forwarding, discovery and leader-task counters
// plus the recent membership events.
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { getErrorMessage } from "@/lib/store/apis/baseApi";
import { useGetClusterDiagnosticsQuery, useRunClusterDiagnosticsMutation } from "@/lib/store/apis/clusterApi";
import type { ClusterDiagnosticsClustered, ClusterProbePeerResult, ClusterProbeResult } from "@/lib/types/cluster";
import { AlertCircle, Loader2, Play } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ClusterError, NodeStateBadge, useFormatTime } from "./clusterShared";
import { formatRtt } from "./clusterUtils";

const DIAGNOSTICS_POLL_MS = 10000;

export function ClusterDiagnosticsView() {
	const { t } = useTranslation("config");
	const { data, error, isLoading } = useGetClusterDiagnosticsQuery(undefined, {
		pollingInterval: DIAGNOSTICS_POLL_MS,
		skipPollingIfUnfocused: true,
	});
	const [runProbe, probeState] = useRunClusterDiagnosticsMutation();

	if (isLoading) return <Skeleton className="h-64 w-full" />;
	if (error && !data) return <ClusterError error={error} />;
	if (!data || !("node_id" in data)) {
		return (
			<p className="text-muted-foreground text-sm" data-testid="cluster-diagnostics-standalone">
				{t("cluster.diagnostics.standalone")}
			</p>
		);
	}
	const probe = probeState.data ?? data.last_run;

	return (
		<div className="flex flex-col gap-4" data-testid="cluster-diagnostics">
			<Card className="shadow-none">
				<CardHeader className="flex flex-row flex-wrap items-center justify-between gap-2">
					<div>
						<CardTitle>{t("cluster.diagnostics.probeTitle")}</CardTitle>
						<p className="text-muted-foreground mt-1 text-sm">{t("cluster.diagnostics.probeDescription")}</p>
					</div>
					<Button onClick={() => runProbe()} disabled={probeState.isLoading} data-testid="cluster-run-diagnostics-btn">
						{probeState.isLoading ? <Loader2 className="h-4 w-4 animate-spin" /> : <Play className="h-4 w-4" />}
						{t("cluster.diagnostics.run")}
					</Button>
				</CardHeader>
				<CardContent className="flex flex-col gap-3">
					{probeState.error ? (
						<Alert variant="destructive" data-testid="cluster-diagnostics-run-error">
							<AlertCircle />
							<AlertDescription>
								{(probeState.error as { status?: unknown }).status === 409
									? t("cluster.diagnostics.notRunning")
									: getErrorMessage(probeState.error)}
							</AlertDescription>
						</Alert>
					) : null}
					{probe ? <ProbeResults probe={probe} /> : <p className="text-muted-foreground text-sm">{t("cluster.diagnostics.neverRun")}</p>}
				</CardContent>
			</Card>
			<Counters diagnostics={data} />
			<LeaderTasks tasks={data.leader_tasks} />
			<RecentEvents events={data.events} />
		</div>
	);
}

function ProbeResults({ probe }: { probe: ClusterProbeResult }) {
	const { t } = useTranslation("config");
	const formatTime = useFormatTime();
	const { summary } = probe;
	return (
		<div className="flex flex-col gap-2" data-testid="cluster-probe-results">
			<div className="text-muted-foreground flex flex-wrap gap-x-4 gap-y-1 text-xs">
				<span>{t("cluster.diagnostics.ranAt", { time: formatTime(probe.ran_at) })}</span>
				<span data-testid="cluster-probe-summary">
					{t("cluster.diagnostics.summary", {
						peers: summary.peers,
						acked: summary.acked,
						failed: summary.failed,
						skipped: summary.skipped,
					})}
				</span>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("cluster.nodes.columns.node")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.state")}</TableHead>
							<TableHead>{t("cluster.diagnostics.columns.reachable")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.rtt")}</TableHead>
							<TableHead>{t("cluster.diagnostics.columns.configInSync")}</TableHead>
							<TableHead>{t("cluster.nodes.columns.version")}</TableHead>
							<TableHead>{t("cluster.diagnostics.columns.detail")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{probe.results.length === 0 ? (
							<TableRow>
								<TableCell colSpan={7} className="text-muted-foreground py-6 text-center">
									{t("cluster.diagnostics.noPeers")}
								</TableCell>
							</TableRow>
						) : null}
						{probe.results.map((r) => (
							<TableRow key={r.node_id} data-testid={`cluster-probe-row-${r.node_id}`}>
								<TableCell>
									<div className="font-mono text-xs">{r.node_id}</div>
									<div className="text-muted-foreground font-mono text-xs">{r.address}</div>
								</TableCell>
								<TableCell>
									<NodeStateBadge state={r.state} />
								</TableCell>
								<TableCell>
									<Reachable result={r} />
								</TableCell>
								<TableCell className="text-xs">{formatRtt(r.rtt_ms) || "—"}</TableCell>
								<TableCell>
									<InSync result={r} />
								</TableCell>
								<TableCell className="font-mono text-xs">{r.version || "—"}</TableCell>
								<TableCell className="max-w-64 truncate text-xs" title={r.error ?? undefined}>
									{r.error || (typeof r.skipped === "string" ? r.skipped : "")}
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
		</div>
	);
}

function Reachable({ result }: { result: ClusterProbePeerResult }) {
	const { t } = useTranslation("config");
	if (result.skipped) return <Badge variant="secondary">{t("cluster.diagnostics.skipped")}</Badge>;
	return result.ok ? (
		<Badge variant="success" data-testid={`cluster-probe-ok-${result.node_id}`}>
			{t("cluster.diagnostics.reachable")}
		</Badge>
	) : (
		<Badge variant="destructive" data-testid={`cluster-probe-failed-${result.node_id}`}>
			{t("cluster.diagnostics.unreachable")}
		</Badge>
	);
}

function InSync({ result }: { result: ClusterProbePeerResult }) {
	const { t } = useTranslation("config");
	if (result.config_in_sync === undefined || result.skipped || !result.ok) return <span className="text-muted-foreground text-xs">—</span>;
	return result.config_in_sync ? (
		<Badge variant="success">{t("cluster.diagnostics.inSync")}</Badge>
	) : (
		<Badge variant="warning" data-testid={`cluster-probe-drift-${result.node_id}`}>
			{t("cluster.diagnostics.drifted")}
		</Badge>
	);
}

function CounterCard({ title, rows, testId }: { title: string; rows: Array<[string, ReactNode]>; testId: string }) {
	return (
		<Card className="gap-2 py-4 shadow-none" data-testid={testId}>
			<CardHeader className="px-4">
				<CardTitle className="text-sm">{title}</CardTitle>
			</CardHeader>
			<CardContent className="px-4">
				<dl className="grid grid-cols-[1fr_auto] gap-x-4 gap-y-1 text-xs">
					{rows.map(([label, value]) => (
						<div key={label} className="contents">
							<dt className="text-muted-foreground">{label}</dt>
							<dd className="text-right font-mono">{value}</dd>
						</div>
					))}
				</dl>
			</CardContent>
		</Card>
	);
}

function Counters({ diagnostics }: { diagnostics: ClusterDiagnosticsClustered }) {
	const { t, i18n } = useTranslation("config");
	const formatTime = useFormatTime();
	const n = (v: number | undefined | null) => (v == null ? "—" : v.toLocaleString(i18n.language));
	const { replication: rep, usage, forwarding: fwd, discovery: disc } = diagnostics;
	const methods = Array.isArray(disc.methods) ? disc.methods.join(", ") : disc.methods;
	const discoveryErrors = Array.isArray(disc.errors) ? disc.errors.length : disc.errors;
	return (
		<div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
			<CounterCard
				title={t("cluster.diagnostics.replication.title")}
				testId="cluster-counters-replication"
				rows={[
					[t("cluster.diagnostics.replication.tables"), n(rep.tables?.length)],
					[t("cluster.diagnostics.replication.digest"), <span key="digest" title={rep.digest}>{rep.digest ? rep.digest.slice(0, 12) : "—"}</span>],
					[t("cluster.diagnostics.replication.backlog"), n(rep.backlog)],
					[t("cluster.diagnostics.replication.rowsSent"), n(rep.rows_sent)],
					[t("cluster.diagnostics.replication.rowsApplied"), n(rep.rows_applied)],
					[t("cluster.diagnostics.replication.rowsStale"), n(rep.rows_stale)],
					[t("cluster.diagnostics.replication.conflicts"), n(rep.conflicts)],
					[t("cluster.diagnostics.replication.sendFailures"), n(rep.send_failures)],
					[t("cluster.diagnostics.replication.antiEntropy"), `${n(rep.anti_entropy_runs)} / ${n(rep.anti_entropy_repairs)}`],
					[t("cluster.diagnostics.replication.lastSync"), formatTime(rep.last_sync)],
				]}
			/>
			<CounterCard
				title={t("cluster.diagnostics.usage.title")}
				testId="cluster-counters-usage"
				rows={[
					[t("cluster.diagnostics.usage.deltasSent"), n(usage.deltas_sent)],
					[t("cluster.diagnostics.usage.deltasReceived"), n(usage.deltas_received)],
					[t("cluster.diagnostics.usage.statesMerged"), n(usage.states_merged)],
					[t("cluster.diagnostics.usage.usageInterval"), `${n(usage.usage_interval_ms)} ms`],
					[t("cluster.diagnostics.usage.stateInterval"), `${n(usage.state_interval_seconds)} s`],
				]}
			/>
			<CounterCard
				title={t("cluster.diagnostics.forwarding.title")}
				testId="cluster-counters-forwarding"
				rows={[
					[t("cluster.diagnostics.forwarding.enabled"), fwd.enabled ? t("cluster.yes") : t("cluster.no")],
					[t("cluster.diagnostics.forwarding.forwarded"), n(fwd.forwarded)],
					[t("cluster.diagnostics.forwarding.failures"), n(fwd.failures)],
				]}
			/>
			<CounterCard
				title={t("cluster.diagnostics.discovery.title")}
				testId="cluster-counters-discovery"
				rows={[
					[t("cluster.diagnostics.discovery.methods"), methods || "—"],
					[t("cluster.diagnostics.discovery.lastRun"), formatTime(disc.last_run)],
					[t("cluster.diagnostics.discovery.found"), <span key="found" title={disc.found?.join(", ")}>{n(disc.found?.length)}</span>],
					[
						t("cluster.diagnostics.discovery.errors"),
						<span key="errors" title={Array.isArray(disc.errors) ? disc.errors.join("\n") : undefined}>{n(discoveryErrors)}</span>,
					],
				]}
			/>
		</div>
	);
}

function LeaderTasks({ tasks }: { tasks: ClusterDiagnosticsClustered["leader_tasks"] }) {
	const { t } = useTranslation("config");
	const formatTime = useFormatTime();
	const entries = Object.entries(tasks ?? {}).sort(([a], [b]) => a.localeCompare(b));
	return (
		<Card className="shadow-none" data-testid="cluster-leader-tasks">
			<CardHeader>
				<CardTitle className="text-sm">{t("cluster.diagnostics.leaderTasks.title")}</CardTitle>
				<p className="text-muted-foreground text-xs">{t("cluster.diagnostics.leaderTasks.description")}</p>
			</CardHeader>
			<CardContent>
				{entries.length === 0 ? (
					<p className="text-muted-foreground text-sm">{t("cluster.diagnostics.leaderTasks.empty")}</p>
				) : (
					<div className="rounded-sm border">
						<Table>
							<TableHeader>
								<TableRow>
									<TableHead>{t("cluster.diagnostics.leaderTasks.task")}</TableHead>
									<TableHead>{t("cluster.diagnostics.leaderTasks.runs")}</TableHead>
									<TableHead>{t("cluster.diagnostics.leaderTasks.skipped")}</TableHead>
									<TableHead>{t("cluster.diagnostics.leaderTasks.lastRun")}</TableHead>
									<TableHead>{t("cluster.diagnostics.leaderTasks.lastError")}</TableHead>
								</TableRow>
							</TableHeader>
							<TableBody>
								{entries.map(([name, task]) => (
									<TableRow key={name} data-testid={`cluster-leader-task-${name}`}>
										<TableCell className="font-mono text-xs">{name}</TableCell>
										<TableCell className="text-xs">{task.runs}</TableCell>
										<TableCell className="text-xs">{task.skipped_as_follower}</TableCell>
										<TableCell className="text-xs">{formatTime(task.last_run)}</TableCell>
										<TableCell className="max-w-64 truncate text-xs text-red-700 dark:text-red-300" title={task.last_error ?? undefined}>
											{task.last_error ?? ""}
										</TableCell>
									</TableRow>
								))}
							</TableBody>
						</Table>
					</div>
				)}
			</CardContent>
		</Card>
	);
}

const EVENT_TONE: Record<string, "success" | "warning" | "destructive" | "secondary" | "default"> = {
	node_joined: "success",
	node_alive: "success",
	node_suspect: "warning",
	node_dead: "destructive",
	node_left: "secondary",
	leader_changed: "default",
};

function RecentEvents({ events }: { events: ClusterDiagnosticsClustered["events"] }) {
	const { t } = useTranslation("config");
	const formatTime = useFormatTime();
	return (
		<Card className="shadow-none" data-testid="cluster-events">
			<CardHeader>
				<CardTitle className="text-sm">{t("cluster.diagnostics.events.title")}</CardTitle>
			</CardHeader>
			<CardContent>
				{events.length === 0 ? (
					<p className="text-muted-foreground text-sm">{t("cluster.diagnostics.events.empty")}</p>
				) : (
					<ol className="flex max-h-96 flex-col divide-y overflow-y-auto rounded-sm border">
						{events.map((ev, i) => (
							<li key={`${ev.at}-${i}`} className="flex flex-wrap items-center gap-2 px-3 py-2 text-xs" data-testid="cluster-event">
								<span className="text-muted-foreground w-40 shrink-0">{formatTime(ev.at)}</span>
								<Badge variant={EVENT_TONE[ev.kind] ?? "outline"}>{t(`cluster.events.${ev.kind}`, { defaultValue: ev.kind })}</Badge>
								{ev.node ? <span className="font-mono">{ev.node}</span> : null}
								<span className="text-muted-foreground min-w-0 flex-1 truncate" title={ev.message}>
									{ev.message}
								</span>
							</li>
						))}
					</ol>
				)}
			</CardContent>
		</Card>
	);
}
