import { EDGE_PLATFORMS } from "@/lib/constants/edge";
import { EdgeApproval, EdgeCatalogEntry, EdgeDevice } from "@/lib/types/edge";
import { getLocale } from "@/lib/i18n";
import { cn } from "@/lib/utils";
import { useTranslation } from "react-i18next";
import { countByStatus } from "./approval";

interface Part {
	key: string;
	label: string;
	count: number;
	bar: string;
	text: string;
}

const PLATFORM_COLORS: Record<string, [string, string]> = {
	macos: ["bg-blue-500", "text-blue-600 dark:text-blue-400"],
	windows: ["bg-teal-600", "text-teal-600 dark:text-teal-400"],
	linux: ["bg-violet-500", "text-violet-600 dark:text-violet-400"],
};
const STATUS_COLORS: Record<EdgeApproval, [string, string]> = {
	approved: ["bg-emerald-600", "text-emerald-600 dark:text-emerald-400"],
	pending: ["bg-amber-600", "text-amber-600 dark:text-amber-400"],
	denied: ["bg-red-600", "text-red-600 dark:text-red-400"],
};

function Card({ title, total, unit, parts, testId }: { title: string; total: number; unit: string; parts: Part[]; testId: string }) {
	return (
		<div className="rounded-sm border p-4" data-testid={testId}>
			<div className="text-muted-foreground text-xs font-medium uppercase">{title}</div>
			<div className="mt-1 flex items-baseline gap-2">
				<span className="text-lg font-semibold">{total.toLocaleString(getLocale())}</span>
				<span className="text-muted-foreground text-xs">{unit}</span>
			</div>
			<div className="bg-muted mt-2 flex h-1.5 gap-0.5 overflow-hidden rounded-full">
				{parts
					.filter((p) => p.count > 0)
					.map((p) => (
						<div key={p.key} className={p.bar} style={{ flexGrow: p.count }} />
					))}
			</div>
			<div className="mt-2 flex flex-wrap gap-x-4 gap-y-1 text-xs">
				{parts.map((p) => (
					<span key={p.key}>
						<span className={cn("font-medium", p.text)}>{p.count.toLocaleString(getLocale())}</span>{" "}
						<span className="text-muted-foreground">{p.label}</span>
					</span>
				))}
			</div>
		</div>
	);
}

interface Props {
	devices: EdgeDevice[];
	apps: EdgeCatalogEntry[];
	mcp: EdgeCatalogEntry[];
}

export function FleetSummary({ devices, apps, mcp }: Props) {
	const { t } = useTranslation("config");
	const statuses = (items: EdgeCatalogEntry[]): Part[] =>
		countByStatus(items).map(({ status, count }) => ({
			key: status,
			label: t(`edge.approval.${status}`),
			count,
			bar: STATUS_COLORS[status][0],
			text: STATUS_COLORS[status][1],
		}));
	const platforms: Part[] = EDGE_PLATFORMS.map((p) => ({
		key: p.key,
		label: p.name,
		count: devices.filter((d) => d.platform === p.key).length,
		bar: PLATFORM_COLORS[p.key][0],
		text: PLATFORM_COLORS[p.key][1],
	}));
	return (
		<div className="grid grid-cols-1 gap-3 md:grid-cols-3">
			<Card
				title={t("edge.devices.total")}
				total={devices.length}
				unit={t("edge.devices.reporting")}
				parts={platforms}
				testId="edge-summary-devices"
			/>
			<Card
				title={t("edge.approvals.apps")}
				total={apps.length}
				unit={t("edge.devices.totalUnit")}
				parts={statuses(apps)}
				testId="edge-summary-apps"
			/>
			<Card
				title={t("edge.approvals.mcp")}
				total={mcp.length}
				unit={t("edge.devices.totalUnit")}
				parts={statuses(mcp)}
				testId="edge-summary-mcp"
			/>
		</div>
	);
}
