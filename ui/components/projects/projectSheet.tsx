import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import MultiBudgetLines, { type BudgetLineEntry } from "@/components/ui/multibudgets";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { useGetProvidersQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useAddProjectMembersMutation,
	useCreateProjectMutation,
	useDeleteProjectMutation,
	useGetProjectMembersQuery,
	useGetProjectQuery,
	useRemoveProjectMemberMutation,
	useUpdateProjectMutation,
} from "@/lib/store/apis/organizationApi";
import type {
	Project,
	ProjectAccessRule,
	ProjectAccountingMode,
	ProjectMembershipMode,
	ProjectProviderConfig,
	ProjectRequest,
	ProjectSplitPolicy,
} from "@/lib/types/project";
import { Plus, Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { StaticPicker, UserPicker } from "@enterprise/components/org/entityPicker";
import { cleanRateLimit, RateLimitEditor, type RateLimitDraft } from "@enterprise/components/org/limitsEditor";
import { ChipList, ConfirmDialog, Section, attempt } from "@enterprise/components/org/shared";

type ContentLogging = "inherit" | "off" | "on";

interface ProviderRow {
	provider_name: string;
	models: string;
	base?: ProjectProviderConfig;
}

const toRow = (pc: ProjectProviderConfig): ProviderRow => ({
	provider_name: pc.provider_name,
	models: pc.all_models_allowed || (pc.allowed_models ?? []).includes("*") ? "*" : (pc.allowed_models ?? []).join(", "),
	base: pc,
});

const fromRow = (r: ProviderRow): ProjectProviderConfig => {
	const models = r.models
		.split(",")
		.map((m) => m.trim())
		.filter(Boolean);
	const all = models.length === 0 || models.includes("*");
	return { ...(r.base ?? {}), provider_name: r.provider_name, all_models_allowed: all, allowed_models: all ? ["*"] : models };
};

/** The headers a request sends to opt in, shown as a ready-to-paste call. */
export function useProjectSnippet(project?: Pick<Project, "name">): string {
	const origin = typeof window === "undefined" ? "" : window.location.origin;
	if (!project) return "";
	return [
		`curl ${origin}/v1/chat/completions \\`,
		`  -H "Authorization: Bearer $OGR_VIRTUAL_KEY" \\`,
		`  -H "x-ogr-project-name: ${project.name}" \\`,
		`  -H "Content-Type: application/json" \\`,
		`  -d '{"model": "openai/gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'`,
	].join("\n");
}

export default function ProjectSheet({ id, onClose, onCreated }: { id: string; onClose: () => void; onCreated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const isNew = id === "new";
	const canUpdate = useRbac(RbacResource.Projects, isNew ? RbacOperation.Create : RbacOperation.Update);
	const canDelete = useRbac(RbacResource.Projects, RbacOperation.Delete);
	const { data } = useGetProjectQuery(id, { skip: isNew });
	const project = data?.project;
	const { data: providers } = useGetProvidersQuery();
	const [name, setName] = useState("");
	const [description, setDescription] = useState("");
	const [active, setActive] = useState(true);
	const [expiresAt, setExpiresAt] = useState("");
	const [membership, setMembership] = useState<ProjectMembershipMode>("explicit");
	const [accessRule, setAccessRule] = useState<ProjectAccessRule>("intersect");
	const [accounting, setAccounting] = useState<ProjectAccountingMode>("both");
	const [split, setSplit] = useState<ProjectSplitPolicy>("none");
	const [contentLogging, setContentLogging] = useState<ContentLogging>("inherit");
	const [rows, setRows] = useState<ProviderRow[]>([]);
	const [budgets, setBudgets] = useState<BudgetLineEntry[]>([]);
	const [rateLimit, setRateLimit] = useState<RateLimitDraft | null>(null);
	const [calendar, setCalendar] = useState(false);
	const [confirmDelete, setConfirmDelete] = useState(false);
	const [create, { isLoading: creating }] = useCreateProjectMutation();
	const [update, { isLoading: updating }] = useUpdateProjectMutation();
	const [remove, { isLoading: deleting }] = useDeleteProjectMutation();
	const snippet = useProjectSnippet(project);

	useEffect(() => {
		if (!project) return;
		setName(project.name);
		setDescription(project.description ?? "");
		setActive(project.is_active);
		setExpiresAt(project.expires_at ? project.expires_at.slice(0, 10) : "");
		setMembership(project.membership_mode);
		setAccessRule(project.access_rule);
		setAccounting(project.accounting_mode);
		setSplit(project.split_policy);
		setContentLogging(project.disable_content_logging == null ? "inherit" : project.disable_content_logging ? "off" : "on");
		setRows((project.provider_configs ?? []).map(toRow));
		setBudgets((project.budgets ?? []).map((b) => ({ id: b.id, max_limit: b.max_limit, reset_duration: b.reset_duration, reset_config: b.reset_config })));
		setRateLimit(project.rate_limit ?? null);
		setCalendar(!!project.calendar_aligned);
	}, [project]);

	const save = async () => {
		const body: ProjectRequest = {
			description,
			is_active: active,
			expires_at: expiresAt ? new Date(`${expiresAt}T23:59:59Z`).toISOString() : null,
			membership_mode: membership,
			access_rule: accessRule,
			accounting_mode: accounting,
			split_policy: split,
			disable_content_logging: contentLogging === "inherit" ? null : contentLogging === "off",
			provider_configs: rows.filter((r) => r.provider_name).map(fromRow),
			budgets: budgets.filter((b) => b.max_limit != null).map((b) => ({ ...b })),
			rate_limit: cleanRateLimit(rateLimit) as ProjectRequest["rate_limit"],
			calendar_aligned: calendar,
		};
		if (isNew) {
			let newId = "";
			const ok = await attempt(async () => {
				const r = await create({ ...body, name }).unwrap();
				newId = r.project.id;
			}, t("projects.created"));
			if (ok) onCreated(newId);
		} else {
			await attempt(() => update({ id, data: body }).unwrap(), t("projects.saved"));
		}
	};

	const providerOptions = (providers ?? []).map((p) => ({ value: p.name, label: p.name }));
	const select = <T extends string>(idp: string, value: T, onChange: (v: T) => void, options: ReadonlyArray<readonly [T, string]>) => (
		<Select value={value} onValueChange={(v) => onChange(v as T)} disabled={!canUpdate}>
			<SelectTrigger id={idp} className="w-full">
				<SelectValue />
			</SelectTrigger>
			<SelectContent>
				{options.map(([v, label]) => (
					<SelectItem key={v} value={v}>
						{label}
					</SelectItem>
				))}
			</SelectContent>
		</Select>
	);

	return (
		<Sheet open onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[760px] overflow-y-auto p-0 pt-4">
				<SheetHeader className="flex flex-col items-start px-0 py-4" headerClassName="mb-0 px-4 md:px-8 sticky -top-4 bg-card z-10">
					<div className="flex w-full items-center gap-2">
						<SheetTitle className="truncate text-lg">{isNew ? t("projects.add") : project?.name}</SheetTitle>
						{project && <Badge variant="secondary">{t(`projects.status.${project.status}`)}</Badge>}
						{!isNew && (
							<Button variant="ghost" size="sm" className="ml-auto" disabled={!canDelete} onClick={() => setConfirmDelete(true)} aria-label={t("actions.delete")}>
								<Trash2 className="h-4 w-4" />
							</Button>
						)}
					</div>
					<SheetDescription>{t("projects.sheetDescription")}</SheetDescription>
				</SheetHeader>
				<div className="space-y-6 px-4 pb-8 md:px-8">
					{project?.permits_nothing && <p className="text-destructive text-sm">{t("projects.permitsNothing")}</p>}
					{project?.empty_roster && <p className="text-muted-foreground text-sm">{t("projects.emptyRoster")}</p>}
					<Section title={t("projects.sections.details")}>
						<div className="space-y-4">
							<div className="space-y-1">
								<Label htmlFor="project-name">{t("projects.columns.name")}</Label>
								<Input id="project-name" value={name} disabled={!isNew} onChange={(e) => setName(e.target.value)} data-testid="project-name-input" />
							</div>
							<div className="space-y-1">
								<Label htmlFor="project-description">{t("projects.fields.description")}</Label>
								<Textarea id="project-description" value={description} disabled={!canUpdate} onChange={(e) => setDescription(e.target.value)} rows={2} />
							</div>
							<div className="grid grid-cols-2 gap-4">
								<div className="flex items-center gap-2">
									<Switch id="project-active" checked={active} disabled={!canUpdate} onCheckedChange={setActive} />
									<Label htmlFor="project-active">{t("projects.fields.active")}</Label>
								</div>
								<div className="space-y-1">
									<Label htmlFor="project-expires">{t("projects.fields.expiresAt")}</Label>
									<Input id="project-expires" type="date" value={expiresAt} disabled={!canUpdate} onChange={(e) => setExpiresAt(e.target.value)} />
								</div>
							</div>
						</div>
					</Section>
					<Section title={t("projects.sections.access")}>
						<div className="space-y-4">
							<div className="grid grid-cols-2 gap-4">
								<div className="space-y-1">
									<Label htmlFor="project-membership">{t("projects.fields.membership")}</Label>
									{select("project-membership", membership, setMembership, [
										["explicit", t("projects.membership.explicit")],
										["open", t("projects.membership.open")],
									])}
								</div>
								<div className="space-y-1">
									<Label htmlFor="project-rule">{t("projects.fields.accessRule")}</Label>
									{select("project-rule", accessRule, setAccessRule, [
										["intersect", t("projects.accessRule.intersect")],
										["union", t("projects.accessRule.union")],
									])}
								</div>
							</div>
							<p className="text-muted-foreground text-xs">{t(`projects.accessRuleHelp.${accessRule}`)}</p>
							<div className="space-y-2">
								<Label>{t("projects.fields.providers")}</Label>
								{rows.length === 0 && <p className="text-muted-foreground text-sm">{t("projects.noProviders")}</p>}
								{rows.map((r, i) => (
									<div key={`${r.provider_name}-${i}`} className="flex items-center gap-2">
										<div className="w-48 shrink-0">
											<StaticPicker
												value={r.provider_name}
												exclude={rows.map((x) => x.provider_name).filter((n) => n !== r.provider_name)}
												placeholder={t("projects.pickProvider")}
												options={providerOptions}
												onChange={(v) => setRows(rows.map((x, j) => (j === i ? { ...x, provider_name: v ?? "" } : x)))}
											/>
										</div>
										<Input
											value={r.models}
											disabled={!canUpdate}
											placeholder={t("projects.modelsPlaceholder")}
											aria-label={t("projects.fields.models")}
											onChange={(e) => setRows(rows.map((x, j) => (j === i ? { ...x, models: e.target.value } : x)))}
										/>
										<Button
											variant="ghost"
											size="sm"
											disabled={!canUpdate}
											aria-label={t("actions.removeNamed", { name: r.provider_name })}
											onClick={() => setRows(rows.filter((_, j) => j !== i))}
										>
											<Trash2 className="h-4 w-4" />
										</Button>
									</div>
								))}
								<Button variant="outline" size="sm" disabled={!canUpdate} onClick={() => setRows([...rows, { provider_name: "", models: "*" }])}>
									<Plus className="h-4 w-4" />
									{t("projects.addProvider")}
								</Button>
							</div>
						</div>
					</Section>
					<Section title={t("projects.sections.spend")}>
						<div className="space-y-4">
							<div className="grid grid-cols-2 gap-4">
								<div className="space-y-1">
									<Label htmlFor="project-accounting">{t("projects.fields.accounting")}</Label>
									{select("project-accounting", accounting, setAccounting, [
										["both", t("projects.accounting.both")],
										["project_only", t("projects.accounting.project_only")],
										["principal_only", t("projects.accounting.principal_only")],
									])}
								</div>
								<div className="space-y-1">
									<Label htmlFor="project-split">{t("projects.fields.split")}</Label>
									{select("project-split", split, setSplit, [
										["none", t("projects.split.none")],
										["equal", t("projects.split.equal")],
									])}
								</div>
							</div>
							<MultiBudgetLines lines={budgets} onChange={setBudgets} />
							<RateLimitEditor idPrefix="project" value={rateLimit} onChange={setRateLimit} />
							<div className="flex items-center gap-2">
								<Switch id="project-calendar" checked={calendar} disabled={!canUpdate} onCheckedChange={setCalendar} />
								<Label htmlFor="project-calendar">{t("limits.calendarAligned")}</Label>
							</div>
							<div className="space-y-1">
								<Label htmlFor="project-content-logging">{t("projects.fields.contentLogging")}</Label>
								{select("project-content-logging", contentLogging, setContentLogging, [
									["inherit", t("projects.contentLogging.inherit")],
									["off", t("projects.contentLogging.off")],
									["on", t("projects.contentLogging.on")],
								])}
							</div>
						</div>
					</Section>
					<div className="flex justify-end">
						<Button onClick={save} disabled={!canUpdate || !name || creating || updating} data-testid="project-save-btn">
							{isNew ? t("actions.create") : t("actions.save")}
						</Button>
					</div>
					{!isNew && project && (
						<>
							{project.membership_mode === "explicit" && <MembersSection projectId={project.id} canManage={canUpdate} />}
							<Section title={t("projects.sections.use")}>
								<p className="text-muted-foreground mb-2 text-sm">{t("projects.useDescription")}</p>
								<pre className="bg-muted overflow-x-auto rounded-sm p-3 text-xs" data-testid="project-use-snippet">
									{snippet}
								</pre>
								<Button variant="outline" size="sm" className="mt-2" onClick={() => attempt(() => navigator.clipboard.writeText(snippet), t("projects.copied"))}>
									{t("actions.copy")}
								</Button>
							</Section>
						</>
					)}
				</div>
				<ConfirmDialog
					open={confirmDelete}
					onOpenChange={setConfirmDelete}
					title={t("projects.deleteTitle")}
					description={t("projects.deleteDescription", { name: project?.name ?? "" })}
					confirmLabel={t("actions.delete")}
					busy={deleting}
					onConfirm={async () => {
						if (await attempt(() => remove(id).unwrap(), t("projects.deleted"))) onClose();
					}}
				/>
			</SheetContent>
		</Sheet>
	);
}

function MembersSection({ projectId, canManage }: { projectId: string; canManage: boolean }) {
	const { t } = useTranslation("org");
	const { data } = useGetProjectMembersQuery(projectId);
	const [add] = useAddProjectMembersMutation();
	const [remove] = useRemoveProjectMemberMutation();
	const members = data?.members ?? [];
	const cap = (m: (typeof members)[number]) => {
		const b = m.budget_shares.find((s) => s.scope === "global") ?? m.budget_shares[0];
		return b ? ` · $${b.current_usage.toFixed(2)} / $${b.max_limit.toFixed(2)}` : "";
	};
	return (
		<Section title={t("projects.columns.members")}>
			<ChipList
				disabled={!canManage}
				items={members.map((m) => ({ id: m.id, label: `${m.user_name || m.user_email}${cap(m)}` }))}
				emptyText={t("projects.noMembers")}
				onRemove={(mid) => attempt(() => remove({ id: projectId, memberId: mid }).unwrap())}
				adder={
					canManage && (
						<UserPicker
							value=""
							exclude={members.map((m) => m.user_id)}
							placeholder={t("projects.addMember")}
							onChange={(v) => v && attempt(() => add({ id: projectId, user_ids: [v] }).unwrap())}
						/>
					)
				}
			/>
		</Section>
	);
}
