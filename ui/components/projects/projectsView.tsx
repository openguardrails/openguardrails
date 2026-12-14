import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useGetProjectsQuery } from "@/lib/store/apis/organizationApi";
import type { ProjectStatus } from "@/lib/types/project";
import { Plus } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Pager, SearchBox } from "@enterprise/components/org/shared";
import ProjectSheet from "./projectSheet";

const PAGE = 25;

const STATUS_VARIANT: Record<ProjectStatus, "default" | "secondary" | "destructive"> = {
	active: "default",
	disabled: "secondary",
	expired: "destructive",
};

export function ProjectsView() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.Projects, RbacOperation.Create);
	const [search, setSearch] = useState("");
	const [offset, setOffset] = useState(0);
	const [selected, setSelected] = useState<string | null>(null);
	const debounced = useDebouncedValue(search, 300);
	const { data, isLoading } = useGetProjectsQuery({ limit: PAGE, offset, search: debounced || undefined });
	const projects = data?.projects ?? [];
	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("projects.title")}>{t("projects.description")}</PageTitle>
			<div className="mb-4 flex flex-wrap items-center gap-3">
				<SearchBox
					value={search}
					onChange={(v) => {
						setSearch(v);
						setOffset(0);
					}}
					placeholder={t("projects.search")}
					testId="projects-search-input"
				/>
				<Button className="ml-auto" disabled={!canCreate} onClick={() => setSelected("new")} data-testid="create-project-btn">
					<Plus className="h-4 w-4" />
					{t("projects.add")}
				</Button>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("projects.columns.name")}</TableHead>
							<TableHead>{t("projects.columns.status")}</TableHead>
							<TableHead>{t("projects.columns.access")}</TableHead>
							<TableHead>{t("projects.columns.accounting")}</TableHead>
							<TableHead>{t("projects.columns.members")}</TableHead>
							<TableHead>{t("projects.columns.budget")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isLoading && projects.length === 0 && (
							<TableRow>
								<TableCell colSpan={6} className="text-muted-foreground py-8 text-center">
									{t("projects.empty")}
								</TableCell>
							</TableRow>
						)}
						{projects.map((p) => (
							<TableRow key={p.id} className="cursor-pointer" onClick={() => setSelected(p.id)} data-testid={`project-row-${p.name}`}>
								<TableCell className="font-medium">
									<div>{p.name}</div>
									{p.description && <div className="text-muted-foreground max-w-72 truncate text-xs">{p.description}</div>}
								</TableCell>
								<TableCell>
									<Badge variant={STATUS_VARIANT[p.status] ?? "secondary"}>{t(`projects.status.${p.status}`)}</Badge>
								</TableCell>
								<TableCell>{t(`projects.accessRule.${p.access_rule}`)}</TableCell>
								<TableCell>{t(`projects.accounting.${p.accounting_mode}`)}</TableCell>
								<TableCell>
									{p.membership_mode === "open" ? t("projects.membership.open") : p.member_count}
								</TableCell>
								<TableCell>
									{(p.budgets ?? []).length > 0 ? (
										(p.budgets ?? []).map((x) => (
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
			{selected && <ProjectSheet id={selected} onClose={() => setSelected(null)} onCreated={setSelected} />}
		</div>
	);
}

export default ProjectsView;
