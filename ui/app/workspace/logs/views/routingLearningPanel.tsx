import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { getErrorMessage } from "@/lib/store";
import { useGetRoutingOutcomeQuery, useRecordRoutingOutcomeMutation } from "@/lib/store/apis/routingLearningApi";
import type { LogEntry } from "@/lib/types/logs";
import type { OutcomeLabel, RoutingOutcome } from "@/lib/types/routingLearning";
import { canRecordOutcome, formatCount, formatMean, parseLearningFeedback, parseLearningTrace } from "@/lib/utils/routingLearning";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { LoaderCircle, ThumbsDown, ThumbsUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import CollapsibleBox from "./collapsibleBox";

// RoutingLearningPanel shows what router learning made of this request: the decision a
// learning rule or router logged (log.metadata.ogr_learning), the outcome recorded for it,
// and buttons that record one when none is. Renders nothing for a request no routing rule
// or model router routed.
export function RoutingLearningPanel({ log }: { log: LogEntry }) {
	const { t } = useTranslation("observability", { keyPrefix: "logs.detail.learning" });
	const metadata = log.metadata as Record<string, unknown> | undefined;
	const trace = parseLearningTrace(metadata);
	const feedback = parseLearningFeedback(metadata);
	const eligible = canRecordOutcome({ ...log, metadata });
	const canRecordRule = useRbac(RbacResource.RoutingRules, RbacOperation.Update);
	const canRecordRouter = useRbac(RbacResource.Routers, RbacOperation.Update);
	const canRecord = canRecordRule || canRecordRouter;
	const { data: outcome, isLoading } = useGetRoutingOutcomeQuery(log.id, { skip: !eligible });
	const [recordOutcome, { isLoading: isRecording }] = useRecordRoutingOutcomeMutation();

	if (!eligible && !feedback) return null;

	const record = async (label: OutcomeLabel) => {
		try {
			const result = await recordOutcome({ log_id: log.id, outcome: label }).unwrap();
			toast.success(result.duplicate ? t("recordedDuplicate") : t("recorded", { outcome: t(`outcomes.${label}`) }), {
				position: "top-right",
			});
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const scores = trace?.scores ? Object.entries(trace.scores) : [];

	return (
		<CollapsibleBox title={t("title")} collapsedHeight={320} onCopy={() => JSON.stringify({ decision: trace, outcome, feedback }, null, 2)}>
			<div className="space-y-3 px-4 py-3 text-xs md:px-6" data-testid="log-routing-learning">
				{trace && (
					<div className="space-y-2" data-testid="log-routing-learning-decision">
						<div className="flex flex-wrap items-center gap-2">
							{trace.mode && <Badge variant="secondary">{t(`modes.${trace.mode}`, { defaultValue: trace.mode })}</Badge>}
							{trace.action && <Badge variant="outline">{t(`actions.${trace.action}`, { defaultValue: trace.action })}</Badge>}
							{trace.reason && (
								<span className="text-muted-foreground">{t(`reasons.${trace.reason}`, { defaultValue: trace.reason })}</span>
							)}
						</div>
						<dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1">
							{(trace.name || trace.subject) && (
								<>
									<dt className="text-muted-foreground">{t("subject")}</dt>
									<dd className="font-mono">{trace.name ? `${trace.name} (${trace.subject})` : trace.subject}</dd>
								</>
							)}
							{trace.base && (
								<>
									<dt className="text-muted-foreground">{t("base")}</dt>
									<dd className="font-mono">{trace.base}</dd>
								</>
							)}
							{trace.proposal && (
								<>
									<dt className="text-muted-foreground">{t("proposal")}</dt>
									<dd className="font-mono">{trace.proposal}</dd>
								</>
							)}
							{trace.chosen && (
								<>
									<dt className="text-muted-foreground">{t("chosen")}</dt>
									<dd className="font-mono">{trace.chosen}</dd>
								</>
							)}
							{trace.samples !== undefined && (
								<>
									<dt className="text-muted-foreground">{t("samples")}</dt>
									<dd className="tabular-nums">{formatCount(trace.samples)}</dd>
								</>
							)}
						</dl>
						{scores.length > 0 && (
							<table className="w-full border-collapse">
								<thead>
									<tr className="border-border text-muted-foreground border-b">
										<th className="py-1 pr-4 text-left font-medium">{t("route")}</th>
										<th className="py-1 pr-4 text-right font-medium">{t("posteriorMean")}</th>
										<th className="py-1 pr-4 text-right font-medium">{t("score")}</th>
										<th className="py-1 text-right font-medium">{t("samples")}</th>
									</tr>
								</thead>
								<tbody>
									{scores.map(([route, score]) => (
										<tr key={route} className="border-border/50 border-b last:border-0">
											<td className="py-1.5 pr-4 font-mono">{route}</td>
											<td className="py-1.5 pr-4 text-right tabular-nums">{formatMean(score.posterior_mean)}</td>
											<td className="py-1.5 pr-4 text-right tabular-nums">{score.score?.toFixed(3) ?? "-"}</td>
											<td className="py-1.5 text-right tabular-nums">{formatCount(score.samples)}</td>
										</tr>
									))}
								</tbody>
							</table>
						)}
					</div>
				)}

				{eligible && (
					<div className="border-border space-y-2 border-t pt-3 first:border-0 first:pt-0" data-testid="log-routing-outcome">
						<p className="text-muted-foreground font-medium">{t("outcome")}</p>
						{isLoading ? (
							<LoaderCircle className="text-muted-foreground size-4 animate-spin" />
						) : outcome ? (
							<OutcomeSummary outcome={outcome} />
						) : (
							<div className="flex flex-wrap items-center gap-2">
								<span className="text-muted-foreground">{t("noOutcome")}</span>
								<Button
									size="sm"
									variant="outline"
									onClick={() => void record("success")}
									disabled={!canRecord || isRecording}
									data-testid="log-routing-outcome-success"
								>
									<ThumbsUp className="size-3.5" />
									{t("markSuccess")}
								</Button>
								<Button
									size="sm"
									variant="outline"
									onClick={() => void record("failure")}
									disabled={!canRecord || isRecording}
									data-testid="log-routing-outcome-failure"
								>
									<ThumbsDown className="size-3.5" />
									{t("markFailure")}
								</Button>
							</div>
						)}
					</div>
				)}

				{feedback?.log_id && (
					<p
						className="text-muted-foreground border-border border-t pt-3 first:border-0 first:pt-0"
						data-testid="log-routing-learning-feedback"
					>
						{t("feedbackGiven", {
							outcome: t(`outcomes.${(feedback.value ?? 0) >= 0.5 ? "success" : "failure"}`),
							logId: feedback.log_id,
							source: t(`sources.${feedback.source ?? "api"}`, { defaultValue: feedback.source ?? "" }),
						})}
					</p>
				)}
			</div>
		</CollapsibleBox>
	);
}

function OutcomeSummary({ outcome }: { outcome: RoutingOutcome }) {
	const { t } = useTranslation("observability", { keyPrefix: "logs.detail.learning" });
	const label = outcome.value >= 1 ? "success" : outcome.value <= 0 ? "failure" : null;
	return (
		<div className="flex flex-wrap items-center gap-2" data-testid="log-routing-outcome-recorded">
			<Badge variant={label === "success" ? "success" : label === "failure" ? "destructive" : "secondary"}>
				{label ? t(`outcomes.${label}`) : t("scoreValue", { score: outcome.value.toFixed(2) })}
			</Badge>
			<span className="font-mono">{outcome.route}</span>
			<span className="text-muted-foreground">{t(`sources.${outcome.source}`, { defaultValue: outcome.source })}</span>
			{!outcome.counted && <Badge variant="outline">{t("notCounted")}</Badge>}
			{outcome.reason && <span className="text-muted-foreground">— {outcome.reason}</span>}
		</div>
	);
}
