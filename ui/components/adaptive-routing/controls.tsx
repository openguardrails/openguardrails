import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { setSharedView, type SharedView, type WindowId, windowsWithin } from "./utils";

const ALL = "__all__";

/** Refresh, Live, the time window and the provider/model/held-only filters shared by both pages. */
export function ViewControls({
	view,
	retentionDays,
	providers,
	models,
	onRefresh,
	isFetching,
	showHeldOnly = true,
}: {
	view: SharedView;
	retentionDays?: number;
	providers: string[];
	models: string[];
	onRefresh: () => void;
	isFetching: boolean;
	showHeldOnly?: boolean;
}) {
	const { t } = useTranslation("config");
	return (
		<div className="flex flex-wrap items-center gap-3">
			<Select value={view.window} onValueChange={(v) => setSharedView({ window: v as WindowId })}>
				<SelectTrigger className="w-40" data-testid="adaptive-window-select">
					<SelectValue />
				</SelectTrigger>
				<SelectContent>
					{windowsWithin(retentionDays).map((w) => (
						<SelectItem key={w.id} value={w.id}>
							{t(`adaptiveRouting.windows.${w.id}`)}
						</SelectItem>
					))}
				</SelectContent>
			</Select>
			<Select value={view.provider || ALL} onValueChange={(v) => setSharedView({ provider: v === ALL ? "" : v })}>
				<SelectTrigger className="w-44" data-testid="adaptive-provider-filter">
					<SelectValue />
				</SelectTrigger>
				<SelectContent>
					<SelectItem value={ALL}>{t("adaptiveRouting.filters.allProviders")}</SelectItem>
					{providers.map((p) => (
						<SelectItem key={p} value={p}>
							{p}
						</SelectItem>
					))}
				</SelectContent>
			</Select>
			<Select value={view.model || ALL} onValueChange={(v) => setSharedView({ model: v === ALL ? "" : v })}>
				<SelectTrigger className="w-52" data-testid="adaptive-model-filter">
					<SelectValue />
				</SelectTrigger>
				<SelectContent>
					<SelectItem value={ALL}>{t("adaptiveRouting.filters.allModels")}</SelectItem>
					{models.map((m) => (
						<SelectItem key={m} value={m}>
							{m}
						</SelectItem>
					))}
				</SelectContent>
			</Select>
			{showHeldOnly && (
				<div className="flex items-center gap-2">
					<Switch id="adaptive-held-only" checked={view.heldOnly} onCheckedChange={(v) => setSharedView({ heldOnly: v })} />
					<Label htmlFor="adaptive-held-only" className="text-sm">
						{t("adaptiveRouting.filters.heldOnly")}
					</Label>
				</div>
			)}
			<div className="ml-auto flex items-center gap-3">
				<div className="flex items-center gap-2">
					<Switch id="adaptive-live" checked={view.live} onCheckedChange={(v) => setSharedView({ live: v })} data-testid="adaptive-live" />
					<Label htmlFor="adaptive-live" className="text-sm">
						{t("adaptiveRouting.filters.live")}
					</Label>
				</div>
				<Button variant="outline" size="sm" onClick={onRefresh} disabled={isFetching} data-testid="adaptive-refresh">
					<RefreshCw className={isFetching ? "h-4 w-4 animate-spin" : "h-4 w-4"} />
					{t("adaptiveRouting.filters.refresh")}
				</Button>
			</div>
		</div>
	);
}
