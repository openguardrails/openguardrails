import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { useGetTeamsQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useCreateUserMutation, useGetRolesQuery, useGetUsersQuery } from "@enterprise/lib/store/apis/orgApi";
import { BusinessUnitsField } from "@/components/business-units/businessUnitsField";
import { Plus } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { StaticPicker } from "../org/entityPicker";
import { ChipList, Pager, SearchBox, attempt } from "../org/shared";
import UserSheet from "./userSheet";

const PAGE = 25;
const ALL = "__all__";

export default function UsersView() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.Users, RbacOperation.Create);
	const [search, setSearch] = useState("");
	const [roleId, setRoleId] = useState(ALL);
	const [offset, setOffset] = useState(0);
	const [selected, setSelected] = useState<string | null>(null);
	const [creating, setCreating] = useState(false);
	const debounced = useDebouncedValue(search, 300);
	const { data, isLoading } = useGetUsersQuery({
		limit: PAGE,
		offset,
		search: debounced || undefined,
		role_id: roleId === ALL ? undefined : roleId,
	});
	const { data: roles } = useGetRolesQuery();
	const users = data?.users ?? [];

	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("users.title")}>{t("users.description")}</PageTitle>
			<div className="mb-4 flex flex-wrap items-center gap-3">
				<SearchBox
					value={search}
					onChange={(v) => {
						setSearch(v);
						setOffset(0);
					}}
					placeholder={t("users.search")}
					testId="users-search-input"
				/>
				<Select
					value={roleId}
					onValueChange={(v) => {
						setRoleId(v);
						setOffset(0);
					}}
				>
					<SelectTrigger className="w-44" aria-label={t("users.filterRole")}>
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						<SelectItem value={ALL}>{t("users.allRoles")}</SelectItem>
						{roles?.roles.map((r) => (
							<SelectItem key={r.id} value={r.id}>
								{r.name}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
				<Button className="ml-auto" disabled={!canCreate} onClick={() => setCreating(true)} data-testid="create-user-btn">
					<Plus className="h-4 w-4" />
					{t("users.add")}
				</Button>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("users.columns.user")}</TableHead>
							<TableHead>{t("users.columns.role")}</TableHead>
							<TableHead>{t("users.columns.teams")}</TableHead>
							<TableHead>{t("users.columns.businessUnits")}</TableHead>
							<TableHead>{t("users.columns.accessProfiles")}</TableHead>
							<TableHead>{t("users.columns.status")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isLoading && users.length === 0 && (
							<TableRow>
								<TableCell colSpan={6} className="text-muted-foreground py-8 text-center">
									{t("users.empty")}
								</TableCell>
							</TableRow>
						)}
						{users.map((u) => (
							<TableRow key={u.id} className="cursor-pointer" onClick={() => setSelected(u.id)} data-testid={`user-row-${u.email}`}>
								<TableCell>
									<div className="font-medium">{u.name || u.email}</div>
									{u.name && <div className="text-muted-foreground text-xs">{u.email}</div>}
								</TableCell>
								<TableCell>{u.role ? <Badge variant="outline">{u.role.name}</Badge> : <span className="text-muted-foreground">{t("users.noRole")}</span>}</TableCell>
								<TableCell className="max-w-48 truncate">{(u.teams ?? []).map((m) => m.name).join(", ") || "—"}</TableCell>
								<TableCell className="max-w-48 truncate">{(u.business_units ?? []).map((m) => m.name).join(", ") || "—"}</TableCell>
								<TableCell className="max-w-48 truncate">{(u.access_profiles ?? []).map((p) => p.name).join(", ") || "—"}</TableCell>
								<TableCell>
									{u.active === false ? <Badge variant="secondary">{t("users.inactive")}</Badge> : <Badge variant="outline">{t("users.active")}</Badge>}
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
			<Pager offset={offset} limit={PAGE} total={data?.total_count ?? 0} onChange={setOffset} />
			{creating && <CreateUserDialog onClose={() => setCreating(false)} onCreated={(id) => setSelected(id)} />}
			{selected && <UserSheet userId={selected} onClose={() => setSelected(null)} />}
		</div>
	);
}

function CreateUserDialog({ onClose, onCreated }: { onClose: () => void; onCreated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const { t: tCommon } = useTranslation("common");
	const [name, setName] = useState("");
	const [email, setEmail] = useState("");
	const [password, setPassword] = useState("");
	const [roleId, setRoleId] = useState("");
	const [teamIds, setTeamIds] = useState<string[]>([]);
	const [buIds, setBuIds] = useState<string[]>([]);
	const { data: roles } = useGetRolesQuery();
	const { data: teams } = useGetTeamsQuery({ limit: 500 });
	const [create, { isLoading }] = useCreateUserMutation();
	const teamName = (id: string) => teams?.teams.find((x) => x.id === id)?.name ?? id;

	const submit = async () => {
		let id = "";
		const ok = await attempt(async () => {
			const r = await create({
				name,
				email,
				role_id: roleId || null,
				password: password || undefined,
				team_ids: teamIds,
				...(buIds.length > 0 ? { business_unit_ids: buIds } : {}),
			}).unwrap();
			id = r.user.id;
		}, t("users.created"));
		if (ok) {
			onClose();
			onCreated(id);
		}
	};

	return (
		<Dialog open onOpenChange={(o) => !o && onClose()}>
			<DialogContent className="max-w-lg">
				<DialogHeader>
					<DialogTitle>{t("users.add")}</DialogTitle>
					<DialogDescription>{t("users.addDescription")}</DialogDescription>
				</DialogHeader>
				<div className="space-y-4">
					<div className="space-y-1">
						<Label htmlFor="user-email">{t("users.fields.email")}</Label>
						<Input id="user-email" type="email" value={email} onChange={(e) => setEmail(e.target.value)} data-testid="user-email-input" />
					</div>
					<div className="space-y-1">
						<Label htmlFor="user-name">{t("users.fields.name")}</Label>
						<Input id="user-name" value={name} onChange={(e) => setName(e.target.value)} />
					</div>
					<div className="space-y-1">
						<Label htmlFor="user-password">{t("users.fields.password")}</Label>
						<Input id="user-password" type="password" value={password} onChange={(e) => setPassword(e.target.value)} autoComplete="new-password" />
						<p className="text-muted-foreground text-xs">{t("users.fields.passwordHint")}</p>
					</div>
					<div className="space-y-1">
						<Label>{t("users.fields.role")}</Label>
						<StaticPicker
							value={roleId}
							onChange={setRoleId}
							clearable
							placeholder={t("users.noRole")}
							options={(roles?.roles ?? []).map((r) => ({ value: r.id, label: r.name }))}
						/>
					</div>
					<div className="space-y-1">
						<Label>{t("users.fields.teams")}</Label>
						<ChipList
							items={teamIds.map((id) => ({ id, label: teamName(id) }))}
							onRemove={(id) => setTeamIds(teamIds.filter((x) => x !== id))}
							emptyText={t("users.noTeams")}
							adder={
								<StaticPicker
									value=""
									onChange={(v) => v && setTeamIds([...teamIds, v])}
									exclude={teamIds}
									placeholder={t("users.addTeam")}
									options={(teams?.teams ?? []).map((x) => ({ value: x.id, label: x.name }))}
								/>
							}
						/>
					</div>
					<BusinessUnitsField value={buIds} onChange={setBuIds} />
				</div>
				<DialogFooter>
					<Button variant="outline" onClick={onClose}>
						{tCommon("cancel")}
					</Button>
					<Button onClick={submit} isLoading={isLoading} disabled={!email || isLoading} data-testid="user-create-submit">
						{t("actions.create")}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
