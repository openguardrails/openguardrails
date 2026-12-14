import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { cn } from "@/lib/utils";
import { useGetAdaptiveRoutingIncidentQuery } from "@/lib/store/apis/adaptiveRoutingApi";
import type { AdaptiveRoutingConfig, IncidentDetail, IncidentStatus } from "@/lib/types/adaptiveRouting";
import { Link } from "@tanstack/react-router";
import { ChevronLeft, ChevronRight } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { NextCheck, StateBadge, useReasonLabel, useReleaseHolds } from "./shared";
import { formatDuration } from "./utils";

export function statusBadgeClass(status: IncidentStatus): string {
	switch (status) {
		case "needs_attention":
			return "border-red-200 bg-red-50 text-red-700 dark:border-red-800 dark:bg-red-950/30 dark:text-red-400";
		case "mitigated":
			return "border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-800 dark:bg-amber-950/30 dark:text-amber-400";
		case "recovering":
			return "border-blue-200 bg-blue-50 text-blue-700 dark:border-blue-800 dark:bg-blue-950/30 dark:text-blue-400";
		case "resolved":
			return "border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-800 dark:bg-emerald-950/30 dark:text-emerald-400";
		default:
			return "border-border bg-muted/50 text-muted-foreground";
	}
}

export function StatusBadge({ status }: { status: IncidentStatus }) {
	const { t } = useTranslation("config");
	return (
		<Badge variant="outline" className={cn("font-normal", statusBadgeClass(status))}>
			{t(`adaptiveRouting.statuses.${status}`)}
		</Badge>
	);
}

/** "provider · model · key" for an incident. */
export function useIncidentWhere() {
	const { t } = useTranslation("config");
	return (i: { scope: string; provider: string; model: string | null; key_name: string | null; key_id: string | null }) => {
		const parts = [i.provider];
		if (i.scope !== "key" && i.model) parts.push(i.model);
		if (i.scope !== "provider_model") parts.push(i.key_name || i.key_id || "");
		if (i.scope === "key") parts.push(t("adaptiveRouting.holds.everyModel"));
		return parts.filter(Boolean).join(" · ");
	};
}

export function useActionsText() {
	const { t } = useTranslation("config");
	return (a: IncidentDetail["actions"]) => {
		const out: string[] = [];
		if (a.held_key) out.push(t("adaptiveRouting.actions.heldKey"));
		if (a.moved_traffic_off) out.push(t("adaptiveRouting.actions.movedOff"));
		if (a.less_traffic) out.push(t("adaptiveRouting.actions.lessTraffic"));
		if (a.checks > 0) out.push(t("adaptiveRouting.actions.checked", { count: a.checks }));
		return out.join(", ") || "—";
	};
}

function Section({ title, children }: { title: string; children: ReactNode }) {
	return (
		<section className="flex flex-col gap-2">
			<h4 className="text-sm font-semibold">{title}</h4>
			{children}
		</section>
	);
}

function Row({ label, value }: { label: string; value: ReactNode }) {
	return (
		<div className="grid grid-cols-[180px_1fr] gap-2 text-sm">
			<span className="text-muted-foreground">{label}</span>
			<span className="min-w-0 break-words">{value}</span>
		</div>
	);
}

const SETTING_KEYS: (keyof AdaptiveRoutingConfig)[] = [
	"direction_selection_enabled",
	"route_selection_enabled",
	"append_fallbacks_to_pinned",
	"reroute_failed_directions",
	"reroute_target",
	"prune_failed_fallbacks",
	"history_enabled",
	"history_retention_days",
	"snapshot_persist_interval_seconds",
];

/** Incident details, with arrows to move through the list it was opened from. */
export function IncidentDetailSheet({
	id,
	ids,
	onSelect,
	onClose,
}: {
	id: string | null;
	ids: string[];
	onSelect: (id: string) => void;
	onClose: () => void;
}) {
	const { t } = useTranslation("config");
	const reason = useReasonLabel();
	const where = useIncidentWhere();
	const actionsText = useActionsText();
	const { release, isReleasing, canUpdate } = useReleaseHolds();
	const { data: d, isFetching } = useGetAdaptiveRoutingIncidentQuery(id ?? "", { skip: !id });
	const pos = id ? ids.indexOf(id) : -1;
	const yes = (v: unknown) =>
		typeof v === "boolean" ? (v ? t("adaptiveRouting.common.on") : t("adaptiveRouting.common.off")) : String(v);
	return (
		<Sheet open={!!id} onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[860px] overflow-y-auto p-0 pt-4" data-testid="adaptive-incident-sheet">
				<SheetHeader className="px-6">
					<div className="flex items-center gap-2">
						<SheetTitle className="min-w-0 flex-1 truncate">{d ? where(d) : t("adaptiveRouting.incidents.detailTitle")}</SheetTitle>
						<Button variant="ghost" size="icon" disabled={pos <= 0} onClick={() => onSelect(ids[pos - 1])} aria-label={t("adaptiveRouting.incidents.previous")}>
							<ChevronLeft className="h-4 w-4" />
						</Button>
						<Button
							variant="ghost"
							size="icon"
							disabled={pos < 0 || pos >= ids.length - 1}
							onClick={() => onSelect(ids[pos + 1])}
							aria-label={t("adaptiveRouting.incidents.next")}
						>
							<ChevronRight className="h-4 w-4" />
						</Button>
					</div>
					<SheetDescription>{d?.cause ?? (isFetching ? t("adaptiveRouting.common.loading") : "")}</SheetDescription>
				</SheetHeader>
				{d && (
					<div className="flex flex-col gap-6 px-6 pb-8">
						<Section title={t("adaptiveRouting.incidents.overview")}>
							<Row label={t("adaptiveRouting.incidents.status")} value={<StatusBadge status={d.status} />} />
							<Row label={t("adaptiveRouting.incidents.where")} value={where(d)} />
							<Row label={t("adaptiveRouting.incidents.scope")} value={t(`adaptiveRouting.scopes.${d.scope}`)} />
							<Row label={t("adaptiveRouting.incidents.reason")} value={reason(d.reason)} />
							{d.message && <Row label={t("adaptiveRouting.incidents.message")} value={<code className="text-xs">{d.message}</code>} />}
							<Row label={t("adaptiveRouting.incidents.opened")} value={new Date(d.opened_at).toLocaleString()} />
							<Row label={t("adaptiveRouting.incidents.duration")} value={formatDuration(d.duration_ms)} />
							<Row label={t("adaptiveRouting.incidents.stateNow")} value={<StateBadge state={d.state_now} />} />
							<Row label={t("adaptiveRouting.incidents.worstState")} value={<StateBadge state={d.worst_state} />} />
							<Row label={t("adaptiveRouting.incidents.nodesAffected")} value={d.nodes.length} />
							<Row label={t("adaptiveRouting.incidents.whatItDid")} value={actionsText(d.actions)} />
							{d.attention && (
								<div className="rounded-md border border-red-200 bg-red-50/50 p-3 text-sm dark:border-red-900 dark:bg-red-950/20">
									<div className="font-medium">{d.attention.why}</div>
									<div className="text-muted-foreground">{d.attention.what_to_do}</div>
								</div>
							)}
						</Section>
						{d.hold && (
							<Section title={t("adaptiveRouting.incidents.heldKey")}>
								<Row label={t("adaptiveRouting.holds.reason")} value={reason(d.hold.reason)} />
								{d.hold.message && <Row label={t("adaptiveRouting.incidents.message")} value={<code className="text-xs">{d.hold.message}</code>} />}
								<Row label={t("adaptiveRouting.holds.heldFor")} value={formatDuration(Date.now() - d.hold.since)} />
								<Row label={t("adaptiveRouting.holds.nextCheck")} value={<NextCheck hold={d.hold} />} />
								<Row label={t("adaptiveRouting.incidents.checksDone")} value={d.hold.checks} />
								<div>
									<Button
										size="sm"
										disabled={!canUpdate || isReleasing}
										onClick={() =>
											d.hold && release({ provider: d.hold.provider, key_id: d.hold.key_id, model: d.hold.model ?? undefined })
										}
										data-testid="adaptive-incident-release"
									>
										{t("adaptiveRouting.holds.releaseKey")}
									</Button>
								</div>
							</Section>
						)}
						<Section title={t("adaptiveRouting.incidents.figures")}>
							<Row label={t("adaptiveRouting.figures.failed")} value={d.figures.requests_failed} />
							<Row label={t("adaptiveRouting.figures.saved")} value={d.figures.requests_saved} />
							<Row label={t("adaptiveRouting.incidents.keptOnIt")} value={d.figures.kept_on_failing} />
							<Row label={t("adaptiveRouting.incidents.failedChecks")} value={d.figures.failed_checks} />
							<Row label={t("adaptiveRouting.incidents.refusedAgain")} value={d.figures.refused_again} />
						</Section>
						<Section title={t("adaptiveRouting.incidents.recentChanges")}>
							{d.recent_changes.length === 0 ? (
								<span className="text-muted-foreground text-sm">{t("adaptiveRouting.figures.none")}</span>
							) : (
								d.recent_changes.map((c, i) => (
									<Row
										key={i}
										label={new Date(c.at).toLocaleString()}
										value={`${t(`adaptiveRouting.changes.${c.kind}`)}${c.detail ? ` — ${c.detail}` : ""}`}
									/>
								))
							)}
						</Section>
						<Section title={t("adaptiveRouting.incidents.impactedNodes")}>
							{d.nodes.map((n) => (
								<Row
									key={n.node}
									label={`${n.node}${n.region ? ` (${n.region})` : ""}`}
									value={
										<span className="flex items-center gap-2">
											<StateBadge state={n.state} />
											{n.from_peer && <Badge variant="outline">{t("adaptiveRouting.holds.fromPeer")}</Badge>}
										</span>
									}
								/>
							))}
						</Section>
						<Section title={t("adaptiveRouting.incidents.events")}>
							{d.events.length === 0 ? (
								<span className="text-muted-foreground text-sm">{t("adaptiveRouting.figures.none")}</span>
							) : (
								<ol className="flex flex-col gap-1 text-sm">
									{d.events.map((e, i) => (
										<li key={i} className="grid grid-cols-[180px_110px_1fr] gap-2">
											<span className="text-muted-foreground">{new Date(e.at).toLocaleString()}</span>
											<span>{t(`adaptiveRouting.eventKinds.${e.kind}`)}</span>
											<span className="min-w-0 break-words">{e.detail}</span>
										</li>
									))}
								</ol>
							)}
						</Section>
						{d.what_would_help.length > 0 && (
							<Section title={t("adaptiveRouting.incidents.whatWouldHelp")}>
								<ul className="flex list-disc flex-col gap-1 pl-5 text-sm">
									{d.what_would_help.map((h, i) => (
										<li key={i}>
											{h.link ? (
												<Link to={h.link} className="underline">
													{h.text}
												</Link>
											) : (
												h.text
											)}
										</li>
									))}
								</ul>
							</Section>
						)}
						<Section title={t("adaptiveRouting.incidents.settingsInEffect")}>
							{SETTING_KEYS.map((k) => (
								<Row key={k} label={t(`adaptiveRouting.settings.fields.${k}.label`)} value={yes(d.settings?.[k])} />
							))}
						</Section>
					</div>
				)}
			</SheetContent>
		</Sheet>
	);
}
