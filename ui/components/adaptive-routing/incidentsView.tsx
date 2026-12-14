import PageTitle from "@/components/pageTitle";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { useGetAdaptiveRoutingIncidentsQuery } from "@/lib/store/apis/adaptiveRoutingApi";
import type { FailureClass, IncidentSort } from "@/lib/types/adaptiveRouting";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ViewControls } from "./controls";
import { IncidentDetailSheet, StatusBadge, useActionsText, useIncidentWhere } from "./incidentDetail";
import { FigureTile, useReasonLabel } from "./shared";
import { formatDuration, useSharedView, windowMs } from "./utils";

const ALL = "__all__";
const SORTS: IncidentSort[] = ["attention", "newest", "oldest", "longest", "shortest"];
type FacetKey = "status" | "reason" | "scope" | "worst_state";
const FACETS: FacetKey[] = ["status", "reason", "scope", "worst_state"];

/** Every problem adaptive routing found, with filters, figures and details. */
export function AdaptiveRoutingIncidentsView() {
	const { t } = useTranslation("config");
	const reason = useReasonLabel();
	const where = useIncidentWhere();
	const actionsText = useActionsText();
	const view = useSharedView();
	const [now, setNow] = useState(() => Date.now());
	const [search, setSearch] = useState("");
	const q = useDebouncedValue(search, 300);
	const [sort, setSort] = useState<IncidentSort>("attention");
	const [facet, setFacet] = useState<Partial<Record<FacetKey, string>>>({});
	const [selected, setSelected] = useState<string | null>(null);
	const { data, isFetching, refetch } = useGetAdaptiveRoutingIncidentsQuery(
		{
			from: now - windowMs(view.window),
			to: now,
			provider: view.provider || undefined,
			model: view.model || undefined,
			q: q || undefined,
			sort,
			...facet,
		},
		{ pollingInterval: view.live ? 60_000 : 0, skipPollingIfUnfocused: true },
	);
	const incidents = data?.incidents ?? [];
	const providers = useMemo(() => Object.keys(data?.facets.provider ?? {}).sort(), [data]);
	const models = useMemo(() => Object.keys(data?.facets.model ?? {}).sort(), [data]);
	const facetLabel = (k: FacetKey, v: string) => {
		switch (k) {
			case "status":
				return t(`adaptiveRouting.statuses.${v}` as "adaptiveRouting.statuses.resolved", { defaultValue: v });
			case "reason":
				return reason(v as FailureClass);
			case "scope":
				return t(`adaptiveRouting.scopes.${v}` as "adaptiveRouting.scopes.key", { defaultValue: v });
			default:
				return t(`adaptiveRouting.states.${v}` as "adaptiveRouting.states.healthy", { defaultValue: v });
		}
	};
	const filtered = Object.values(facet).some(Boolean);
	return (
		<div className="flex w-full grow flex-col gap-4 p-4" data-testid="adaptive-incidents">
			<PageTitle title={t("adaptiveRouting.incidents.title")}>{t("adaptiveRouting.incidents.description")}</PageTitle>
			<ViewControls
				view={view}
				providers={providers}
				models={models}
				showHeldOnly={false}
				onRefresh={() => {
					setNow(Date.now());
					refetch();
				}}
				isFetching={isFetching}
			/>
			<div className="flex flex-wrap gap-3">
				<FigureTile
					label={t("adaptiveRouting.incidents.figureIncidents")}
					value={filtered || q ? `${data?.total ?? 0} / ${data?.window_total ?? 0}` : (data?.total ?? 0)}
					onClick={() => setFacet({})}
				/>
				<FigureTile
					label={t("adaptiveRouting.figures.needsAttention")}
					value={data?.figures.needs_attention ?? 0}
					onClick={() => setFacet({ status: "needs_attention" })}
					active={facet.status === "needs_attention"}
					testId="adaptive-figure-attention"
				/>
				<FigureTile label={t("adaptiveRouting.incidents.medianResolve")} value={formatDuration(data?.figures.median_time_to_resolve_ms)} />
				<FigureTile
					label={t("adaptiveRouting.incidents.longestOngoing")}
					value={formatDuration(data?.figures.longest_ongoing?.duration_ms)}
					onClick={data?.figures.longest_ongoing ? () => setSort("longest") : undefined}
				/>
			</div>
			<div className="flex flex-wrap items-center gap-3">
				<Input
					className="w-64"
					value={search}
					onChange={(e) => setSearch(e.target.value)}
					placeholder={t("adaptiveRouting.incidents.search")}
					data-testid="adaptive-incidents-search"
				/>
				{FACETS.map((k) => (
					<Select key={k} value={facet[k] || ALL} onValueChange={(v) => setFacet((cur) => ({ ...cur, [k]: v === ALL ? undefined : v }))}>
						<SelectTrigger className="w-48" data-testid={`adaptive-incidents-facet-${k}`}>
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							<SelectItem value={ALL}>{t(`adaptiveRouting.incidents.facets.${k}`)}</SelectItem>
							{Object.entries(data?.facets[k] ?? {}).map(([v, n]) => (
								<SelectItem key={v} value={v}>
									{facetLabel(k, v)} ({n})
								</SelectItem>
							))}
						</SelectContent>
					</Select>
				))}
				<Select value={sort} onValueChange={(v) => setSort(v as IncidentSort)}>
					<SelectTrigger className="ml-auto w-52" data-testid="adaptive-incidents-sort">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						{SORTS.map((s) => (
							<SelectItem key={s} value={s}>
								{t(`adaptiveRouting.incidents.sorts.${s}`)}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("adaptiveRouting.incidents.opened")}</TableHead>
							<TableHead>{t("adaptiveRouting.incidents.duration")}</TableHead>
							<TableHead>{t("adaptiveRouting.incidents.status")}</TableHead>
							<TableHead>{t("adaptiveRouting.incidents.where")}</TableHead>
							<TableHead>{t("adaptiveRouting.incidents.cause")}</TableHead>
							<TableHead>{t("adaptiveRouting.incidents.whatItDid")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isFetching && incidents.length === 0 && (
							<TableRow>
								<TableCell colSpan={6} className="text-muted-foreground py-8 text-center">
									{t("adaptiveRouting.incidents.empty")}
								</TableCell>
							</TableRow>
						)}
						{incidents.map((i) => (
							<TableRow key={i.id} className="cursor-pointer" onClick={() => setSelected(i.id)} data-testid={`adaptive-incident-row-${i.id}`}>
								<TableCell className="whitespace-nowrap">{new Date(i.opened_at).toLocaleString()}</TableCell>
								<TableCell>{formatDuration(i.duration_ms)}</TableCell>
								<TableCell>
									<StatusBadge status={i.status} />
								</TableCell>
								<TableCell className="max-w-64 truncate" title={where(i)}>
									{where(i)}
								</TableCell>
								<TableCell className="max-w-72">
									<div>{reason(i.reason)}</div>
									<div className="text-muted-foreground line-clamp-1 text-xs">{i.cause}</div>
								</TableCell>
								<TableCell>{actionsText(i.actions)}</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
			<IncidentDetailSheet id={selected} ids={incidents.map((i) => i.id)} onSelect={setSelected} onClose={() => setSelected(null)} />
		</div>
	);
}
