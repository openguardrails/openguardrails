import { Badge } from "@/components/ui/badge";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { EDGE_APPS } from "@/lib/constants/edge";
import { EDGE_MODES, EdgeMode } from "@/lib/types/edge";
import { useTranslation } from "react-i18next";
import { AppLabel } from "./approval";

interface Props {
	modes: Record<string, EdgeMode>;
	disabled: boolean;
	onChange: (modes: Record<string, EdgeMode>) => void;
}

/** Overrides only: an app without one follows the rule of the host it calls. */
export function RoutingModes({ modes, disabled, onChange }: Props) {
	const { t } = useTranslation("config");
	const keys = [...new Set([...EDGE_APPS.map((a) => a.key), ...Object.keys(modes)])];
	const set = (key: string, value: string) => {
		const next = { ...modes };
		const mode = EDGE_MODES.find((m) => m === value);
		if (mode) next[key] = mode;
		else delete next[key];
		onChange(next);
	};
	return (
		<div className="space-y-3 rounded-sm border p-4">
			<div className="space-y-0.5">
				<p className="text-sm font-medium">{t("edge.routing.title")}</p>
				<p className="text-muted-foreground text-sm">{t("edge.routing.description")}</p>
			</div>
			<div className="overflow-auto rounded-sm border" data-testid="edge-routing-table">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("edge.approvals.app")}</TableHead>
							<TableHead className="w-[220px]">{t("edge.routing.mode")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						<TableRow>
							<TableCell>
								<div className="font-medium">{t("edge.routing.default")}</div>
								<div className="text-muted-foreground text-xs">{t("edge.routing.defaultHint")}</div>
							</TableCell>
							<TableCell>
								<Badge variant="secondary">{t("edge.mode.gateway")}</Badge>
							</TableCell>
						</TableRow>
						{keys.map((key) => (
							<TableRow key={key}>
								<TableCell className="max-w-[280px]">
									<AppLabel appKey={key} showKey />
								</TableCell>
								<TableCell>
									<Select value={modes[key] ?? "default"} onValueChange={(v) => set(key, v)} disabled={disabled}>
										<SelectTrigger
											className="w-48"
											aria-label={t("edge.routing.modeFor", { app: key })}
											data-testid={`edge-routing-${key}`}
										>
											<SelectValue />
										</SelectTrigger>
										<SelectContent>
											<SelectItem value="default">{t("edge.routing.default")}</SelectItem>
											{EDGE_MODES.map((m) => (
												<SelectItem key={m} value={m}>
													{t(`edge.mode.${m}`)}
												</SelectItem>
											))}
										</SelectContent>
									</Select>
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
		</div>
	);
}
