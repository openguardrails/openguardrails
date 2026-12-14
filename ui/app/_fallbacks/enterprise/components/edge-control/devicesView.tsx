import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import FullPageLoader from "@/components/fullPageLoader";
import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import { Button } from "@/components/ui/button";
import { DisabledReason } from "@/components/ui/disabledReason";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { EDGE_PLATFORMS } from "@/lib/constants/edge";
import { getLocale } from "@/lib/i18n";
import {
	getErrorMessage,
	useGetEdgeAppsQuery,
	useGetEdgeDevicesQuery,
	useGetEdgeMCPServersQuery,
	useRevokeEdgeDeviceMutation,
} from "@/lib/store";
import { actionDisabledReason } from "@/lib/utils/governance";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { ChevronLeft, ChevronRight, MonitorSmartphone, Plus, Search } from "lucide-react";
import { parseAsArrayOf, parseAsInteger, parseAsString, useQueryStates } from "nuqs";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDialog } from "./confirmDialog";
import { CreateTokenSheet } from "./createTokenSheet";
import { DevicesFilterSidebar } from "./devicesFilterSidebar";
import { filterDevices } from "./devices.utils";
import { ago, DeviceSheet } from "./deviceSheet";
import { EnrollCommandDialog } from "./enrollCommandDialog";
import { FleetSummary } from "./fleetSummary";
import { NoMatchRow } from "./shared";

const POLL_MS = 10_000;
const PAGE_SIZE = 25;
const list = parseAsArrayOf(parseAsString).withDefault([]);

export default function DevicesView() {
	const { t } = useTranslation("config");
	const { t: tGov } = useTranslation("governance");
	const authenticated = !!useIsAuthEnabledQuery().data?.is_auth_enabled;
	const canEdit = useRbac(RbacResource.EdgeConfig, RbacOperation.Update) && authenticated;
	const canRemove = useRbac(RbacResource.Devices, RbacOperation.Delete) && authenticated;
	const inventory = useRbac(RbacResource.Inventory, RbacOperation.View);
	const canDecide = useRbac(RbacResource.Inventory, RbacOperation.Update) && authenticated;
	const query = useGetEdgeDevicesQuery(undefined, { pollingInterval: POLL_MS });
	const apps = useGetEdgeAppsQuery(undefined, { skip: !inventory, pollingInterval: POLL_MS }).data?.apps ?? [];
	const mcp = useGetEdgeMCPServersQuery(undefined, { skip: !inventory, pollingInterval: POLL_MS }).data?.mcp_servers ?? [];
	const [revoke] = useRevokeEdgeDeviceMutation();
	const [{ q, page, device: openId, ...filters }, setParams] = useQueryStates({
		q: parseAsString.withDefault(""),
		page: parseAsInteger.withDefault(1),
		device: parseAsString,
		os: list,
		app: list,
		mcp: list,
		appStatus: list,
		mcpStatus: list,
	});
	const [creating, setCreating] = useState(false);
	const [token, setToken] = useState<string | null>(null);
	const [removing, setRemoving] = useState<string | null>(null);

	if (query.isLoading) return <FullPageLoader />;
	if (!query.data) return <LoadErrorView entity={t("edge.devices.title")} error={query.error} onRetry={query.refetch} />;

	const all = query.data.devices;
	const shown = filterDevices(all, filters, q);
	const pages = Math.max(1, Math.ceil(shown.length / PAGE_SIZE));
	const current = Math.min(Math.max(1, page), pages);
	const offset = (current - 1) * PAGE_SIZE;
	const rows = shown.slice(offset, offset + PAGE_SIZE);
	const open = all.find((d) => d.id === openId);
	const n = (v: number) => v.toLocaleString(getLocale());

	const remove = async (id: string) => {
		try {
			await revoke(id).unwrap();
			toast.success(t("edge.devices.revoked"));
			void setParams({ device: null });
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};

	return (
		<div className="flex h-full w-full gap-3">
			<PageTitle title={t("edge.devices.title")}>{t("edge.devices.description")}</PageTitle>
			<DevicesFilterSidebar filters={filters} onChange={(f) => setParams({ ...f, page: null })} apps={apps} mcp={mcp} />
			<div className="bg-card flex min-w-0 flex-1 flex-col gap-3 overflow-hidden rounded-md border p-4">
				<div className="flex flex-wrap items-center gap-3">
					<div className="relative max-w-sm flex-1">
						<Search className="text-muted-foreground absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2" />
						<Input
							aria-label={t("edge.devices.search")}
							placeholder={t("edge.devices.search")}
							value={q}
							onChange={(e) => setParams({ q: e.target.value, page: null })}
							className="pl-9"
							data-testid="edge-devices-search-input"
						/>
					</div>
					<DisabledReason reason={actionDisabledReason(canEdit, "create", "devices")} className="ml-auto">
						<Button className="ml-auto" onClick={() => setCreating(true)} disabled={!canEdit} data-testid="edge-add-device-btn">
							<Plus className="h-4 w-4" />
							{t("edge.devices.add")}
						</Button>
					</DisabledReason>
				</div>
				<FleetSummary devices={all} apps={apps} mcp={mcp} />
				<div className="grow overflow-auto rounded-sm border" data-testid="edge-devices-table">
					<Table className="min-w-[700px]" containerClassName="h-full">
						<TableHeader className="bg-background sticky top-0">
							<TableRow>
								<TableHead>{t("edge.devices.device")}</TableHead>
								<TableHead>{t("edge.devices.user")}</TableHead>
								<TableHead>{t("edge.approvals.apps")}</TableHead>
								<TableHead>{t("edge.approvals.mcp")}</TableHead>
								<TableHead>{t("edge.devices.lastSeen")}</TableHead>
							</TableRow>
						</TableHeader>
						<TableBody>
							{rows.length === 0 && <NoMatchRow colSpan={5} empty={all.length === 0 ? t("edge.devices.empty") : undefined} />}
							{rows.map((d) => {
								const os = EDGE_PLATFORMS.find((p) => p.key === d.platform);
								return (
									<TableRow
										key={d.id}
										className="cursor-pointer"
										onClick={() => setParams({ device: d.id })}
										data-testid={`edge-device-row-${d.id}`}
									>
										<TableCell>
											<button type="button" className="flex items-center gap-2 text-left font-medium">
												{os ? (
													<img src={os.icon} alt={os.name} className="size-4 shrink-0 object-contain" />
												) : (
													<MonitorSmartphone className="text-muted-foreground size-4" />
												)}
												<span className="truncate">{d.hostname}</span>
											</button>
										</TableCell>
										<TableCell className="text-muted-foreground">{d.owner ?? "-"}</TableCell>
										<TableCell>{n(d.apps.length)}</TableCell>
										<TableCell>{n(d.mcp_servers.length)}</TableCell>
										<TableCell className="text-muted-foreground">{ago(d.last_seen_at)}</TableCell>
									</TableRow>
								);
							})}
						</TableBody>
					</Table>
				</div>
				{shown.length > 0 && (
					<div className="flex shrink-0 items-center justify-between text-xs" data-testid="pagination">
						<span className="text-muted-foreground">
							{tGov("webhooks.pagination.entries", { from: n(offset + 1), to: n(offset + rows.length), total: n(shown.length) })}
						</span>
						<div className="flex items-center gap-2">
							<Button
								variant="ghost"
								size="sm"
								disabled={current === 1}
								onClick={() => setParams({ page: current - 1 })}
								aria-label={tGov("webhooks.pagination.previousPage")}
								data-testid="edge-devices-prev"
							>
								<ChevronLeft className="size-3" />
							</Button>
							<span>{`${n(current)} / ${n(pages)}`}</span>
							<Button
								variant="ghost"
								size="sm"
								disabled={current === pages}
								onClick={() => setParams({ page: current + 1 })}
								aria-label={tGov("webhooks.pagination.nextPage")}
								data-testid="edge-devices-next"
							>
								<ChevronRight className="size-3" />
							</Button>
						</div>
					</div>
				)}
			</div>
			{open && (
				<DeviceSheet
					device={open}
					canDecide={canDecide}
					canEdit={canRemove}
					onClose={() => setParams({ device: null })}
					onRemove={() => setRemoving(open.id)}
				/>
			)}
			{creating && (
				<CreateTokenSheet
					onClose={() => setCreating(false)}
					onCreated={(t) => {
						setCreating(false);
						setToken(t);
					}}
				/>
			)}
			<EnrollCommandDialog token={token} onClose={() => setToken(null)} />
			<ConfirmDialog
				open={removing !== null}
				title={t("edge.devices.revokeTitle", { name: open?.hostname ?? "" })}
				description={t("edge.devices.revokeDescription")}
				action={t("edge.devices.revoke")}
				onClose={() => setRemoving(null)}
				onConfirm={() => {
					if (removing) void remove(removing);
					setRemoving(null);
				}}
			/>
		</div>
	);
}
