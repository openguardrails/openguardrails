import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { useGetAuditLogsQuery } from "@enterprise/lib/store/apis/orgApi";
import { Fragment, useState } from "react";
import { useTranslation } from "react-i18next";
import { Pager, formatDate } from "../org/shared";

const PAGE = 50;

/** Who changed what: role changes, view-as sessions, profile propagation, identity sync. */
export default function AuditLogsView() {
	const { t } = useTranslation("org");
	const [action, setAction] = useState("");
	const [offset, setOffset] = useState(0);
	const [open, setOpen] = useState<string | null>(null);
	const debounced = useDebouncedValue(action, 300);
	const { data, isLoading } = useGetAuditLogsQuery({ limit: PAGE, offset, action: debounced || undefined });
	const events = data?.audit_logs ?? [];
	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("audit.title")}>{t("audit.description")}</PageTitle>
			<div className="mb-4 flex items-center gap-3">
				<Input
					className="max-w-sm"
					aria-label={t("audit.filterAction")}
					placeholder={t("audit.filterAction")}
					value={action}
					onChange={(e) => {
						setAction(e.target.value);
						setOffset(0);
					}}
				/>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("audit.columns.time")}</TableHead>
							<TableHead>{t("audit.columns.action")}</TableHead>
							<TableHead>{t("audit.columns.actor")}</TableHead>
							<TableHead>{t("audit.columns.resource")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isLoading && events.length === 0 && (
							<TableRow>
								<TableCell colSpan={4} className="text-muted-foreground py-8 text-center">
									{t("audit.empty")}
								</TableCell>
							</TableRow>
						)}
						{events.map((e) => (
							<Fragment key={e.id}>
								<TableRow className="cursor-pointer" onClick={() => setOpen(open === e.id ? null : e.id)}>
									<TableCell className="text-xs whitespace-nowrap">{formatDate(e.timestamp)}</TableCell>
									<TableCell>
										<Badge variant="outline" className="font-mono text-xs">
											{e.action}
										</Badge>
									</TableCell>
									<TableCell className="text-sm">{e.actor_email || e.actor_id}</TableCell>
									<TableCell className="text-sm">
										{e.resource_type} <span className="text-muted-foreground font-mono text-xs">{e.resource_id}</span>
									</TableCell>
								</TableRow>
								{open === e.id && e.details != null && (
									<TableRow>
										<TableCell colSpan={4}>
											<pre className="bg-muted overflow-auto rounded p-2 text-xs">{JSON.stringify(e.details, null, 2)}</pre>
										</TableCell>
									</TableRow>
								)}
							</Fragment>
						))}
					</TableBody>
				</Table>
			</div>
			<Pager offset={offset} limit={PAGE} total={data?.total_count ?? 0} onChange={setOffset} />
		</div>
	);
}
