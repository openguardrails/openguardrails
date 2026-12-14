import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import { SystemOneOnboardingCard } from "@/components/systemOneOnboardingCard";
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
import {
	DropdownMenu,
	DropdownMenuContent,
	DropdownMenuItem,
	DropdownMenuLabel,
	DropdownMenuSeparator,
	DropdownMenuTrigger,
} from "@/components/ui/dropdownMenu";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useActionParam } from "@/hooks/useActionParam";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { getErrorMessage } from "@/lib/store";
import {
	useCreateSignalMutation,
	useDeleteSignalMutation,
	useGetSignalPresetsQuery,
	useGetSignalsQuery,
	useUpdateSignalMutation,
} from "@/lib/store/apis/signalsApi";
import { DEFAULT_SYSTEM_ONE_MODEL, type Signal } from "@/lib/types/signals";
import { showLoadError } from "@/lib/utils/loadError";
import { emptySignalForm, signalCelExample, type SignalFormValues, signalToForm } from "@/lib/utils/signals";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Copy, Edit, LoaderCircle, MoreHorizontal, Plus, Sparkles, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { SignalSheet } from "./signalSheet";
import { SignalsCelHelp } from "./signalsCelHelp";

type SheetState = { editing?: string; initial: SignalFormValues } | null;

// SignalsView is Routing → Signals: the named System-1 questions routing rules
// read as `signals.<name>`, the presets that start one, and how rules use them.
export function SignalsView() {
	const { t } = useTranslation("models", { keyPrefix: "signals" });
	const { t: tc } = useTranslation("common");
	const canCreate = useRbac(RbacResource.RoutingRules, RbacOperation.Create);
	const canUpdate = useRbac(RbacResource.RoutingRules, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.RoutingRules, RbacOperation.Delete);
	const { data, isLoading, error, refetch } = useGetSignalsQuery();
	const { data: presets = [] } = useGetSignalPresetsQuery();
	const [createSignal, { isLoading: isCreatingPreset }] = useCreateSignalMutation();
	const [updateSignal] = useUpdateSignalMutation();
	const [deleteSignal, { isLoading: isDeleting }] = useDeleteSignalMutation();
	const [sheet, setSheet] = useState<SheetState>(null);
	const [deleting, setDeleting] = useState<string | null>(null);
	const [deleteError, setDeleteError] = useState<string | null>(null);
	const { copy } = useCopyToClipboard();

	const signals = data?.signals ?? [];
	const systemOneModel = data?.system_one?.default_model || DEFAULT_SYSTEM_ONE_MODEL;
	const openCreate = () => setSheet({ initial: emptySignalForm() });
	useActionParam("create", openCreate, { isOpen: sheet !== null, enabled: canCreate });

	const createFromPreset = async (presetId: string) => {
		try {
			const created = await createSignal({ preset: presetId }).unwrap();
			toast.success(t("created", { name: created.name }), { position: "top-right" });
			setSheet({ editing: created.name, initial: signalToForm(created) });
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const toggleEnabled = async (signal: Signal, enabled: boolean) => {
		try {
			await updateSignal({ name: signal.name, data: { enabled } }).unwrap();
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const confirmDelete = async () => {
		if (!deleting) return;
		setDeleteError(null);
		try {
			await deleteSignal(deleting).unwrap();
			toast.success(t("deleted", { name: deleting }), { position: "top-right" });
			setDeleting(null);
		} catch (err) {
			// A 409 names the rules and routers that still read the signal.
			setDeleteError(getErrorMessage(err));
		}
	};

	if (showLoadError(error, data)) {
		return <LoadErrorView entity="signals" error={error} onRetry={() => void refetch()} testId="signals-load-error" />;
	}

	const presetMenu = (
		<DropdownMenu>
			<DropdownMenuTrigger asChild>
				<Button
					variant="outline"
					size="sm"
					disabled={!canCreate || isCreatingPreset || presets.length === 0}
					data-testid="signals-preset-menu"
				>
					{isCreatingPreset ? <LoaderCircle className="size-3.5 animate-spin" /> : <Sparkles className="size-3.5" />}
					{t("fromPreset")}
				</Button>
			</DropdownMenuTrigger>
			<DropdownMenuContent align="end" className="max-w-sm">
				<DropdownMenuLabel>{t("presetsLabel")}</DropdownMenuLabel>
				<DropdownMenuSeparator />
				{presets.map((preset) => {
					const exists = signals.some((signal) => signal.name === preset.signal.name);
					return (
						<DropdownMenuItem
							key={preset.id}
							disabled={exists}
							onClick={() => void createFromPreset(preset.id)}
							className="flex cursor-pointer flex-col items-start gap-0.5"
							data-testid={`signals-preset-${preset.id}`}
						>
							<span className="font-mono text-sm">{preset.id}</span>
							<span className="text-muted-foreground text-xs">{exists ? t("presetExists") : preset.description}</span>
							{preset.upstream && (
								<span className="text-muted-foreground text-[11px] italic" data-testid={`signals-preset-upstream-${preset.id}`}>
									{t("presetUpstream", { preset: preset.upstream.preset })}
								</span>
							)}
						</DropdownMenuItem>
					);
				})}
			</DropdownMenuContent>
		</DropdownMenu>
	);

	return (
		<div className="flex min-h-0 flex-col gap-4 overflow-y-auto" data-testid="signals-view">
			<PageTitle title={t("title")}>{t("subtitle")}</PageTitle>
			<SystemOneOnboardingCard />

			<div className="grid min-h-0 gap-4 lg:grid-cols-[minmax(0,1fr)_22rem]">
				<div className="min-w-0 space-y-3">
					<div className="flex flex-wrap items-center justify-between gap-2">
						<p className="text-muted-foreground text-sm">{t("description")}</p>
						<div className="flex items-center gap-2">
							{presetMenu}
							<Button size="sm" onClick={openCreate} disabled={!canCreate} data-testid="signals-create-button">
								<Plus className="size-3.5" />
								{t("newSignal")}
							</Button>
						</div>
					</div>

					<div className="overflow-hidden rounded-sm border">
						<Table data-testid="signals-table">
							<TableHeader>
								<TableRow>
									<TableHead>{t("columns.name")}</TableHead>
									<TableHead>{t("columns.type")}</TableHead>
									<TableHead>{t("columns.model")}</TableHead>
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
								{!isLoading && signals.length === 0 && (
									<TableRow>
										<TableCell colSpan={5} className="py-10 text-center" data-testid="signals-empty">
											<p className="text-sm font-medium">{t("emptyTitle")}</p>
											<p className="text-muted-foreground mx-auto mt-1 max-w-md text-sm">{t("emptyDescription")}</p>
										</TableCell>
									</TableRow>
								)}
								{signals.map((signal) => (
									<TableRow
										key={signal.name}
										className="cursor-pointer"
										onClick={() => setSheet({ editing: signal.name, initial: signalToForm(signal) })}
										data-testid={`signal-row-${signal.name}`}
									>
										<TableCell className="max-w-[24rem]">
											<div className="font-mono text-sm">{signal.name}</div>
											{signal.description && <div className="text-muted-foreground truncate text-xs">{signal.description}</div>}
										</TableCell>
										<TableCell>
											<Badge variant="secondary">{t(`types.${signal.question.type}`)}</Badge>
										</TableCell>
										<TableCell className="text-sm">
											{signal.model ? (
												<span className="font-mono text-xs">{signal.model}</span>
											) : (
												<span className="text-muted-foreground" title={systemOneModel}>
													{t("systemOneModel")}
												</span>
											)}
										</TableCell>
										<TableCell onClick={(event) => event.stopPropagation()}>
											<Switch
												checked={signal.enabled !== false}
												onCheckedChange={(checked) => void toggleEnabled(signal, checked)}
												disabled={!canUpdate}
												aria-label={t("columns.enabled")}
												data-testid={`signal-enabled-${signal.name}`}
											/>
										</TableCell>
										<TableCell onClick={(event) => event.stopPropagation()}>
											<DropdownMenu>
												<DropdownMenuTrigger asChild>
													<Button
														variant="ghost"
														size="icon"
														className="size-8"
														aria-label={t("actionsAria", { name: signal.name })}
														data-testid={`signal-actions-${signal.name}`}
													>
														<MoreHorizontal className="size-4" />
													</Button>
												</DropdownMenuTrigger>
												<DropdownMenuContent align="end">
													<DropdownMenuItem
														className="cursor-pointer"
														onClick={() => setSheet({ editing: signal.name, initial: signalToForm(signal) })}
													>
														<Edit className="size-4" />
														{tc("edit")}
													</DropdownMenuItem>
													<DropdownMenuItem className="cursor-pointer" onClick={() => void copy(signalCelExample(signal))}>
														<Copy className="size-4" />
														{t("copyExample")}
													</DropdownMenuItem>
													{canDelete && (
														<DropdownMenuItem
															variant="destructive"
															className="cursor-pointer"
															onClick={() => {
																setDeleteError(null);
																setDeleting(signal.name);
															}}
															data-testid={`signal-delete-${signal.name}`}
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
				</div>

				<SignalsCelHelp signals={signals} />
			</div>

			{sheet && (
				<SignalSheet
					editing={sheet.editing}
					initial={sheet.initial}
					systemOneModel={systemOneModel}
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
						<p className="text-destructive text-sm" role="alert" data-testid="signal-delete-error">
							{deleteError}
						</p>
					)}
					<AlertDialogFooter>
						<AlertDialogCancel disabled={isDeleting}>{tc("cancel")}</AlertDialogCancel>
						<Button variant="destructive" onClick={() => void confirmDelete()} disabled={isDeleting} data-testid="signal-delete-confirm">
							{isDeleting && <LoaderCircle className="size-4 animate-spin" />}
							{tc("delete")}
						</Button>
					</AlertDialogFooter>
				</AlertDialogContent>
			</AlertDialog>
		</div>
	);
}
