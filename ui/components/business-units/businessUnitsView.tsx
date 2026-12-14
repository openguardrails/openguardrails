import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useGetBusinessUnitsQuery } from "@/lib/store/apis/organizationApi";
import { Plus } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Pager, SearchBox } from "@enterprise/components/org/shared";
import BusinessUnitSheet from "./businessUnitSheet";

const PAGE = 25;

export function BusinessUnitsView() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.BusinessUnits, RbacOperation.Create);
	const [search, setSearch] = useState("");
	const [offset, setOffset] = useState(0);
	const [selected, setSelected] = useState<string | null>(null);
	const debounced = useDebouncedValue(search, 300);
	const { data, isLoading } = useGetBusinessUnitsQuery({ limit: PAGE, offset, search: debounced || undefined });
	const units = data?.business_units ?? [];
	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("businessUnits.title")}>{t("businessUnits.description")}</PageTitle>
			<div className="mb-4 flex flex-wrap items-center gap-3">
				<SearchBox
					value={search}
					onChange={(v) => {
						setSearch(v);
						setOffset(0);
					}}
					placeholder={t("businessUnits.search")}
					testId="business-units-search-input"
				/>
				<Button className="ml-auto" disabled={!canCreate} onClick={() => setSelected("new")} data-testid="create-business-unit-btn">
					<Plus className="h-4 w-4" />
					{t("businessUnits.add")}
				</Button>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("businessUnits.columns.name")}</TableHead>
							<TableHead>{t("businessUnits.columns.customers")}</TableHead>
							<TableHead>{t("businessUnits.columns.users")}</TableHead>
							<TableHead>{t("businessUnits.columns.virtualKeys")}</TableHead>
							<TableHead>{t("businessUnits.columns.limits")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isLoading && units.length === 0 && (
							<TableRow>
								<TableCell colSpan={5} className="text-muted-foreground py-8 text-center">
									{t("businessUnits.empty")}
								</TableCell>
							</TableRow>
						)}
						{units.map((b) => (
							<TableRow key={b.id} className="cursor-pointer" onClick={() => setSelected(b.id)} data-testid={`business-unit-row-${b.name}`}>
								<TableCell className="font-medium">{b.name}</TableCell>
								<TableCell className="max-w-56 truncate">{(b.customers ?? []).map((c) => c.name).join(", ") || "—"}</TableCell>
								<TableCell>{b.user_count ?? 0}</TableCell>
								<TableCell>{b.virtual_key_count ?? 0}</TableCell>
								<TableCell>
									{b.access_profile ? (
										<Badge variant="secondary">{b.access_profile.name}</Badge>
									) : (b.budgets ?? []).length > 0 ? (
										(b.budgets ?? []).map((x) => (
											<span key={x.id} className="mr-2 text-xs">
												${x.current_usage.toFixed(2)} / ${x.max_limit.toFixed(2)} ({x.reset_duration})
											</span>
										))
									) : (
										<span className="text-muted-foreground">—</span>
									)}
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
			<Pager offset={offset} limit={PAGE} total={data?.total_count ?? 0} onChange={setOffset} />
			{selected && <BusinessUnitSheet id={selected} onClose={() => setSelected(null)} onCreated={setSelected} />}
		</div>
	);
}

export default BusinessUnitsView;
