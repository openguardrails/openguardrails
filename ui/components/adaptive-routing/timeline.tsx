import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { cn } from "@/lib/utils";
import type { IncidentRef, TimelineBucket, TimelineRow } from "@/lib/types/adaptiveRouting";
import { ChartLine, ChevronDown, ChevronRight, CircleHelp } from "lucide-react";
import { Fragment, useState } from "react";
import { useTranslation } from "react-i18next";
import { StateBadge } from "./shared";
import { heldHatchStyle, stateDotClass } from "./utils";

function Dot({ bucket, bucketMs }: { bucket: TimelineBucket; bucketMs: number }) {
	const { t } = useTranslation("config");
	const from = new Date(bucket.t).toLocaleString();
	const to = new Date(bucket.t + bucketMs).toLocaleTimeString();
	return (
		<Tooltip>
			<TooltipTrigger asChild>
				<span className="relative flex h-4 min-w-0 flex-1 items-center justify-center">
					<span
						className={cn("block h-3 w-full max-w-3 rounded-full", stateDotClass(bucket.state))}
						style={heldHatchStyle(bucket.held)}
						data-state={bucket.state ?? "none"}
					/>
					{bucket.state !== null && bucket.coverage < 1 && (
						<span className="absolute -bottom-0.5 left-1/2 h-1 w-1 -translate-x-1/2 rounded-full bg-zinc-500" />
					)}
				</span>
			</TooltipTrigger>
			<TooltipContent>
				<div className="text-xs">
					<div>
						{from} – {to}
					</div>
					<div>
						{bucket.state ? t(`adaptiveRouting.states.${bucket.state}`) : t("adaptiveRouting.states.noData")}
						{bucket.held ? ` · ${t(`adaptiveRouting.legend.${bucket.held === "rate_limit" ? "heldRateLimit" : "held"}`)}` : ""}
						{bucket.score !== null ? ` · ${t("adaptiveRouting.dashboard.score", { score: Math.round(bucket.score) })}` : ""}
					</div>
					{bucket.state !== null && bucket.coverage < 1 && (
						<div>{t("adaptiveRouting.legend.missingSamples")}</div>
					)}
				</div>
			</TooltipContent>
		</Tooltip>
	);
}

export function TimelineLegend() {
	const { t } = useTranslation("config");
	const swatch = (cls: string, label: string, style?: React.CSSProperties) => (
		<div className="flex items-center gap-2 text-xs">
			<span className={cn("inline-block h-3 w-3 rounded-full", cls)} style={style} />
			{label}
		</div>
	);
	return (
		<Popover>
			<PopoverTrigger asChild>
				<Button variant="ghost" size="icon" className="h-6 w-6" aria-label={t("adaptiveRouting.legend.title")}>
					<CircleHelp className="h-4 w-4" />
				</Button>
			</PopoverTrigger>
			<PopoverContent className="w-72">
				<div className="flex flex-col gap-2">
					<div className="text-sm font-medium">{t("adaptiveRouting.legend.title")}</div>
					{swatch(stateDotClass("healthy"), t("adaptiveRouting.states.healthy"))}
					{swatch(stateDotClass("degraded"), t("adaptiveRouting.states.degraded"))}
					{swatch(stateDotClass("failed"), t("adaptiveRouting.states.failed"))}
					{swatch(stateDotClass("recovering"), t("adaptiveRouting.states.recovering"))}
					{swatch("bg-red-100", t("adaptiveRouting.legend.held"), heldHatchStyle("held"))}
					{swatch("bg-amber-100", t("adaptiveRouting.legend.heldRateLimit"), heldHatchStyle("rate_limit"))}
					{swatch(stateDotClass(null), t("adaptiveRouting.states.noData"))}
					<div className="flex items-center gap-2 text-xs">
						<span className="relative inline-block h-3 w-3 rounded-full bg-emerald-500">
							<span className="absolute -bottom-1 left-1/2 h-1 w-1 -translate-x-1/2 rounded-full bg-zinc-500" />
						</span>
						{t("adaptiveRouting.legend.missingSamples")}
					</div>
					<p className="text-muted-foreground text-xs">{t("adaptiveRouting.legend.hint")}</p>
				</div>
			</PopoverContent>
		</Popover>
	);
}

function IncidentsLane({
	incidents,
	from,
	to,
	onOpen,
}: {
	incidents: IncidentRef[];
	from: number;
	to: number;
	onOpen: (id: string) => void;
}) {
	const { t } = useTranslation("config");
	const span = Math.max(1, to - from);
	return (
		<div className="relative h-5 w-full">
			{incidents.map((i, n) => {
				const start = Math.max(from, i.opened_at);
				const end = Math.min(to, i.ended_at ?? to);
				const left = ((start - from) / span) * 100;
				const width = Math.max(0.8, ((end - start) / span) * 100);
				return (
					<Tooltip key={i.id}>
						<TooltipTrigger asChild>
							<button
								type="button"
								onClick={() => onOpen(i.id)}
								className={cn(
									"absolute h-2 rounded-sm",
									i.status === "needs_attention" ? "bg-red-500" : i.status === "resolved" ? "bg-zinc-400" : "bg-amber-400",
								)}
								style={{ left: `${left}%`, width: `${width}%`, top: `${(n % 2) * 8 + 2}px` }}
								data-testid={`adaptive-incident-bar-${i.id}`}
							/>
						</TooltipTrigger>
						<TooltipContent>
							<div className="text-xs">
								{i.provider}
								{i.model ? ` · ${i.model}` : ""}
								{i.key_name ? ` · ${i.key_name}` : ""} — {t(`adaptiveRouting.statuses.${i.status}`)}
							</div>
						</TooltipContent>
					</Tooltip>
				);
			})}
		</div>
	);
}

export function Timeline({
	rows,
	incidents,
	from,
	to,
	bucketMs,
	onOpenIncident,
	onOpenScore,
	onOpenHolds,
}: {
	rows: TimelineRow[];
	incidents: IncidentRef[];
	from: number;
	to: number;
	bucketMs: number;
	onOpenIncident: (id: string) => void;
	onOpenScore: (target: { provider: string; model: string; key_id?: string; label: string }) => void;
	onOpenHolds: (provider: string) => void;
}) {
	const { t } = useTranslation("config");
	const [open, setOpen] = useState<Set<string>>(new Set());
	const toggle = (id: string) =>
		setOpen((prev) => {
			const next = new Set(prev);
			if (next.has(id)) next.delete(id);
			else next.add(id);
			return next;
		});
	return (
		<div className="flex flex-col gap-1" data-testid="adaptive-timeline">
			<div className="grid grid-cols-[minmax(220px,280px)_1fr_32px] items-center gap-3">
				<span className="text-muted-foreground text-xs">{t("adaptiveRouting.dashboard.incidentsLane")}</span>
				<IncidentsLane incidents={incidents} from={from} to={to} onOpen={onOpenIncident} />
				<span />
			</div>
			{rows.length === 0 && <div className="text-muted-foreground py-10 text-center text-sm">{t("adaptiveRouting.dashboard.noRows")}</div>}
			{rows.map((row) => {
				const id = `${row.provider}/${row.model}`;
				const expanded = open.has(id);
				return (
					<Fragment key={id}>
						<div className="grid grid-cols-[minmax(220px,280px)_1fr_32px] items-center gap-3 border-t py-1.5">
							<div className="flex min-w-0 items-center gap-1">
								<Button variant="ghost" size="icon" className="h-6 w-6 shrink-0" onClick={() => toggle(id)} aria-label={t("adaptiveRouting.dashboard.toggleKeys")}>
									{expanded ? <ChevronDown className="h-4 w-4" /> : <ChevronRight className="h-4 w-4" />}
								</Button>
								<div className="min-w-0">
									<div className="truncate text-sm font-medium" title={id}>
										{row.provider} · {row.model}
									</div>
									<div className="flex items-center gap-1">
										<StateBadge state={row.state} className="h-5 text-[11px]" />
										{row.held_keys > 0 && (
											<Badge
												variant="outline"
												className="h-5 cursor-pointer border-red-200 text-[11px] text-red-700 dark:text-red-400"
												onClick={() => onOpenHolds(row.provider)}
											>
												{t("adaptiveRouting.dashboard.keysHeld", { count: row.held_keys })}
											</Badge>
										)}
									</div>
								</div>
							</div>
							<div className="flex gap-0.5">
								{row.buckets.map((b) => (
									<Dot key={b.t} bucket={b} bucketMs={bucketMs} />
								))}
							</div>
							<Button
								variant="ghost"
								size="icon"
								className="h-6 w-6"
								onClick={() => onOpenScore({ provider: row.provider, model: row.model, label: id })}
								aria-label={t("adaptiveRouting.score.open")}
							>
								<ChartLine className="h-4 w-4" />
							</Button>
						</div>
						{expanded &&
							row.keys.map((k) => (
								<div key={`${id}/${k.key_id}`} className="grid grid-cols-[minmax(220px,280px)_1fr_32px] items-center gap-3 py-1">
									<div className="flex min-w-0 items-center gap-2 pl-8">
										<span className="truncate text-sm" title={k.key_id}>
											{k.key_name || k.key_id}
										</span>
										{k.held ? (
											<Badge
												variant="outline"
												className="h-5 cursor-pointer border-red-200 text-[11px] text-red-700 dark:text-red-400"
												onClick={() => onOpenHolds(row.provider)}
											>
												{t("adaptiveRouting.dashboard.heldChip")}
											</Badge>
										) : (
											<StateBadge state={k.state} className="h-5 text-[11px]" />
										)}
									</div>
									<div className="flex gap-0.5">
										{k.buckets.map((b) => (
											<Dot key={b.t} bucket={b} bucketMs={bucketMs} />
										))}
									</div>
									<Button
										variant="ghost"
										size="icon"
										className="h-6 w-6"
										onClick={() =>
											onOpenScore({ provider: row.provider, model: row.model, key_id: k.key_id, label: `${id} · ${k.key_name || k.key_id}` })
										}
										aria-label={t("adaptiveRouting.score.open")}
									>
										<ChartLine className="h-4 w-4" />
									</Button>
								</div>
							))}
					</Fragment>
				);
			})}
		</div>
	);
}
