import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { useGetAdaptiveRoutingScoreQuery } from "@/lib/store/apis/adaptiveRoutingApi";
import { CartesianGrid, Legend, Line, LineChart, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";
import { useTranslation } from "react-i18next";

export interface ScoreTarget {
	provider: string;
	model: string;
	key_id?: string;
	label: string;
}

/** A provider's or key's routing score over the window, with what lowered and raised it. */
export function ScoreSheet({ target, from, to, onClose }: { target: ScoreTarget | null; from: number; to: number; onClose: () => void }) {
	const { t } = useTranslation("config");
	const { data, isFetching } = useGetAdaptiveRoutingScoreQuery(
		target ? { provider: target.provider, model: target.model, key_id: target.key_id, from, to } : { provider: "", model: "", from, to },
		{ skip: !target },
	);
	const points = data?.points ?? [];
	const fmt = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
	return (
		<Sheet open={!!target} onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[900px] overflow-y-auto p-0 pt-4" data-testid="adaptive-score-sheet">
				<SheetHeader className="px-6">
					<SheetTitle>{t("adaptiveRouting.score.title", { target: target?.label ?? "" })}</SheetTitle>
					<SheetDescription>{t("adaptiveRouting.score.description")}</SheetDescription>
				</SheetHeader>
				<div className="h-[380px] px-6 pb-6">
					{!isFetching && points.length === 0 ? (
						<div className="text-muted-foreground py-16 text-center text-sm">{t("adaptiveRouting.score.empty")}</div>
					) : (
						<ResponsiveContainer width="100%" height="100%">
							<LineChart data={points} margin={{ top: 8, right: 8, bottom: 8, left: -16 }}>
								<CartesianGrid strokeDasharray="3 3" className="stroke-zinc-200 dark:stroke-zinc-800" />
								<XAxis dataKey="t" tickFormatter={fmt} fontSize={11} />
								<YAxis domain={[0, 100]} fontSize={11} />
								<Tooltip labelFormatter={(v) => new Date(Number(v)).toLocaleString()} />
								<Legend />
								<Line type="monotone" dataKey="score" name={t("adaptiveRouting.score.score")} stroke="#10b981" dot={false} strokeWidth={2} />
								<Line type="monotone" dataKey="error_penalty" name={t("adaptiveRouting.score.errorPenalty")} stroke="#ef4444" dot={false} />
								<Line type="monotone" dataKey="latency_penalty" name={t("adaptiveRouting.score.latencyPenalty")} stroke="#f59e0b" dot={false} />
								<Line type="monotone" dataKey="load_penalty" name={t("adaptiveRouting.score.loadPenalty")} stroke="#8b5cf6" dot={false} />
								<Line type="monotone" dataKey="recovery_boost" name={t("adaptiveRouting.score.recoveryBoost")} stroke="#3b82f6" dot={false} />
							</LineChart>
						</ResponsiveContainer>
					)}
				</div>
			</SheetContent>
		</Sheet>
	);
}
