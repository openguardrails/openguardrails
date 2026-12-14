import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { EdgeDevice } from "@/lib/types/edge";
import { dateFnsLocale } from "@/lib/i18n/dateLocale";
import { getLocale } from "@/lib/i18n";
import { formatDistanceToNow } from "date-fns";
import { Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { AppLabel, ApprovalBadge, ApprovalMenu, useDecide } from "./approval";

export const ago = (iso: string) => formatDistanceToNow(new Date(iso), { addSuffix: true, locale: dateFnsLocale(getLocale()) });

interface Props {
	device: EdgeDevice;
	canDecide: boolean;
	canEdit: boolean;
	onClose: () => void;
	onRemove: () => void;
}

export function DeviceSheet({ device, canDecide, canEdit, onClose, onRemove }: Props) {
	const { t } = useTranslation("config");
	const { run, isLoading } = useDecide();
	const facts: [string, string][] = [
		[t("edge.devices.platform"), device.platform],
		[t("edge.devices.osVersion"), device.os_version],
		[t("edge.devices.arch"), device.arch],
		[t("edge.devices.version"), device.agent_version],
		[t("edge.devices.hardwareId"), device.hardware_id],
		[t("edge.devices.lastSeen"), ago(device.last_seen_at)],
		[t("edge.devices.firstSeen"), ago(device.created_at)],
	];
	return (
		<Sheet open onOpenChange={(open) => !open && onClose()}>
			<SheetContent className="flex w-full flex-col overflow-x-hidden px-0" data-testid="edge-device-sheet">
				<SheetHeader className="flex flex-col items-start pt-8" headerClassName="px-4 md:px-6">
					<SheetTitle>{device.hostname}</SheetTitle>
					<SheetDescription>
						{device.owner ? t("edge.devices.ownedBy", { name: device.owner }) : t("edge.devices.noOwner")}
					</SheetDescription>
				</SheetHeader>
				<div className="flex-1 space-y-6 overflow-y-auto px-4 pb-6 md:px-6">
					<dl className="grid grid-cols-2 gap-4 text-sm">
						{facts.map(([label, value]) => (
							<div key={label}>
								<dt className="text-muted-foreground">{label}</dt>
								<dd className="break-all">{value || "-"}</dd>
							</div>
						))}
					</dl>
					<section className="space-y-3 border-t pt-6">
						<h3 className="text-sm font-medium">{t("edge.devices.installedApps", { total: device.apps.length })}</h3>
						<div className="overflow-hidden rounded-sm border">
							<Table>
								<TableHeader>
									<TableRow>
										<TableHead>{t("edge.approvals.app")}</TableHead>
										<TableHead>{t("edge.approvals.version")}</TableHead>
										<TableHead>{t("edge.approvals.approval")}</TableHead>
										<TableHead className="w-12" />
									</TableRow>
								</TableHeader>
								<TableBody>
									{device.apps.map((a) => (
										<TableRow key={a.key} data-testid={`edge-device-app-${a.key}`}>
											<TableCell className="max-w-[200px]">
												<AppLabel appKey={a.key} />
											</TableCell>
											<TableCell className="text-muted-foreground">{a.version ? `v${a.version}` : "-"}</TableCell>
											<TableCell>
												<ApprovalBadge status={a.status} />
											</TableCell>
											<TableCell className="text-right">
												<ApprovalMenu
													status={a.status}
													disabled={!canDecide || isLoading}
													onSelect={(s) => run("app", [a.key], s)}
													testId={`edge-device-app-${a.key}`}
												/>
											</TableCell>
										</TableRow>
									))}
								</TableBody>
							</Table>
						</div>
					</section>
					<section className="space-y-3 border-t pt-6">
						<h3 className="text-sm font-medium">{t("edge.devices.mcpServers", { total: device.mcp_servers.length })}</h3>
						<div className="overflow-hidden rounded-sm border">
							<Table>
								<TableHeader>
									<TableRow>
										<TableHead>{t("edge.approvals.name")}</TableHead>
										<TableHead>{t("edge.approvals.app")}</TableHead>
										<TableHead>{t("edge.approvals.connection")}</TableHead>
										<TableHead>{t("edge.approvals.approval")}</TableHead>
										<TableHead className="w-12" />
									</TableRow>
								</TableHeader>
								<TableBody>
									{device.mcp_servers.map((m) => (
										<TableRow key={`${m.key}|${m.name}|${m.app}`}>
											<TableCell className="max-w-[160px] truncate font-medium" title={m.key}>
												{m.name}
											</TableCell>
											<TableCell className="max-w-[140px]">
												<AppLabel appKey={m.app} />
											</TableCell>
											<TableCell>
												<Badge variant="outline">{m.transport}</Badge>
											</TableCell>
											<TableCell>
												<ApprovalBadge status={m.status} />
											</TableCell>
											<TableCell className="text-right">
												<ApprovalMenu
													status={m.status}
													disabled={!canDecide || isLoading}
													onSelect={(s) => run("mcp", [m.key], s)}
													testId={`edge-device-mcp-${m.name}`}
												/>
											</TableCell>
										</TableRow>
									))}
								</TableBody>
							</Table>
						</div>
					</section>
				</div>
				<div className="dark:bg-card border-border border-t bg-white px-4 py-4 md:px-8">
					<div className="flex justify-end">
						<Button variant="destructive" disabled={!canEdit} onClick={onRemove} data-testid="edge-device-revoke-btn">
							<Trash2 className="h-4 w-4" />
							{t("edge.devices.revoke")}
						</Button>
					</div>
				</div>
			</SheetContent>
		</Sheet>
	);
}
