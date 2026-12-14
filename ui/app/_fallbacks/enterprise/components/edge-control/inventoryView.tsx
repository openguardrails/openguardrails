import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import FullPageLoader from "@/components/fullPageLoader";
import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { getLocale } from "@/lib/i18n";
import { useGetEdgeAppsQuery, useGetEdgeMCPServersQuery } from "@/lib/store";
import { EdgeKind } from "@/lib/types/edge";
import { cn } from "@/lib/utils";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Check, LayoutGrid, Server, X } from "lucide-react";
import { parseAsStringLiteral, useQueryState } from "nuqs";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { AppLabel, ApprovalBadge, ApprovalMenu, useDecide } from "./approval";
import { NoMatchRow, SearchInput } from "./shared";

const POLL_MS = 10_000;

export default function InventoryView({ catalog }: { catalog?: EdgeKind }) {
	const { t } = useTranslation("config");
	const { t: nav } = useTranslation("shell");
	const authenticated = !!useIsAuthEnabledQuery().data?.is_auth_enabled;
	const canDecide = useRbac(RbacResource.Inventory, RbacOperation.Update) && authenticated;
	const [legacyKind, setKind] = useQueryState("catalog", parseAsStringLiteral(["app", "mcp"] as const).withDefault("app"));
	const kind = catalog ?? legacyKind;
	const [search, setSearch] = useState("");
	const [selected, setSelected] = useState<string[]>([]);
	const apps = useGetEdgeAppsQuery(undefined, { pollingInterval: POLL_MS, skip: kind !== "app" });
	const mcp = useGetEdgeMCPServersQuery(undefined, { pollingInterval: POLL_MS, skip: kind !== "mcp" });
	const { run, isLoading } = useDecide();
	const title = nav(kind === "app" ? "titles.edgeApplications" : "titles.edgeMCP");
	const query = kind === "app" ? apps : mcp;

	if (query.isLoading) return <FullPageLoader />;
	const entries = kind === "app" ? apps.data?.apps : mcp.data?.mcp_servers;
	if (!entries) return <LoadErrorView entity={title} error={query.error} onRetry={query.refetch} />;

	const q = search.trim().toLowerCase();
	const rows = entries.filter((e) => [e.key, ...e.names].some((s) => s.toLowerCase().includes(q)));
	const picked = rows.filter((r) => selected.includes(r.key)).map((r) => r.key);
	const busy = !canDecide || isLoading;
	const n = (v: number) => v.toLocaleString(getLocale());

	const switchTo = (k: EdgeKind) => {
		void setKind(k);
		setSelected([]);
		setSearch("");
	};
	const bulk = async (status: "approved" | "denied") => {
		await run(kind, picked, status);
		setSelected([]);
	};
	const toggle = (key: string) => setSelected((s) => (s.includes(key) ? s.filter((k) => k !== key) : [...s, key]));

	const tab = (k: EdgeKind, label: string, Icon: typeof Server) => (
		<button
			type="button"
			className={cn(
				"flex w-full items-center gap-2 rounded-sm border border-transparent px-3 py-2 text-left text-sm",
				kind === k ? "bg-muted border-border font-medium" : "text-muted-foreground hover:bg-muted/50",
			)}
			aria-pressed={kind === k}
			onClick={() => switchTo(k)}
			data-testid={`edge-catalog-${k}`}
		>
			<Icon className="size-4" />
			{label}
		</button>
	);

	return (
		<div className="flex min-h-0 w-full grow flex-col gap-6 md:flex-row">
			<PageTitle title={title}>{nav("edgeAdmissionHint")}</PageTitle>
			{!catalog && (
				<div className="w-full shrink-0 space-y-1 md:w-56">
					<div className="text-muted-foreground pb-1 text-sm">{t("edge.approvals.catalog")}</div>
					{tab("app", t("edge.approvals.apps"), LayoutGrid)}
					{tab("mcp", t("edge.approvals.mcp"), Server)}
				</div>
			)}
			<div className="flex min-w-0 flex-1 flex-col">
				<div className="mb-4 flex flex-wrap items-center gap-3">
					<SearchInput value={search} onChange={setSearch} testId="edge-approvals-search-input" />
					{picked.length > 0 && (
						<div className="ml-auto flex items-center gap-2">
							<span className="text-muted-foreground text-sm">{t("edge.approvals.selected", { total: n(picked.length) })}</span>
							<Button variant="outline" disabled={busy} onClick={() => bulk("approved")} data-testid="edge-bulk-approve">
								<Check className="h-4 w-4" />
								{t("edge.approval.to.approved")}
							</Button>
							<Button variant="outline" disabled={busy} onClick={() => bulk("denied")} data-testid="edge-bulk-deny">
								<X className="h-4 w-4" />
								{t("edge.approval.to.denied")}
							</Button>
						</div>
					)}
				</div>
				<div className="mb-2 overflow-auto rounded-sm border" data-testid="edge-approvals-table">
					<Table className="min-w-[600px]">
						<TableHeader className="bg-background sticky top-0">
							<TableRow>
								<TableHead className="w-10">
									<Checkbox
										aria-label={t("edge.approvals.selectAll")}
										checked={rows.length > 0 && picked.length === rows.length}
										onCheckedChange={(c) => setSelected(c === true ? rows.map((r) => r.key) : [])}
										data-testid="edge-approvals-select-all"
									/>
								</TableHead>
								<TableHead>{kind === "app" ? t("edge.approvals.app") : t("edge.approvals.name")}</TableHead>
								<TableHead>{kind === "app" ? t("edge.approvals.version") : t("edge.approvals.connection")}</TableHead>
								{kind === "mcp" && <TableHead>{t("edge.approvals.tools")}</TableHead>}
								<TableHead>{t("edge.approvals.devices")}</TableHead>
								<TableHead>{t("edge.approvals.approval")}</TableHead>
								<TableHead className="w-12" />
							</TableRow>
						</TableHeader>
						<TableBody>
							{rows.length === 0 && (
								<NoMatchRow colSpan={kind === "mcp" ? 7 : 6} empty={entries.length === 0 ? t("edge.approvals.empty") : undefined} />
							)}
							{rows.map((e) => (
								<TableRow key={e.key} data-testid={`edge-approval-row-${e.key}`}>
									<TableCell>
										<Checkbox aria-label={e.key} checked={selected.includes(e.key)} onCheckedChange={() => toggle(e.key)} />
									</TableCell>
									<TableCell className="max-w-[320px]">
										{kind === "app" ? (
											<AppLabel appKey={e.key} showKey />
										) : (
											<span className="block">
												<span className="block truncate font-medium">{e.names.join(", ") || e.key}</span>
												<span className="text-muted-foreground block truncate font-mono text-xs">{e.key}</span>
											</span>
										)}
									</TableCell>
									<TableCell className="max-w-[160px] truncate">
										{kind === "app" ? (
											<span className="text-muted-foreground">{e.versions.join(", ") || "-"}</span>
										) : (
											<Badge variant="outline">{e.transport || "-"}</Badge>
										)}
									</TableCell>
									{kind === "mcp" && (
										<TableCell className="max-w-[220px]" data-testid={`edge-approval-tools-${e.key}`}>
											<span className="text-muted-foreground block truncate" title={e.tools.join(", ")}>
												{e.tools.length ? e.tools.join(", ") : "-"}
											</span>
										</TableCell>
									)}
									<TableCell>{n(e.devices)}</TableCell>
									<TableCell>
										<ApprovalBadge status={e.status} />
									</TableCell>
									<TableCell className="text-right">
										<ApprovalMenu
											status={e.status}
											disabled={busy}
											onSelect={(s) => run(kind, [e.key], s)}
											testId={`edge-approval-${e.key}`}
										/>
									</TableCell>
								</TableRow>
							))}
						</TableBody>
					</Table>
				</div>
			</div>
		</div>
	);
}
