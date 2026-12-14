import { formatLabelProbabilities, formatProbability, formatSignalValue, parseLoggedSignals, parseSignalLock } from "@/lib/utils/signals";
import { useTranslation } from "react-i18next";
import CollapsibleBox from "./collapsibleBox";

// SignalAnswersTable shows what each signal answered for this request
// (log.metadata.ogr_signals): the value routing rules read, its probability
// and confidence, the call's latency and model, why an answer is unknown,
// answers reused from the tool loop's human turn or the session, and a route
// kept on its provider because of provider-bound reasoning state.
// Renders nothing when the request asked no signal.
export function SignalAnswersTable({ metadata }: { metadata: Record<string, unknown> | undefined }) {
	const { t } = useTranslation("observability", { keyPrefix: "logs.detail.signals" });
	const rows = parseLoggedSignals(metadata);
	const lock = parseSignalLock(metadata);
	if (rows.length === 0) return null;
	return (
		<CollapsibleBox
			title={t("title", { count: rows.length })}
			collapsedHeight={200}
			onCopy={() => JSON.stringify(Object.fromEntries(rows.map(({ name, known: _known, ...answer }) => [name, answer])), null, 2)}
		>
			<div className="overflow-x-auto px-4 py-3 md:px-6" data-testid="log-signal-answers">
				<table className="w-full border-collapse text-xs">
					<thead>
						<tr className="border-border text-muted-foreground border-b">
							<th className="py-1 pr-4 text-left font-medium">{t("name")}</th>
							<th className="py-1 pr-4 text-left font-medium">{t("value")}</th>
							<th className="py-1 pr-4 text-left font-medium">{t("probability")}</th>
							<th className="py-1 pr-4 text-left font-medium">{t("confidence")}</th>
							<th className="py-1 pr-4 text-left font-medium">{t("latency")}</th>
							<th className="py-1 text-left font-medium">{t("model")}</th>
						</tr>
					</thead>
					<tbody>
						{rows.map((row) => (
							<tr key={row.name} className="border-border/50 border-b last:border-0">
								<td className="py-1.5 pr-4 font-mono">
									{row.name}
									{row.shared && <span className="text-muted-foreground ml-1.5 font-sans">({t("shared")})</span>}
									{row.reused && (
										<span className="text-muted-foreground ml-1.5 font-sans" data-testid={`log-signal-reused-${row.name}`}>
											({t(row.reused === "tool_loop" ? "reusedToolLoop" : "reusedSession")})
										</span>
									)}
								</td>
								<td className="py-1.5 pr-4 font-mono" title={formatLabelProbabilities(row.probabilities) || undefined}>
									{row.known ? (
										formatSignalValue(row.value)
									) : (
										<span className="text-muted-foreground font-sans" title={row.error}>
											{row.error ? t("failed") : t("unknown")}
										</span>
									)}
								</td>
								<td className="py-1.5 pr-4 tabular-nums">{formatProbability(row.probability)}</td>
								<td className="py-1.5 pr-4 tabular-nums">{formatProbability(row.confidence)}</td>
								<td className="py-1.5 pr-4 tabular-nums">
									{row.latency_ms !== undefined ? t("latencyValue", { ms: Math.round(row.latency_ms) }) : ""}
								</td>
								<td className="text-muted-foreground py-1.5 font-mono">{row.model}</td>
							</tr>
						))}
					</tbody>
				</table>
				{lock && (
					<p className="text-muted-foreground mt-2 text-[11px]" data-testid="log-signal-lock">
						{t("locked", { kept: lock.kept, proposed: lock.proposed, state: lock.state })}
					</p>
				)}
				{rows.some((row) => row.error) && (
					<ul className="text-destructive mt-2 space-y-0.5 text-[11px]">
						{rows
							.filter((row) => row.error)
							.map((row) => (
								<li key={row.name}>
									<span className="font-mono">{row.name}</span>: {row.error}
								</li>
							))}
					</ul>
				)}
			</div>
		</CollapsibleBox>
	);
}
