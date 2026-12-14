import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import MultiBudgetLines, { type BudgetLineEntry } from "@/components/ui/multibudgets";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { TagInput } from "@/components/ui/tagInput";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import { useGetMCPClientsQuery, useGetProvidersQuery, useGetRelaysQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	type AccessProfileRequest,
	useAttachAccessProfileRolesMutation,
	useCreateAccessProfileMutation,
	useDetachAccessProfileRoleMutation,
	useGetAccessProfileQuery,
	useGetAccessProfileVersionsQuery,
	useGetRolesQuery,
	useUpdateAccessProfileMutation,
} from "@enterprise/lib/store/apis/orgApi";
import type { ProfileBudgetLine, ProfileProviderConfig } from "@enterprise/lib/types/accessProfile";
import { Plus, Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { StaticPicker } from "../org/entityPicker";
import { cleanRateLimit, profileBudgetOptions, RateLimitEditor } from "../org/limitsEditor";
import { ChipList, Empty, Section, attempt, formatDate } from "../org/shared";

const toLines = (b?: ProfileBudgetLine[]): BudgetLineEntry[] =>
	(b ?? []).map((x) => ({ id: x.id, max_limit: x.max_limit, reset_duration: x.reset_duration, reset_config: x.reset_config }));
const fromLines = (l: BudgetLineEntry[]): ProfileBudgetLine[] =>
	l.filter((x) => x.max_limit != null).map((x) => ({ max_limit: x.max_limit as number, reset_duration: x.reset_duration, reset_config: x.reset_config }));

const blank: AccessProfileRequest = {
	name: "",
	description: "",
	is_active: true,
	allow_all_providers: false,
	provider_configs: [],
	budgets: [],
	rate_limit: null,
	calendar_aligned: false,
	mcp_configs: [],
	relay_grants: [],
	auto_rotation_interval: null,
};

export default function AccessProfileSheet({ id, onClose, onCreated }: { id: string; onClose: () => void; onCreated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const isNew = id === "new";
	const { data } = useGetAccessProfileQuery(id, { skip: isNew });
	const profile = data?.access_profile;
	return (
		<Sheet open onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[820px] overflow-y-auto p-0 pt-4">
				<SheetHeader className="flex flex-col items-start px-0 py-4" headerClassName="mb-0 px-4 md:px-8 sticky -top-4 bg-card z-10">
					<div className="flex items-center gap-2">
						<SheetTitle className="truncate text-lg">{isNew ? t("accessProfiles.add") : profile?.name}</SheetTitle>
						{profile && <Badge variant="outline">v{profile.version}</Badge>}
					</div>
					<SheetDescription>{t("accessProfiles.sheetDescription")}</SheetDescription>
				</SheetHeader>
				<div className="px-4 pb-8 md:px-8">
					{isNew ? (
						<ProfileForm onSaved={onCreated} />
					) : (
						profile && (
							<Tabs defaultValue="settings">
								<TabsList>
									<TabsTrigger value="settings">{t("accessProfiles.tabs.settings")}</TabsTrigger>
									<TabsTrigger value="roles">{t("accessProfiles.tabs.roles")}</TabsTrigger>
									<TabsTrigger value="holders">{t("accessProfiles.tabs.holders")}</TabsTrigger>
									<TabsTrigger value="versions">{t("accessProfiles.tabs.versions")}</TabsTrigger>
								</TabsList>
								<TabsContent value="settings" className="pt-4">
									<ProfileForm id={id} initial={profile} />
								</TabsContent>
								<TabsContent value="roles" className="pt-4">
									<RolesTab id={id} />
								</TabsContent>
								<TabsContent value="holders" className="space-y-4 pt-4">
									<Section title={t("accessProfiles.tabs.holders")}>
										<p className="text-sm">{t("accessProfiles.userCount", { count: profile.user_count ?? 0 })}</p>
										{(profile.entities ?? []).length === 0 ? (
											<Empty>{t("accessProfiles.noEntities")}</Empty>
										) : (
											<ul className="mt-2 space-y-1 text-sm">
												{profile.entities?.map((e) => (
													<li key={e.copy_id}>
														<Badge variant="outline">{t(`kinds.${e.entity_type}`)}</Badge> <span className="font-mono text-xs">{e.entity_id}</span>
													</li>
												))}
											</ul>
										)}
										<p className="text-muted-foreground mt-3 text-xs">{t("accessProfiles.holdersHint")}</p>
									</Section>
								</TabsContent>
								<TabsContent value="versions" className="pt-4">
									<VersionsTab id={id} />
								</TabsContent>
							</Tabs>
						)
					)}
				</div>
			</SheetContent>
		</Sheet>
	);
}

function ProfileForm({ id, initial, onSaved }: { id?: string; initial?: AccessProfileRequest; onSaved?: (id: string) => void }) {
	const { t } = useTranslation("org");
	const canSave = useRbac(RbacResource.AccessProfiles, id ? RbacOperation.Update : RbacOperation.Create);
	const [form, setForm] = useState<AccessProfileRequest>(initial ?? blank);
	const [budgets, setBudgets] = useState<BudgetLineEntry[]>(toLines(initial?.budgets));
	useEffect(() => {
		if (initial) {
			setForm(initial);
			setBudgets(toLines(initial.budgets));
		}
	}, [initial]);
	const { data: providers } = useGetProvidersQuery();
	const { data: mcp } = useGetMCPClientsQuery({ limit: 500 });
	const { data: relays } = useGetRelaysQuery();
	const [create, { isLoading: creating }] = useCreateAccessProfileMutation();
	const [update, { isLoading: updating }] = useUpdateAccessProfileMutation();
	const set = (patch: Partial<AccessProfileRequest>) => setForm({ ...form, ...patch });
	const pcs = form.provider_configs ?? [];
	const setPc = (i: number, patch: Partial<ProfileProviderConfig>) => set({ provider_configs: pcs.map((p, j) => (j === i ? { ...p, ...patch } : p)) });
	const mcpIds = (form.mcp_configs ?? []).map((m) => m.mcp_client_id ?? "");
	const relayNames = (form.relay_grants ?? []).map((r) => r.relay_name ?? "");

	const save = async () => {
		const body: AccessProfileRequest = {
			name: form.name,
			description: form.description,
			is_active: form.is_active,
			allow_all_providers: form.allow_all_providers,
			provider_configs: pcs,
			budgets: fromLines(budgets),
			rate_limit: cleanRateLimit(form.rate_limit),
			calendar_aligned: form.calendar_aligned,
			mcp_configs: form.mcp_configs,
			relay_grants: form.relay_grants,
			auto_rotation_interval: form.auto_rotation_interval || "",
		};
		if (id) {
			await attempt(() => update({ id, data: body }).unwrap(), t("accessProfiles.saved"));
		} else {
			let newId = "";
			if (await attempt(async () => (newId = (await create(body).unwrap()).access_profile.id), t("accessProfiles.created"))) onSaved?.(newId);
		}
	};

	return (
		<div className="space-y-6">
			<Section title={t("accessProfiles.sections.details")}>
				<div className="space-y-4">
					<div className="space-y-1">
						<Label htmlFor="ap-name">{t("accessProfiles.fields.name")}</Label>
						<Input id="ap-name" value={form.name ?? ""} onChange={(e) => set({ name: e.target.value })} data-testid="access-profile-name-input" />
					</div>
					<div className="space-y-1">
						<Label htmlFor="ap-desc">{t("accessProfiles.fields.description")}</Label>
						<Textarea id="ap-desc" value={form.description ?? ""} onChange={(e) => set({ description: e.target.value })} />
					</div>
					<div className="flex items-center gap-2">
						<Switch id="ap-active" checked={form.is_active !== false} onCheckedChange={(v) => set({ is_active: v })} />
						<Label htmlFor="ap-active">{t("accessProfiles.active")}</Label>
					</div>
					<div className="space-y-1">
						<Label htmlFor="ap-rotation">{t("accessProfiles.fields.rotation")}</Label>
						<Input
							id="ap-rotation"
							placeholder="30d"
							value={form.auto_rotation_interval ?? ""}
							onChange={(e) => set({ auto_rotation_interval: e.target.value })}
							className="max-w-40"
						/>
						<p className="text-muted-foreground text-xs">{t("accessProfiles.fields.rotationHint")}</p>
					</div>
				</div>
			</Section>
			<Section
				title={t("accessProfiles.sections.providers")}
				action={
					<Button
						size="sm"
						variant="outline"
						disabled={form.allow_all_providers}
						onClick={() => set({ provider_configs: [...pcs, { provider_name: "", all_models_allowed: true, allowed_models: [] }] })}
					>
						<Plus className="h-4 w-4" />
						{t("accessProfiles.addProvider")}
					</Button>
				}
			>
				<div className="space-y-4">
					<div className="flex items-center gap-2">
						<Switch id="ap-all-providers" checked={!!form.allow_all_providers} onCheckedChange={(v) => set({ allow_all_providers: v })} />
						<Label htmlFor="ap-all-providers">{t("accessProfiles.allProviders")}</Label>
					</div>
					{!form.allow_all_providers && pcs.length === 0 && <Empty>{t("accessProfiles.noProviders")}</Empty>}
					{!form.allow_all_providers &&
						pcs.map((pc, i) => (
							<div key={i} className="space-y-3 rounded border p-3">
								<div className="flex items-center gap-2">
									<div className="flex-1">
										<StaticPicker
											value={pc.provider_name}
											placeholder={t("accessProfiles.selectProvider")}
											exclude={pcs.filter((_, j) => j !== i).map((p) => p.provider_name)}
											options={(providers ?? []).map((p) => ({ value: p.name, label: p.name }))}
											onChange={(v) => setPc(i, { provider_name: v })}
										/>
									</div>
									<Button variant="ghost" size="icon" aria-label={t("actions.remove")} onClick={() => set({ provider_configs: pcs.filter((_, j) => j !== i) })}>
										<Trash2 className="h-4 w-4" />
									</Button>
								</div>
								<div className="flex items-center gap-2">
									<Checkbox id={`ap-allmodels-${i}`} checked={pc.all_models_allowed !== false} onCheckedChange={(v) => setPc(i, { all_models_allowed: v === true })} />
									<Label htmlFor={`ap-allmodels-${i}`}>{t("accessProfiles.allModels")}</Label>
								</div>
								{pc.all_models_allowed === false && (
									<div className="space-y-1">
										<Label>{t("accessProfiles.allowedModels")}</Label>
										<TagInput value={pc.allowed_models ?? []} onValueChange={(v) => setPc(i, { allowed_models: v })} placeholder="gpt-4o-mini" />
									</div>
								)}
								<div className="space-y-1">
									<Label>{t("accessProfiles.blockedModels")}</Label>
									<TagInput value={pc.blacklisted_models ?? []} onValueChange={(v) => setPc(i, { blacklisted_models: v })} />
								</div>
								<MultiBudgetLines
									label={t("accessProfiles.providerBudgets")}
									lines={toLines(pc.budgets)}
									options={profileBudgetOptions}
									onChange={(l) => setPc(i, { budgets: fromLines(l) })}
								/>
							</div>
						))}
				</div>
			</Section>
			<Section title={t("accessProfiles.sections.limits")}>
				<div className="space-y-4">
					<MultiBudgetLines lines={budgets} onChange={setBudgets} options={profileBudgetOptions} maxLines={profileBudgetOptions.length} />
					<RateLimitEditor idPrefix="ap" value={form.rate_limit} onChange={(r) => set({ rate_limit: r })} />
					<div className="flex items-center gap-2">
						<Switch id="ap-calendar" checked={!!form.calendar_aligned} onCheckedChange={(v) => set({ calendar_aligned: v })} />
						<Label htmlFor="ap-calendar">{t("limits.calendarAligned")}</Label>
					</div>
				</div>
			</Section>
			<Section title={t("accessProfiles.sections.mcp")}>
				<ChipList
					items={mcpIds.map((cid) => ({ id: cid, label: mcp?.clients.find((c) => c.config.client_id === cid)?.config.name ?? cid }))}
					onRemove={(cid) => set({ mcp_configs: (form.mcp_configs ?? []).filter((m) => m.mcp_client_id !== cid) })}
					emptyText={t("accessProfiles.noMcp")}
					adder={
						<StaticPicker
							value=""
							exclude={mcpIds}
							placeholder={t("accessProfiles.addMcp")}
							options={(mcp?.clients ?? []).map((c) => ({ value: c.config.client_id, label: c.config.name }))}
							onChange={(v) => v && set({ mcp_configs: [...(form.mcp_configs ?? []), { mcp_client_id: v, tools_to_execute: ["*"] }] })}
						/>
					}
				/>
			</Section>
			<Section title={t("accessProfiles.sections.relays")}>
				<ChipList
					items={relayNames.map((n) => ({ id: n, label: n }))}
					onRemove={(n) => set({ relay_grants: (form.relay_grants ?? []).filter((r) => r.relay_name !== n) })}
					emptyText={t("accessProfiles.noRelays")}
					adder={
						<StaticPicker
							value=""
							exclude={relayNames}
							placeholder={t("accessProfiles.addRelay")}
							options={(relays?.relays ?? []).map((r) => ({ value: r.name, label: r.name }))}
							onChange={(v) => v && set({ relay_grants: [...(form.relay_grants ?? []), { relay_name: v }] })}
						/>
					}
				/>
			</Section>
			<div className="flex justify-end">
				<Button onClick={save} disabled={!canSave || !form.name || creating || updating} data-testid="access-profile-save-btn">
					{id ? t("actions.save") : t("actions.create")}
				</Button>
			</div>
		</div>
	);
}

function RolesTab({ id }: { id: string }) {
	const { t } = useTranslation("org");
	const canUpdate = useRbac(RbacResource.AccessProfiles, RbacOperation.Update);
	const { data: profile } = useGetAccessProfileQuery(id);
	const { data: roles } = useGetRolesQuery();
	const [attach] = useAttachAccessProfileRolesMutation();
	const [detach] = useDetachAccessProfileRoleMutation();
	const [applyExisting, setApplyExisting] = useState(true);
	const held = profile?.access_profile.roles ?? [];
	return (
		<Section title={t("accessProfiles.tabs.roles")}>
			<p className="text-muted-foreground mb-3 text-xs">{t("accessProfiles.rolesHint")}</p>
			<ChipList
				disabled={!canUpdate}
				items={held.map((r) => ({ id: r.role_id, label: r.role_name }))}
				emptyText={t("accessProfiles.noRoles")}
				onRemove={(rid) => attempt(() => detach({ id, roleId: rid }).unwrap(), t("accessProfiles.roleDetached"))}
				adder={
					canUpdate && (
						<div className="space-y-2">
							<StaticPicker
								value=""
								exclude={held.map((r) => r.role_id)}
								placeholder={t("accessProfiles.addRole")}
								options={(roles?.roles ?? []).map((r) => ({ value: r.id, label: r.name }))}
								onChange={(v) =>
									v && attempt(() => attach({ id, role_ids: [v], apply_to_existing: applyExisting }).unwrap(), t("accessProfiles.roleAttached"))
								}
							/>
							<div className="flex items-center gap-2">
								<Checkbox id="ap-apply-existing" checked={applyExisting} onCheckedChange={(v) => setApplyExisting(v === true)} />
								<Label htmlFor="ap-apply-existing">{t("accessProfiles.applyExisting")}</Label>
							</div>
						</div>
					)
				}
			/>
		</Section>
	);
}

function VersionsTab({ id }: { id: string }) {
	const { t } = useTranslation("org");
	const { data } = useGetAccessProfileVersionsQuery(id);
	const versions = data?.versions ?? [];
	return (
		<Section title={t("accessProfiles.tabs.versions")}>
			{versions.length === 0 ? (
				<Empty>{t("accessProfiles.noVersions")}</Empty>
			) : (
				<ul className="divide-y text-sm">
					{versions.map((v) => (
						<li key={v.version} className="flex items-center gap-3 py-2">
							<Badge variant="outline">v{v.version}</Badge>
							<span className="flex-1 truncate">{v.name}</span>
							<span className="text-muted-foreground text-xs">{v.changed_by}</span>
							<span className="text-muted-foreground text-xs">{formatDate(v.created_at)}</span>
						</li>
					))}
				</ul>
			)}
		</Section>
	);
}
