import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useCreateRoleMutation,
	useDeleteRoleMutation,
	useDuplicateRoleMutation,
	useGetRbacResourcesQuery,
	useGetRolesQuery,
	useUpdateRoleMutation,
} from "@enterprise/lib/store/apis/orgApi";
import type { DacScope, Role } from "@enterprise/lib/types/org";
import { ResourceDataAccessSelect, RoleDataAccessField } from "@/components/data-access/roleDataAccess";
import { Copy, Lock, Plus, Trash2 } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ConfirmDialog, attempt } from "../org/shared";

export default function RBACView() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.RBAC, RbacOperation.Create);
	const { data: roles } = useGetRolesQuery();
	const [selectedId, setSelectedId] = useState<string | null>(null);
	const [creating, setCreating] = useState(false);
	const list = roles?.roles ?? [];
	const selected = list.find((r) => r.id === selectedId) ?? list[0];

	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("rbac.title")}>{t("rbac.description")}</PageTitle>
			<div className="flex min-h-0 grow gap-4">
				<div className="w-64 shrink-0 space-y-2">
					<Button className="w-full" disabled={!canCreate} onClick={() => setCreating(true)} data-testid="create-role-btn">
						<Plus className="h-4 w-4" />
						{t("rbac.add")}
					</Button>
					<div className="rounded-sm border">
						{list.map((r) => (
							<button
								type="button"
								key={r.id}
								onClick={() => setSelectedId(r.id)}
								className={cn("hover:bg-accent flex w-full items-center gap-2 border-b px-3 py-2 text-left text-sm last:border-b-0", selected?.id === r.id && "bg-accent")}
								data-testid={`role-item-${r.name}`}
							>
								{r.is_system_role && <Lock className="text-muted-foreground h-3 w-3" />}
								<span className="flex-1 truncate">{r.name}</span>
								<span className="text-muted-foreground text-xs">{t("rbac.userCount", { count: r.user_count })}</span>
							</button>
						))}
					</div>
				</div>
				<div className="min-w-0 flex-1 overflow-y-auto">{selected && <RoleEditor key={selected.id} role={selected} onDeleted={() => setSelectedId(null)} onDuplicated={setSelectedId} />}</div>
			</div>
			{creating && <CreateRoleDialog onClose={() => setCreating(false)} onCreated={setSelectedId} />}
		</div>
	);
}

function RoleEditor({ role, onDeleted, onDuplicated }: { role: Role; onDeleted: () => void; onDuplicated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const canUpdate = useRbac(RbacResource.RBAC, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.RBAC, RbacOperation.Delete);
	const canCreate = useRbac(RbacResource.RBAC, RbacOperation.Create);
	const { data: resources } = useGetRbacResourcesQuery();
	const [perms, setPerms] = useState<Set<string>>(new Set());
	const [dac, setDac] = useState<DacScope>(role.dac);
	const [entityDac, setEntityDac] = useState<Record<string, DacScope>>(role.entity_dac ?? {});
	const [description, setDescription] = useState(role.description);
	const [confirmDelete, setConfirmDelete] = useState(false);
	const [update, { isLoading }] = useUpdateRoleMutation();
	const [remove, { isLoading: deleting }] = useDeleteRoleMutation();
	const [duplicate] = useDuplicateRoleMutation();
	useEffect(() => {
		setPerms(new Set(role.permissions.map((p) => `${p.resource}:${p.operation}`)));
		setDac(role.dac);
		setEntityDac(role.entity_dac ?? {});
		setDescription(role.description);
	}, [role]);
	const operations = useMemo(() => {
		const seen: string[] = [];
		for (const r of resources?.resources ?? []) for (const o of r.operations) if (!seen.includes(o)) seen.push(o);
		return seen;
	}, [resources]);
	const toggle = (key: string, on: boolean) => {
		const next = new Set(perms);
		if (on) next.add(key);
		else next.delete(key);
		setPerms(next);
	};
	const toggleRow = (resource: string, ops: string[], on: boolean) => {
		const next = new Set(perms);
		for (const o of ops) {
			if (on) next.add(`${resource}:${o}`);
			else next.delete(`${resource}:${o}`);
		}
		setPerms(next);
	};
	const save = () =>
		attempt(
			() =>
				update({
					id: role.id,
					data: {
						description,
						dac, entity_dac: entityDac,
						permissions: [...perms].map((k) => {
							const [resource, operation] = k.split(":");
							return { resource, operation };
						}),
					},
				}).unwrap(),
			t("rbac.saved"),
		);

	return (
		<div className="space-y-4">
			<div className="flex items-center gap-2">
				<h2 className="text-lg font-semibold">{role.name}</h2>
				{role.is_system_role && <Badge variant="secondary">{t("rbac.system")}</Badge>}
				<div className="ml-auto flex gap-2">
					<Button
						variant="outline"
						size="sm"
						disabled={!canCreate}
						onClick={() => attempt(async () => onDuplicated((await duplicate({ id: role.id }).unwrap()).role.id), t("rbac.duplicated"))}
					>
						<Copy className="h-4 w-4" />
						{t("rbac.duplicate")}
					</Button>
					<Button variant="outline" size="sm" disabled={!canDelete || role.is_system_role} onClick={() => setConfirmDelete(true)}>
						<Trash2 className="h-4 w-4" />
						{t("actions.delete")}
					</Button>
					<Button size="sm" disabled={!canUpdate || isLoading} onClick={save} data-testid="role-save-btn">
						{t("actions.save")}
					</Button>
				</div>
			</div>
			<div className="space-y-1">
				<Label htmlFor="role-desc">{t("rbac.fields.description")}</Label>
				<Textarea id="role-desc" value={description} disabled={!canUpdate} onChange={(e) => setDescription(e.target.value)} />
			</div>
			<div className="grid grid-cols-1 gap-4 md:grid-cols-2">
				<RoleDataAccessField value={dac} onChange={setDac} disabled={!canUpdate} />
				{role.access_profiles.length > 0 && (
					<div className="space-y-1">
						<Label>{t("rbac.fields.accessProfiles")}</Label>
						<div className="flex flex-wrap gap-1">
							{role.access_profiles.map((p) => (
								<Badge key={p.id} variant="outline">
									{p.name}
								</Badge>
							))}
						</div>
					</div>
				)}
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("rbac.columns.resource")}</TableHead>
							{operations.map((o) => (
								<TableHead key={o} className="text-center">
									{o}
								</TableHead>
							))}
							<TableHead>{t("rbac.columns.scope")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{(resources?.resources ?? []).map((r) => {
							const all = r.operations.every((o) => perms.has(`${r.name}:${o}`));
							return (
								<TableRow key={r.name}>
									<TableCell>
										<label className="flex items-center gap-2">
											<Checkbox checked={all} disabled={!canUpdate} onCheckedChange={(v) => toggleRow(r.name, r.operations, v === true)} aria-label={t("rbac.allFor", { name: r.name })} />
											<span className="text-sm">{r.name}</span>
										</label>
									</TableCell>
									{operations.map((o) => (
										<TableCell key={o} className="text-center">
											{r.operations.includes(o) && (
												<Checkbox
													checked={perms.has(`${r.name}:${o}`)}
													disabled={!canUpdate}
													onCheckedChange={(v) => toggle(`${r.name}:${o}`, v === true)}
													aria-label={`${r.name} ${o}`}
												/>
											)}
										</TableCell>
									))}
									<TableCell>
										{r.supports_dac && (
											<ResourceDataAccessSelect
												resource={r.name}
												value={entityDac[r.name]}
												disabled={!canUpdate}
												onChange={(v) => {
													const next = { ...entityDac };
													if (v === undefined) delete next[r.name];
													else next[r.name] = v;
													setEntityDac(next);
												}}
											/>
										)}
									</TableCell>
								</TableRow>
							);
						})}
					</TableBody>
				</Table>
			</div>
			<ConfirmDialog
				open={confirmDelete}
				onOpenChange={setConfirmDelete}
				title={t("rbac.deleteTitle")}
				description={t("rbac.deleteDescription", { name: role.name })}
				confirmLabel={t("actions.delete")}
				busy={deleting}
				onConfirm={async () => {
					if (await attempt(() => remove(role.id).unwrap(), t("rbac.deleted"))) onDeleted();
				}}
			/>
		</div>
	);
}

function CreateRoleDialog({ onClose, onCreated }: { onClose: () => void; onCreated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const { t: tCommon } = useTranslation("common");
	const [name, setName] = useState("");
	const [description, setDescription] = useState("");
	const [create, { isLoading }] = useCreateRoleMutation();
	// New roles start on their own data.
	return (
		<Dialog open onOpenChange={(o) => !o && onClose()}>
			<DialogContent className="max-w-md">
				<DialogHeader>
					<DialogTitle>{t("rbac.add")}</DialogTitle>
				</DialogHeader>
				<div className="space-y-3">
					<div className="space-y-1">
						<Label htmlFor="new-role-name">{t("rbac.fields.name")}</Label>
						<Input id="new-role-name" value={name} onChange={(e) => setName(e.target.value)} data-testid="role-name-input" />
					</div>
					<div className="space-y-1">
						<Label htmlFor="new-role-desc">{t("rbac.fields.description")}</Label>
						<Textarea id="new-role-desc" value={description} onChange={(e) => setDescription(e.target.value)} />
					</div>
				</div>
				<DialogFooter>
					<Button variant="outline" onClick={onClose}>
						{tCommon("cancel")}
					</Button>
					<Button
						disabled={!name || isLoading}
						onClick={async () => {
							let id = "";
							if (await attempt(async () => (id = (await create({ name, description, dac: "own-data" as const }).unwrap()).role.id), t("rbac.created"))) {
								onClose();
								onCreated(id);
							}
						}}
					>
						{t("actions.create")}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
