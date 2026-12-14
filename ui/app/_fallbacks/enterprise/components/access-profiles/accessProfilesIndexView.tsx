import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdownMenu";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useCloneAccessProfileMutation,
	useDeleteAccessProfileMutation,
	useGetAccessProfilesQuery,
	useSetAccessProfileActiveMutation,
} from "@enterprise/lib/store/apis/orgApi";
import type { AccessProfile } from "@enterprise/lib/types/accessProfile";
import { Copy, Edit, MoreHorizontal, Plus, Power, Send, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { ConfirmDialog, SearchBox, attempt } from "../org/shared";
import AccessProfileSheet from "./accessProfileSheet";
import PropagateDialog from "./propagateDialog";

export default function AccessProfilesIndexView() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.AccessProfiles, RbacOperation.Create);
	const canUpdate = useRbac(RbacResource.AccessProfiles, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.AccessProfiles, RbacOperation.Delete);
	const [search, setSearch] = useState("");
	const debounced = useDebouncedValue(search, 300);
	const { data, isLoading } = useGetAccessProfilesQuery({ search: debounced || undefined });
	const [selected, setSelected] = useState<string | null>(null);
	const [propagating, setPropagating] = useState<AccessProfile | null>(null);
	const [deleting, setDeleting] = useState<AccessProfile | null>(null);
	const [setActive] = useSetAccessProfileActiveMutation();
	const [clone] = useCloneAccessProfileMutation();
	const [remove, { isLoading: removing }] = useDeleteAccessProfileMutation();
	const profiles = data?.access_profiles ?? [];

	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("accessProfiles.title")}>{t("accessProfiles.description")}</PageTitle>
			<div className="mb-4 flex flex-wrap items-center gap-3">
				<SearchBox value={search} onChange={setSearch} placeholder={t("accessProfiles.search")} testId="access-profiles-search-input" />
				<Button className="ml-auto" disabled={!canCreate} onClick={() => setSelected("new")} data-testid="create-access-profile-btn">
					<Plus className="h-4 w-4" />
					{t("accessProfiles.add")}
				</Button>
			</div>
			<div className="rounded-sm border">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("accessProfiles.columns.name")}</TableHead>
							<TableHead>{t("accessProfiles.columns.status")}</TableHead>
							<TableHead>{t("accessProfiles.columns.providers")}</TableHead>
							<TableHead>{t("accessProfiles.columns.users")}</TableHead>
							<TableHead>{t("accessProfiles.columns.entities")}</TableHead>
							<TableHead>{t("accessProfiles.columns.roles")}</TableHead>
							<TableHead>{t("accessProfiles.columns.version")}</TableHead>
							<TableHead className="w-10" />
						</TableRow>
					</TableHeader>
					<TableBody>
						{!isLoading && profiles.length === 0 && (
							<TableRow>
								<TableCell colSpan={8} className="text-muted-foreground py-8 text-center">
									{t("accessProfiles.empty")}
								</TableCell>
							</TableRow>
						)}
						{profiles.map((p) => (
							<TableRow key={p.id} className="cursor-pointer" onClick={() => setSelected(p.id)} data-testid={`access-profile-row-${p.name}`}>
								<TableCell>
									<div className="font-medium">{p.name}</div>
									{p.description && <div className="text-muted-foreground max-w-64 truncate text-xs">{p.description}</div>}
								</TableCell>
								<TableCell>
									{p.is_active ? <Badge variant="outline">{t("accessProfiles.active")}</Badge> : <Badge variant="secondary">{t("accessProfiles.inactive")}</Badge>}
								</TableCell>
								<TableCell className="max-w-48 truncate">
									{p.allow_all_providers ? t("accessProfiles.allProviders") : (p.provider_configs ?? []).map((c) => c.provider_name).join(", ") || "—"}
								</TableCell>
								<TableCell>{p.user_count ?? 0}</TableCell>
								<TableCell>{p.entities?.length ?? 0}</TableCell>
								<TableCell className="max-w-40 truncate">{(p.roles ?? []).map((r) => r.role_name).join(", ") || "—"}</TableCell>
								<TableCell>v{p.version}</TableCell>
								<TableCell onClick={(e) => e.stopPropagation()}>
									<DropdownMenu>
										<DropdownMenuTrigger asChild>
											<Button variant="ghost" size="icon" className="h-8 w-8" aria-label={t("actions.menu", { name: p.name })}>
												<MoreHorizontal className="h-4 w-4" />
											</Button>
										</DropdownMenuTrigger>
										<DropdownMenuContent align="end">
											<DropdownMenuItem onSelect={() => setSelected(p.id)}>
												<Edit className="h-4 w-4" />
												{t("actions.edit")}
											</DropdownMenuItem>
											<DropdownMenuItem disabled={!canUpdate} onSelect={() => attempt(() => setActive({ id: p.id, active: !p.is_active }).unwrap())}>
												<Power className="h-4 w-4" />
												{p.is_active ? t("accessProfiles.deactivate") : t("accessProfiles.activate")}
											</DropdownMenuItem>
											<DropdownMenuItem disabled={!canCreate} onSelect={() => attempt(() => clone({ id: p.id }).unwrap(), t("accessProfiles.cloned"))}>
												<Copy className="h-4 w-4" />
												{t("accessProfiles.clone")}
											</DropdownMenuItem>
											<DropdownMenuItem disabled={!canUpdate} onSelect={() => setPropagating(p)}>
												<Send className="h-4 w-4" />
												{t("accessProfiles.propagate")}
											</DropdownMenuItem>
											<DropdownMenuItem variant="destructive" disabled={!canDelete} onSelect={() => setDeleting(p)}>
												<Trash2 className="h-4 w-4" />
												{t("actions.delete")}
											</DropdownMenuItem>
										</DropdownMenuContent>
									</DropdownMenu>
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
			{selected && <AccessProfileSheet id={selected} onClose={() => setSelected(null)} onCreated={setSelected} />}
			{propagating && <PropagateDialog profile={propagating} onClose={() => setPropagating(null)} />}
			<ConfirmDialog
				open={!!deleting}
				onOpenChange={(o) => !o && setDeleting(null)}
				title={t("accessProfiles.deleteTitle")}
				description={t("accessProfiles.deleteDescription", { name: deleting?.name ?? "" })}
				confirmLabel={t("actions.delete")}
				busy={removing}
				onConfirm={() => deleting && attempt(() => remove(deleting.id).unwrap(), t("accessProfiles.deleted"))}
			/>
		</div>
	);
}
