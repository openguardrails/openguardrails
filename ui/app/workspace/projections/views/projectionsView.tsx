import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import {
	AlertDialog,
	AlertDialogCancel,
	AlertDialogContent,
	AlertDialogDescription,
	AlertDialogFooter,
	AlertDialogHeader,
	AlertDialogTitle,
} from "@/components/ui/alertDialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdownMenu";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useActionParam } from "@/hooks/useActionParam";
import { getErrorMessage } from "@/lib/store";
import { useDeleteProjectionMutation, useGetProjectionsQuery, useUpdateProjectionMutation } from "@/lib/store/apis/projectionsApi";
import type { Projection } from "@/lib/types/projections";
import { showLoadError } from "@/lib/utils/loadError";
import { emptyProjectionForm, projectionCelNames, type ProjectionFormValues, projectionToForm } from "@/lib/utils/projections";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Edit, LoaderCircle, MoreHorizontal, Plus, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { OriginBadge } from "@/app/workspace/routing-rules/components/originBadge";
import { ProjectionSheet } from "./projectionSheet";

type SheetState = { editing?: string; origin?: string; initial: ProjectionFormValues } | null;

// ProjectionsView is Routing → Projections: scores and partitions computed
// from signals that routing rules read as `projections.<name>`.
export function ProjectionsView() {
	const { t } = useTranslation("models", { keyPrefix: "projections" });
	const { t: tc } = useTranslation("common");
	const canCreate = useRbac(RbacResource.RoutingRules, RbacOperation.Create);
	const canUpdate = useRbac(RbacResource.RoutingRules, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.RoutingRules, RbacOperation.Delete);
	const { data, isLoading, error, refetch } = useGetProjectionsQuery();
	const [updateProjection] = useUpdateProjectionMutation();
	const [deleteProjection, { isLoading: isDeleting }] = useDeleteProjectionMutation();
	const [sheet, setSheet] = useState<SheetState>(null);
	const [deleting, setDeleting] = useState<string | null>(null);
	const [deleteError, setDeleteError] = useState<string | null>(null);

	const projections = data?.projections ?? [];
	const openCreate = () => setSheet({ initial: emptyProjectionForm() });
	const openEdit = (projection: Projection) =>
		setSheet({ editing: projection.name, origin: projection.origin, initial: projectionToForm(projection) });
	useActionParam("create", openCreate, { isOpen: sheet !== null, enabled: canCreate });

	const toggleEnabled = async (projection: Projection, enabled: boolean) => {
		try {
			await updateProjection({ name: projection.name, data: { enabled } }).unwrap();
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const confirmDelete = async () => {
		if (!deleting) return;
		setDeleteError(null);
		try {
			await deleteProjection(deleting).unwrap();
			toast.success(t("deleted", { name: deleting }), { position: "top-right" });
			setDeleting(null);
		} catch (err) {
			// A 409 names the rules and projections that still read it.
			setDeleteError(getErrorMessage(err));
		}
	};

	if (showLoadError(error, data)) {
		return <LoadErrorView entity="projections" error={error} onRetry={() => void refetch()} testId="projections-load-error" />;
	}

	return (
		<div className="flex min-h-0 flex-col gap-4 overflow-y-auto" data-testid="projections-view">
			<PageTitle title={t("title")}>{t("subtitle")}</PageTitle>

			<div className="flex flex-wrap items-center justify-between gap-2">
				<p className="text-muted-foreground text-sm">{t("description")}</p>
				<Button size="sm" onClick={openCreate} disabled={!canCreate} data-testid="projections-create-button">
					<Plus className="size-3.5" />
					{t("newProjection")}
				</Button>
			</div>

			<div className="overflow-hidden rounded-sm border">
				<Table data-testid="projections-table">
					<TableHeader>
						<TableRow>
							<TableHead>{t("columns.name")}</TableHead>
							<TableHead>{t("columns.type")}</TableHead>
							<TableHead>{t("columns.cel")}</TableHead>
							<TableHead>{t("columns.enabled")}</TableHead>
							<TableHead className="w-12" />
						</TableRow>
					</TableHeader>
					<TableBody>
						{isLoading && (
							<TableRow>
								<TableCell colSpan={5} className="text-muted-foreground py-8 text-center text-sm">
									<LoaderCircle className="mx-auto size-4 animate-spin" />
								</TableCell>
							</TableRow>
						)}
						{!isLoading && projections.length === 0 && (
							<TableRow>
								<TableCell colSpan={5} className="py-10 text-center" data-testid="projections-empty">
									<p className="text-sm font-medium">{t("emptyTitle")}</p>
									<p className="text-muted-foreground mx-auto mt-1 max-w-md text-sm">{t("emptyDescription")}</p>
								</TableCell>
							</TableRow>
						)}
						{projections.map((projection) => (
							<TableRow
								key={projection.name}
								className="cursor-pointer"
								onClick={() => openEdit(projection)}
								data-testid={`projection-row-${projection.name}`}
							>
								<TableCell className="max-w-[24rem]">
									<div className="flex items-center gap-2">
										<span className="font-mono text-sm">{projection.name}</span>
										<OriginBadge origin={projection.origin} />
									</div>
									{projection.description && <div className="text-muted-foreground truncate text-xs">{projection.description}</div>}
								</TableCell>
								<TableCell>
									<Badge variant="secondary">{t(`types.${projection.type === "partition" ? "partition" : "score"}`)}</Badge>
								</TableCell>
								<TableCell className="max-w-[20rem]">
									<div className="flex flex-wrap gap-1">
										{projectionCelNames(projection).map((name) => (
											<code key={name} className="bg-muted rounded px-1 py-0.5 text-[11px]">
												{`projections.${name}`}
											</code>
										))}
									</div>
								</TableCell>
								<TableCell onClick={(event) => event.stopPropagation()}>
									<Switch
										checked={projection.enabled !== false}
										onCheckedChange={(checked) => void toggleEnabled(projection, checked)}
										disabled={!canUpdate}
										aria-label={t("columns.enabled")}
										data-testid={`projection-enabled-${projection.name}`}
									/>
								</TableCell>
								<TableCell onClick={(event) => event.stopPropagation()}>
									<DropdownMenu>
										<DropdownMenuTrigger asChild>
											<Button
												variant="ghost"
												size="icon"
												className="size-8"
												aria-label={t("actionsAria", { name: projection.name })}
												data-testid={`projection-actions-${projection.name}`}
											>
												<MoreHorizontal className="size-4" />
											</Button>
										</DropdownMenuTrigger>
										<DropdownMenuContent align="end">
											<DropdownMenuItem className="cursor-pointer" onClick={() => openEdit(projection)}>
												<Edit className="size-4" />
												{tc("edit")}
											</DropdownMenuItem>
											{canDelete && (
												<DropdownMenuItem
													variant="destructive"
													className="cursor-pointer"
													onClick={() => {
														setDeleteError(null);
														setDeleting(projection.name);
													}}
													data-testid={`projection-delete-${projection.name}`}
												>
													<Trash2 className="size-4" />
													{tc("delete")}
												</DropdownMenuItem>
											)}
										</DropdownMenuContent>
									</DropdownMenu>
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>

			{sheet && (
				<ProjectionSheet
					editing={sheet.editing}
					origin={sheet.origin}
					initial={sheet.initial}
					canSave={sheet.editing === undefined ? canCreate : canUpdate}
					onClose={() => setSheet(null)}
				/>
			)}

			<AlertDialog open={deleting !== null} onOpenChange={(open) => !open && !isDeleting && setDeleting(null)}>
				<AlertDialogContent>
					<AlertDialogHeader>
						<AlertDialogTitle>{t("deleteTitle", { name: deleting ?? "" })}</AlertDialogTitle>
						<AlertDialogDescription>{t("deleteDescription")}</AlertDialogDescription>
					</AlertDialogHeader>
					{deleteError && (
						<p className="text-destructive text-sm" role="alert" data-testid="projection-delete-error">
							{deleteError}
						</p>
					)}
					<AlertDialogFooter>
						<AlertDialogCancel disabled={isDeleting}>{tc("cancel")}</AlertDialogCancel>
						<Button
							variant="destructive"
							onClick={() => void confirmDelete()}
							disabled={isDeleting}
							data-testid="projection-delete-confirm"
						>
							{isDeleting && <LoaderCircle className="size-4 animate-spin" />}
							{tc("delete")}
						</Button>
					</AlertDialogFooter>
				</AlertDialogContent>
			</AlertDialog>
		</div>
	);
}
