import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Progress } from "@/components/ui/progress";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { useGetTeamsQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useAssignUserAccessProfileMutation,
	useDeleteUserMutation,
	useGetAccessProfilesQuery,
	useGetRolesQuery,
	useGetUserAccessProfilesQuery,
	useGetUserCustomersQuery,
	useGetUserLimitsQuery,
	useGetUserQuery,
	useRemoveUserAccessProfileMutation,
	useSetUserRoleMutation,
	useSetUserTeamsMutation,
	useUpdateUserMutation,
} from "@enterprise/lib/store/apis/orgApi";
import { UserBusinessUnitsSection } from "@/components/business-units/userBusinessUnitsSection";
import { openViewAsTab } from "@/lib/store/utils/viewAs";
import { Link } from "@tanstack/react-router";
import { Eye, Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { StaticPicker } from "../org/entityPicker";
import { ChipList, ConfirmDialog, Empty, Section, SourceBadge, attempt, formatDate } from "../org/shared";

export default function UserSheet({ userId, onClose }: { userId: string; onClose: () => void }) {
	const { t } = useTranslation("org");
	const { data, isLoading } = useGetUserQuery(userId);
	const user = data?.user;
	const canUpdate = useRbac(RbacResource.Users, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.Users, RbacOperation.Delete);
	const canViewAs = useRbac(RbacResource.Users, RbacOperation.ViewAs);
	const canProfiles = useRbac(RbacResource.AccessProfiles, RbacOperation.View);
	const [confirmDelete, setConfirmDelete] = useState(false);
	const [deleteUser, { isLoading: deleting }] = useDeleteUserMutation();

	return (
		<Sheet open onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[760px] overflow-y-auto p-0 pt-4">
				<SheetHeader className="flex flex-col items-start px-0 py-4" headerClassName="mb-0 px-4 md:px-8 sticky -top-4 bg-card z-10">
					<div className="flex w-full items-center gap-2">
						<SheetTitle className="truncate text-lg">{user?.name || user?.email || t("users.title")}</SheetTitle>
						{user?.role && <Badge variant="outline">{user.role.name}</Badge>}
						<div className="ml-auto flex gap-2">
							{canViewAs && user && (
								<Button variant="outline" size="sm" onClick={() => openViewAsTab(user.id)} data-testid="user-view-as-btn">
									<Eye className="h-4 w-4" />
									{t("viewAs.action")}
								</Button>
							)}
							<Button variant="ghost" size="sm" disabled={!canDelete} onClick={() => setConfirmDelete(true)} aria-label={t("actions.delete")}>
								<Trash2 className="h-4 w-4" />
							</Button>
						</div>
					</div>
					<SheetDescription>{user?.email}</SheetDescription>
				</SheetHeader>
				{!isLoading && user && (
					<Tabs defaultValue="profile" className="px-4 pb-8 md:px-8">
						<TabsList>
							<TabsTrigger value="profile">{t("users.tabs.profile")}</TabsTrigger>
							<TabsTrigger value="memberships">{t("users.tabs.memberships")}</TabsTrigger>
							{canProfiles && <TabsTrigger value="access">{t("users.tabs.accessProfiles")}</TabsTrigger>}
							<TabsTrigger value="limits">{t("users.tabs.limits")}</TabsTrigger>
						</TabsList>
						<TabsContent value="profile" className="space-y-6 pt-4">
							<ProfileTab userId={userId} disabled={!canUpdate} />
						</TabsContent>
						<TabsContent value="memberships" className="space-y-6 pt-4">
							<MembershipsTab userId={userId} disabled={!canUpdate} />
						</TabsContent>
						{canProfiles && (
							<TabsContent value="access" className="space-y-6 pt-4">
								<AccessTab userId={userId} />
							</TabsContent>
						)}
						<TabsContent value="limits" className="space-y-6 pt-4">
							<LimitsTab userId={userId} />
						</TabsContent>
					</Tabs>
				)}
				<ConfirmDialog
					open={confirmDelete}
					onOpenChange={setConfirmDelete}
					title={t("users.deleteTitle")}
					description={t("users.deleteDescription", { name: user?.email ?? "" })}
					confirmLabel={t("actions.delete")}
					busy={deleting}
					onConfirm={async () => {
						if (await attempt(() => deleteUser(userId).unwrap(), t("users.deleted"))) onClose();
					}}
				/>
			</SheetContent>
		</Sheet>
	);
}

function ProfileTab({ userId, disabled }: { userId: string; disabled: boolean }) {
	const { t } = useTranslation("org");
	const { data } = useGetUserQuery(userId);
	const { data: roles } = useGetRolesQuery();
	const user = data?.user;
	const [name, setName] = useState("");
	const [password, setPassword] = useState("");
	const [update, { isLoading }] = useUpdateUserMutation();
	const [setRole] = useSetUserRoleMutation();
	useEffect(() => setName(user?.name ?? ""), [user?.name]);
	if (!user) return null;
	return (
		<>
			<Section title={t("users.sections.details")}>
				<div className="grid grid-cols-2 gap-4">
					<div className="space-y-1">
						<Label htmlFor="edit-user-name">{t("users.fields.name")}</Label>
						<Input id="edit-user-name" value={name} disabled={disabled} onChange={(e) => setName(e.target.value)} />
					</div>
					<div className="space-y-1">
						<Label htmlFor="edit-user-password">{t("users.fields.newPassword")}</Label>
						<Input
							id="edit-user-password"
							type="password"
							value={password}
							disabled={disabled}
							autoComplete="new-password"
							placeholder={user.has_password ? "••••••••" : t("users.fields.noPassword")}
							onChange={(e) => setPassword(e.target.value)}
						/>
					</div>
					<div className="flex items-center gap-2">
						<Switch
							id="edit-user-active"
							checked={user.active !== false}
							disabled={disabled}
							onCheckedChange={(v) => attempt(() => update({ id: userId, data: { active: v } }).unwrap())}
						/>
						<Label htmlFor="edit-user-active">{t("users.fields.active")}</Label>
					</div>
					<div className="text-muted-foreground space-y-1 text-xs">
						<div>
							{t("users.fields.source")}: {user.source ?? "manual"}
						</div>
						<div>
							{t("users.fields.lastLogin")}: {formatDate(user.last_login_at)}
						</div>
						<div>
							{t("users.fields.created")}: {formatDate(user.created_at)}
						</div>
					</div>
				</div>
				<div className="mt-4 flex justify-end">
					<Button
						size="sm"
						disabled={disabled || isLoading || (name === user.name && !password)}
						onClick={async () => {
							if (await attempt(() => update({ id: userId, data: { name, ...(password ? { password } : {}) } }).unwrap(), t("users.saved")))
								setPassword("");
						}}
					>
						{t("actions.save")}
					</Button>
				</div>
			</Section>
			<Section title={t("users.sections.role")}>
				<StaticPicker
					value={user.role_id ?? ""}
					disabled={disabled}
					clearable
					placeholder={t("users.noRole")}
					options={(roles?.roles ?? []).map((r) => ({ value: r.id, label: r.name, description: r.description }))}
					onChange={(v) => attempt(() => setRole({ id: userId, role_id: v || null }).unwrap(), t("users.roleChanged"))}
				/>
				<p className="text-muted-foreground mt-2 text-xs">{t("users.roleHint")}</p>
			</Section>
		</>
	);
}

function MembershipsTab({ userId, disabled }: { userId: string; disabled: boolean }) {
	const { t } = useTranslation("org");
	const { data } = useGetUserQuery(userId);
	const { data: teams } = useGetTeamsQuery({ limit: 500 });
	const { data: customers } = useGetUserCustomersQuery(userId);
	const [setTeams] = useSetUserTeamsMutation();
	const user = data?.user;
	if (!user) return null;
	const teamIds = (user.teams ?? []).map((m) => m.id);
	return (
		<>
			<Section title={t("users.fields.teams")}>
				<ChipList
					disabled={disabled}
					items={(user.teams ?? []).map((m) => ({ id: m.id, label: m.name, source: m.source }))}
					emptyText={t("users.noTeams")}
					onRemove={(id) => attempt(() => setTeams({ id: userId, team_ids: teamIds.filter((x) => x !== id) }).unwrap())}
					adder={
						!disabled && (
							<StaticPicker
								value=""
								exclude={teamIds}
								placeholder={t("users.addTeam")}
								options={(teams?.teams ?? []).map((x) => ({ value: x.id, label: x.name }))}
								onChange={(v) => v && attempt(() => setTeams({ id: userId, team_ids: [...teamIds, v] }).unwrap())}
							/>
						)
					}
				/>
			</Section>
			<UserBusinessUnitsSection userId={userId} businessUnits={user.business_units ?? []} disabled={disabled} />
			<Section title={t("users.sections.customers")}>
				{(customers?.customers ?? []).length === 0 ? (
					<Empty>{t("users.noCustomers")}</Empty>
				) : (
					<ul className="space-y-1 text-sm">
						{customers?.customers.map((c) => (
							<li key={c.id}>
								<span className="font-medium">{c.name}</span>{" "}
								<span className="text-muted-foreground text-xs">{t("users.via", { names: c.via.map((v) => v.name).join(", ") })}</span>
							</li>
						))}
					</ul>
				)}
			</Section>
		</>
	);
}

function AccessTab({ userId }: { userId: string }) {
	const { t } = useTranslation("org");
	const canAssign = useRbac(RbacResource.Users, RbacOperation.Update);
	const { data } = useGetUserAccessProfilesQuery(userId);
	const { data: templates } = useGetAccessProfilesQuery();
	const [assign] = useAssignUserAccessProfileMutation();
	const [remove] = useRemoveUserAccessProfileMutation();
	const copies = data?.access_profiles ?? [];
	return (
		<Section
			title={t("users.tabs.accessProfiles")}
			action={
				canAssign && (
					<div className="w-64">
						<StaticPicker
							value=""
							exclude={copies.map((c) => c.parent_profile_id ?? "")}
							placeholder={t("users.assignProfile")}
							options={(templates?.access_profiles ?? []).map((p) => ({ value: p.id, label: p.name }))}
							onChange={(v) => v && attempt(() => assign({ userId, accessProfileId: v }).unwrap(), t("users.profileAssigned"))}
						/>
					</div>
				)
			}
		>
			{copies.length === 0 ? (
				<Empty>{t("users.noProfiles")}</Empty>
			) : (
				<div className="space-y-4">
					{copies.map((c) => (
						<div key={c.id} className="space-y-2 border-b pb-3 last:border-b-0">
							<div className="flex items-center gap-2">
								<Link to="/workspace/governance/access-profiles" className="font-medium hover:underline">
									{c.name}
								</Link>
								<SourceBadge source={c.source} />
								{!c.is_active && <Badge variant="secondary">{t("accessProfiles.inactive")}</Badge>}
								{canAssign && (c.source ?? "manual") === "manual" && (
									<Button
										variant="ghost"
										size="sm"
										className="ml-auto"
										onClick={() => attempt(() => remove({ userId, copyId: c.id }).unwrap(), t("users.profileRemoved"))}
									>
										{t("actions.remove")}
									</Button>
								)}
							</div>
							{(c.budgets ?? []).map((b) => (
								<BudgetBar key={b.id} label={b.scope} current={b.current_usage} max={b.effective_max_limit ?? b.max_limit} window={b.reset_duration} />
							))}
						</div>
					))}
				</div>
			)}
		</Section>
	);
}

export function BudgetBar({ label, current, max, window }: { label: string; current: number; max: number; window: string }) {
	const pct = max > 0 ? Math.min((current / max) * 100, 100) : 0;
	return (
		<div className="space-y-1 text-xs">
			<div className="flex justify-between">
				<span className="text-muted-foreground">
					{label} · {window}
				</span>
				<span>
					${current.toFixed(2)} / ${max.toFixed(2)}
				</span>
			</div>
			<Progress value={pct} className="h-1.5" />
		</div>
	);
}

function LimitsTab({ userId }: { userId: string }) {
	const { t } = useTranslation("org");
	const { data } = useGetUserLimitsQuery(userId);
	if (!data) return null;
	return (
		<>
			<Section title={t("limits.personal")}>
				{data.profiles.length === 0 ? (
					<Empty>{t("users.noProfiles")}</Empty>
				) : (
					data.profiles.map((p) => (
						<div key={p.id} className="space-y-2 pb-2">
							<div className="text-sm font-medium">{p.name}</div>
							{p.budgets.map((b) => (
								<BudgetBar key={b.id} label={b.scope} current={b.current_usage_usd} max={b.effective_max_limit_usd} window={b.reset_duration} />
							))}
						</div>
					))
				)}
			</Section>
			<Section title={t("limits.groups")}>
				{data.groups.length === 0 ? (
					<Empty>{t("limits.noGroups")}</Empty>
				) : (
					data.groups.map((g) => (
						<div key={`${g.kind}:${g.id}`} className="space-y-2 pb-3">
							<div className="flex items-center gap-2 text-sm font-medium">
								{g.name}
								<Badge variant="outline">{t(`kinds.${g.kind}`)}</Badge>
								{g.access_profile && <Badge variant="secondary">{g.access_profile.name}</Badge>}
							</div>
							{(g.access_profile?.budgets ?? []).map((b) => (
								<BudgetBar key={b.id} label={b.scope} current={b.current_usage_usd} max={b.effective_max_limit_usd} window={b.reset_duration} />
							))}
							{g.budgets.map((b) => (
								<BudgetBar key={b.id} label={t("limits.own")} current={b.current_usage} max={b.max_limit} window={b.reset_duration} />
							))}
						</div>
					))
				)}
			</Section>
		</>
	);
}
