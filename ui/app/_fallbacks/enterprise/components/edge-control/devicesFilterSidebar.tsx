import { FilterSidebarTrigger } from "@/components/filters/filterSidebarTrigger";
import { CheckboxFilterItem, FilterSection, SearchableCheckboxList } from "@/components/filters/primitives";
import { Button } from "@/components/ui/button";
import { ScrollArea } from "@/components/ui/scrollArea";
import { useIsMobile } from "@/hooks/use-mobile";
import { edgeApp, EDGE_PLATFORMS } from "@/lib/constants/edge";
import { EDGE_APPROVALS, EdgeCatalogEntry } from "@/lib/types/edge";
import { PanelLeftClose, RotateCcw } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { DeviceFilters, NO_FILTERS } from "./devices.utils";

const COLLAPSE_KEY = "edge-devices-filter-sidebar-collapsed";

interface Props {
	filters: DeviceFilters;
	onChange: (filters: DeviceFilters) => void;
	apps: EdgeCatalogEntry[];
	mcp: EdgeCatalogEntry[];
}

export function DevicesFilterSidebar({ filters, onChange, apps, mcp }: Props) {
	const { t } = useTranslation("config");
	const { t: tGov } = useTranslation("governance");
	const isMobile = useIsMobile();
	const [collapsed, setCollapsed] = useState(false);

	useEffect(() => {
		let stored = false;
		try {
			stored = window.localStorage.getItem(COLLAPSE_KEY) === "true";
		} catch {
			// Private windows: start expanded.
		}
		setCollapsed(isMobile || stored);
	}, [isMobile]);

	const toggleCollapsed = () => {
		setCollapsed(!collapsed);
		try {
			window.localStorage.setItem(COLLAPSE_KEY, String(!collapsed));
		} catch {
			// Not remembered, which is fine.
		}
	};
	const toggle = (key: keyof DeviceFilters, value: string) => {
		const cur = filters[key];
		onChange({ ...filters, [key]: cur.includes(value) ? cur.filter((v) => v !== value) : [...cur, value] });
	};
	const active = Object.values(filters).reduce((n, v) => n + v.length, 0);

	if (collapsed) return <FilterSidebarTrigger activeFilterCount={active} onClick={toggleCollapsed} testId="edge-devices-filter-trigger" />;

	const list = (key: "os" | "appStatus" | "mcpStatus", items: { key: string; label: string }[]) =>
		items.map((i) => (
			<CheckboxFilterItem
				key={i.key}
				label={i.label}
				checked={filters[key].includes(i.key)}
				onCheckedChange={() => toggle(key, i.key)}
				testId={`edge-devices-filter-${key}-${i.key}`}
			/>
		));
	const statuses = EDGE_APPROVALS.map((s) => ({ key: s, label: t(`edge.approval.${s}`) }));

	return (
		<div className="bg-card fixed inset-y-2 left-2 z-40 flex h-auto w-[calc(100vw-1rem)] max-w-72 shrink-0 flex-col rounded-md border shadow-xl md:static md:h-full md:w-64 md:max-w-none md:rounded-md md:shadow-none">
			<div className="flex h-11 items-center justify-between border-b pr-2 pl-5">
				<span className="text-sm font-semibold">{tGov("filters.filters")}</span>
				<div className="flex items-center gap-1">
					{active > 0 && (
						<Button
							variant="outline"
							size="sm"
							className="text-muted-foreground h-7 px-2 text-xs"
							onClick={() => onChange(NO_FILTERS)}
							data-testid="edge-devices-filter-reset"
						>
							<RotateCcw className="size-3" />
							{tGov("filters.reset")}
						</Button>
					)}
					<Button
						variant="ghost"
						size="icon"
						className="size-7"
						onClick={toggleCollapsed}
						title={tGov("filters.hideFilters")}
						aria-label={tGov("filters.hideFilters")}
						data-testid="edge-devices-filter-hide"
					>
						<PanelLeftClose className="size-4" />
					</Button>
				</div>
			</div>
			<ScrollArea className="flex flex-1 overflow-y-auto p-2 pb-0" viewportClassName="no-table">
				<div className="flex grow flex-col gap-1">
					<FilterSection title={t("edge.devices.os")} defaultOpen testId="edge-devices-filter-os">
						{list(
							"os",
							EDGE_PLATFORMS.map((p) => ({ key: p.key, label: p.name })),
						)}
					</FilterSection>
					<FilterSection title={t("edge.approvals.app")} defaultOpen testId="edge-devices-filter-app">
						<SearchableCheckboxList
							items={apps.map((a) => ({ key: a.key, label: edgeApp(a.key).name }))}
							isSelected={(k) => filters.app.includes(k)}
							onToggle={(k) => toggle("app", k)}
							testIdPrefix="edge-devices-filter-app"
						/>
					</FilterSection>
					<FilterSection title={t("edge.approvals.mcpServer")} testId="edge-devices-filter-mcp">
						<SearchableCheckboxList
							items={mcp.map((m) => ({ key: m.key, label: m.names[0] ?? m.key }))}
							isSelected={(k) => filters.mcp.includes(k)}
							onToggle={(k) => toggle("mcp", k)}
							testIdPrefix="edge-devices-filter-mcp"
						/>
					</FilterSection>
					<FilterSection title={t("edge.devices.appStatus")} defaultOpen testId="edge-devices-filter-app-status">
						{list("appStatus", statuses)}
					</FilterSection>
					<FilterSection title={t("edge.devices.mcpStatus")} defaultOpen testId="edge-devices-filter-mcp-status">
						{list("mcpStatus", statuses)}
					</FilterSection>
				</div>
			</ScrollArea>
		</div>
	);
}
