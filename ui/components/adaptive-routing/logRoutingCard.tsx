import { Badge } from "@/components/ui/badge";
import type { LogRoutingPanelProps } from "@/lib/registries/logs";
import { Link } from "@tanstack/react-router";
import { Shuffle } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { StateBadge, useReasonLabel } from "./shared";
import { type AnyState, albFields, setSharedView } from "./utils";

function Row({ label, children }: { label: string; children: ReactNode }) {
	return (
		<div className="grid grid-cols-[120px_1fr] gap-3 text-sm">
			<span className="text-muted-foreground">{label}</span>
			<div className="flex min-w-0 flex-wrap items-center gap-1.5">{children}</div>
		</div>
	);
}

/** What adaptive routing decided for a request, from its `ogr_alb_*` log metadata. Renders nothing without them. */
export function AdaptiveRoutingLogCard({ log }: LogRoutingPanelProps) {
	const { t } = useTranslation("config");
	const reason = useReasonLabel();
	const f = albFields(log.metadata);
	if (!f) return null;
	const decision = (d?: string) =>
		d ? t(`adaptiveRouting.decisions.${d}` as "adaptiveRouting.decisions.selected", { defaultValue: d }) : "—";
	const keyDecision = (d?: string) =>
		d ? t(`adaptiveRouting.keyDecisions.${d}` as "adaptiveRouting.keyDecisions.weighted", { defaultValue: d }) : "—";
	const requested = [f.requestedProvider, f.requestedModel].filter(Boolean).join("/");
	return (
		<div className="rounded-sm border" data-testid="adaptive-routing-log-card">
			<div className="flex items-center gap-2 border-b px-4 py-2.5">
				<Shuffle className="h-4 w-4" />
				<span className="text-sm font-medium">{t("adaptiveRouting.log.title")}</span>
				{f.region && <Badge variant="outline">{f.region}</Badge>}
				<Link
					to="/workspace/adaptive-routing"
					className="text-muted-foreground ml-auto text-xs underline"
					onClick={() => setSharedView({ window: "1h", provider: f.requestedProvider ?? log.provider, model: "" })}
					data-testid="adaptive-routing-log-history-link"
				>
					{t("adaptiveRouting.log.viewHistory")}
				</Link>
			</div>
			<div className="flex flex-col gap-2 px-4 py-3">
				<Row label={t("adaptiveRouting.log.decision")}>
					<span>{decision(f.decision)}</span>
					{f.rerouted && (
						<span className="text-muted-foreground">
							{t("adaptiveRouting.log.movedFromTo", {
								from: requested || "—",
								to: `${log.provider}/${log.model}`,
								target: f.rerouteTarget
									? t(`adaptiveRouting.settings.rerouteTargets.${f.rerouteTarget}` as "adaptiveRouting.settings.rerouteTargets.pool", {
											defaultValue: f.rerouteTarget,
										})
									: "",
							})}
						</span>
					)}
				</Row>
				<Row label={t("adaptiveRouting.log.fallback")}>
					<span>{f.fallbackAdded ? t("adaptiveRouting.log.fallbackAdded") : t("adaptiveRouting.log.noFallbackAdded")}</span>
				</Row>
				<Row label={t("adaptiveRouting.log.provider")}>
					{f.directionState ? <StateBadge state={f.directionState as AnyState} /> : <span>—</span>}
					{f.excludedProviders.length > 0 && <span className="text-muted-foreground">{t("adaptiveRouting.log.passedOver")}</span>}
					{f.excludedProviders.map((p) => (
						<Badge key={p.name} variant="outline" className="font-normal">
							{p.name}
							{p.why ? `: ${p.why}` : ""}
						</Badge>
					))}
				</Row>
				<Row label={t("adaptiveRouting.log.key")}>
					{(log.selected_key?.name || log.selected_key_id) && <span>{log.selected_key?.name || log.selected_key_id}</span>}
					{f.routeState && <StateBadge state={f.routeState as AnyState} />}
					<span className="text-muted-foreground">{keyDecision(f.keyDecision)}</span>
					{f.excludedKeys.length > 0 && <span className="text-muted-foreground">{t("adaptiveRouting.log.skipped")}</span>}
					{f.excludedKeys.map((k) => (
						<Badge key={k.name} variant="outline" className="font-normal">
							{k.name}
							{k.why ? `: ${k.why}` : ""}
						</Badge>
					))}
				</Row>
				{f.failureClass && (
					<Row label={t("adaptiveRouting.log.failedAs")}>
						<span>{reason(f.failureClass)}</span>
					</Row>
				)}
			</div>
		</div>
	);
}
