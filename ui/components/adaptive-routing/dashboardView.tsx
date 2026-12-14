import PageTitle from "@/components/pageTitle";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { useGetAdaptiveRoutingDashboardQuery, useGetAdaptiveRoutingStateQuery } from "@/lib/store/apis/adaptiveRoutingApi";
import type { FailureClass } from "@/lib/types/adaptiveRouting";
import { useNavigate } from "@tanstack/react-router";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ViewControls } from "./controls";
import { IncidentDetailSheet } from "./incidentDetail";
import { ScoreSheet, type ScoreTarget } from "./scoreChart";
import { FigureTile, HeldKeysSheet, useReasonLabel } from "./shared";
import { Timeline, TimelineLegend } from "./timeline";
import { percent, useSharedView, windowMs } from "./utils";

type Breakdown = "failed" | "chosen" | "saved" | null;

/** Adaptive routing dashboard: figures, health over time per provider·model and key, held keys. */
export function AdaptiveRoutingDashboardView() {
	const { t } = useTranslation("config");
	const reason = useReasonLabel();
	const navigate = useNavigate();
	const view = useSharedView();
	// The window ends now; it moves on each refresh (Live refetches every minute).
	const [now, setNow] = useState(() => Date.now());
	const from = now - windowMs(view.window);
	const { data, isFetching, refetch } = useGetAdaptiveRoutingDashboardQuery(
		{ from, to: now, buckets: 60, provider: view.provider || undefined, model: view.model || undefined, held_only: view.heldOnly || undefined },
		{ pollingInterval: view.live ? 60_000 : 0, skipPollingIfUnfocused: true },
	);
	const [breakdown, setBreakdown] = useState<Breakdown>(null);
	const [incident, setIncident] = useState<string | null>(null);
	const [score, setScore] = useState<ScoreTarget | null>(null);
	const [holdsFor, setHoldsFor] = useState<string | null>(null);
	const rows = useMemo(() => data?.rows ?? [], [data]);
	// Filter options come from everything this node routes, so narrowing the view keeps the others listed.
	const { data: live } = useGetAdaptiveRoutingStateQuery();
	const known = useMemo(() => [...rows, ...(live?.providers ?? [])], [rows, live]);
	const providers = useMemo(() => [...new Set(known.map((r) => r.provider))].sort(), [known]);
	const models = useMemo(() => [...new Set(known.map((r) => r.model))].sort(), [known]);
	const f = data?.figures;
	const toggle = (b: Breakdown) => setBreakdown((cur) => (cur === b ? null : b));
	const refresh = () => {
		setNow(Date.now());
		refetch();
	};
	return (
		<div className="flex w-full grow flex-col gap-4" data-testid="adaptive-dashboard">
			<PageTitle title={t("adaptiveRouting.dashboard.title")}>{t("adaptiveRouting.dashboard.description")}</PageTitle>
			<ViewControls
				view={view}
				retentionDays={data?.retention_days}
				providers={providers}
				models={models}
				onRefresh={refresh}
				isFetching={isFetching}
			/>
			{data && !data.history_enabled && (
				<Alert>
					<AlertDescription>{t("adaptiveRouting.dashboard.historyOff")}</AlertDescription>
				</Alert>
			)}
			<div className="flex flex-wrap gap-3">
				<FigureTile
					label={t("adaptiveRouting.figures.incidents")}
					value={f?.incidents ?? 0}
					sub={t("adaptiveRouting.figures.needAttention", { count: f?.needs_attention ?? 0 })}
					onClick={() => navigate({ to: "/workspace/adaptive-routing/incidents" })}
					testId="adaptive-figure-incidents"
				/>
				<FigureTile
					label={t("adaptiveRouting.figures.saved")}
					value={f?.requests_saved ?? 0}
					sub={t("adaptiveRouting.figures.savedSub")}
					onClick={() => toggle("saved")}
					active={breakdown === "saved"}
					testId="adaptive-figure-saved"
				/>
				<FigureTile
					label={t("adaptiveRouting.figures.failed")}
					value={f?.requests_failed ?? 0}
					sub={t("adaptiveRouting.figures.keptOnFailing", { count: f?.kept_on_failing ?? 0 })}
					onClick={() => toggle("failed")}
					active={breakdown === "failed"}
					testId="adaptive-figure-failed"
				/>
				<FigureTile
					label={t("adaptiveRouting.figures.chosen")}
					value={percent(f?.chosen_by_adaptive ?? 0, f?.requests_total ?? 0)}
					sub={t("adaptiveRouting.figures.chosenSub", { count: f?.chosen_by_adaptive ?? 0, total: f?.requests_total ?? 0 })}
					onClick={() => toggle("chosen")}
					active={breakdown === "chosen"}
					testId="adaptive-figure-chosen"
				/>
			</div>
			{breakdown && f && (
				<div className="rounded-md border p-4 text-sm" data-testid={`adaptive-breakdown-${breakdown}`}>
					{breakdown === "saved" && <p className="text-muted-foreground">{t("adaptiveRouting.figures.savedHelp")}</p>}
					{breakdown === "failed" && (
						<BreakdownList
							title={t("adaptiveRouting.figures.byCause")}
							entries={Object.entries(f.failed_by_class).map(([k, v]) => [reason(k as FailureClass), v ?? 0])}
						/>
					)}
					{breakdown === "chosen" && (
						<div className="grid gap-4 md:grid-cols-2">
							<BreakdownList
								title={t("adaptiveRouting.figures.providerDecisions")}
								entries={Object.entries(f.provider_decisions).map(([k, v]) => [
									t(`adaptiveRouting.decisions.${k}` as "adaptiveRouting.decisions.selected", { defaultValue: k }),
									v,
								])}
							/>
							<BreakdownList
								title={t("adaptiveRouting.figures.keyDecisions")}
								entries={Object.entries(f.key_decisions).map(([k, v]) => [
									t(`adaptiveRouting.keyDecisions.${k}` as "adaptiveRouting.keyDecisions.weighted", { defaultValue: k }),
									v,
								])}
							/>
						</div>
					)}
				</div>
			)}
			<div className="rounded-md border p-4">
				<div className="mb-3 flex items-center gap-1">
					<h3 className="text-sm font-medium">{t("adaptiveRouting.dashboard.healthOverTime")}</h3>
					<TimelineLegend />
				</div>
				<Timeline
					rows={rows}
					incidents={data?.incidents ?? []}
					from={data?.from ?? from}
					to={data?.to ?? now}
					bucketMs={data?.bucket_ms ?? 60_000}
					onOpenIncident={setIncident}
					onOpenScore={setScore}
					onOpenHolds={(p) => setHoldsFor(p)}
				/>
			</div>
			<IncidentDetailSheet
				id={incident}
				ids={(data?.incidents ?? []).map((i) => i.id)}
				onSelect={setIncident}
				onClose={() => setIncident(null)}
			/>
			<ScoreSheet target={score} from={data?.from ?? from} to={data?.to ?? now} onClose={() => setScore(null)} />
			<HeldKeysSheet open={holdsFor !== null} onOpenChange={(o) => !o && setHoldsFor(null)} provider={holdsFor || undefined} />
		</div>
	);
}

function BreakdownList({ title, entries }: { title: string; entries: [string, number][] }) {
	const { t } = useTranslation("config");
	const sorted = entries.filter(([, v]) => v > 0).sort((a, b) => b[1] - a[1]);
	return (
		<div>
			<div className="mb-2 font-medium">{title}</div>
			{sorted.length === 0 ? (
				<div className="text-muted-foreground">{t("adaptiveRouting.figures.none")}</div>
			) : (
				<ul className="flex flex-col gap-1">
					{sorted.map(([k, v]) => (
						<li key={k} className="flex justify-between gap-4">
							<span>{k}</span>
							<span className="tabular-nums">{v}</span>
						</li>
					))}
				</ul>
			)}
		</div>
	);
}
