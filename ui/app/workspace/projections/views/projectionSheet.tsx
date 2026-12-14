import { OriginNote } from "@/app/workspace/routing-rules/components/originBadge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useCreateProjectionMutation, useUpdateProjectionMutation } from "@/lib/store/apis/projectionsApi";
import { PROJECTION_METHODS, PROJECTION_SEMANTICS, PROJECTION_TYPES, type ProjectionType } from "@/lib/types/projections";
import {
	formToProjection,
	type ProjectionFormErrors,
	type ProjectionFormValues,
	projectionUpdateBody,
	validateProjectionForm,
} from "@/lib/utils/projections";
import { LoaderCircle } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

interface ProjectionSheetProps {
	// The projection's name when editing; absent when creating.
	editing?: string;
	origin?: string;
	initial: ProjectionFormValues;
	canSave: boolean;
	onClose: () => void;
}

// ProjectionSheet creates or edits one projection. A score sums weighted
// inputs and emits bands; a partition picks one member of a set of signal
// answers. Inputs, bands and members are edited as JSON. Mount it only while
// open, so each opening starts from `initial`.
export function ProjectionSheet({ editing, origin, initial, canSave, onClose }: ProjectionSheetProps) {
	const { t } = useTranslation("models", { keyPrefix: "projections" });
	const { t: tc } = useTranslation("common");
	const [form, setForm] = useState<ProjectionFormValues>(initial);
	const [errors, setErrors] = useState<ProjectionFormErrors>({});
	const [submitted, setSubmitted] = useState(false);
	const [submitError, setSubmitError] = useState<string | null>(null);
	const [createProjection, { isLoading: isCreating }] = useCreateProjectionMutation();
	const [updateProjection, { isLoading: isUpdating }] = useUpdateProjectionMutation();
	const isSaving = isCreating || isUpdating;
	const isNew = editing === undefined;

	const update = (changes: Partial<ProjectionFormValues>) => {
		const next = { ...form, ...changes };
		setForm(next);
		if (submitted) setErrors(validateProjectionForm(next, { isNew }));
	};

	const fieldError = (field: keyof ProjectionFormValues) => {
		const error = errors[field];
		return error ? (
			<p className="text-destructive text-xs" data-testid={`projection-error-${field}`}>
				{t(`errors.${error.key}`, error.values)}
			</p>
		) : null;
	};

	const save = async () => {
		setSubmitted(true);
		setSubmitError(null);
		const checked = validateProjectionForm(form, { isNew });
		setErrors(checked);
		if (Object.keys(checked).length > 0) return;
		const projection = formToProjection(form);
		try {
			if (isNew) {
				await createProjection(projection).unwrap();
				toast.success(t("created", { name: projection.name }), { position: "top-right" });
			} else {
				await updateProjection({ name: editing, data: projectionUpdateBody(projection) }).unwrap();
				toast.success(t("updated", { name: editing }), { position: "top-right" });
			}
			onClose();
		} catch (err) {
			// 409: a duplicate name, a band another projection publishes, or a cycle.
			setSubmitError(getErrorMessage(err));
		}
	};

	const jsonField = (field: "inputs" | "bands" | "members", rows: number) => (
		<div className="space-y-1.5">
			<Label htmlFor={`projection-${field}`}>{t(`form.${field}`)}</Label>
			<p className="text-muted-foreground text-xs">{t(`form.${field}Help`)}</p>
			<Textarea
				id={`projection-${field}`}
				className="font-mono text-xs"
				value={form[field]}
				onChange={(event) => update({ [field]: event.target.value })}
				rows={rows}
				spellCheck={false}
				data-testid={`projection-${field}-input`}
			/>
			{fieldError(field)}
		</div>
	);

	return (
		<Sheet open onOpenChange={(open) => !open && !isSaving && onClose()}>
			<SheetContent className="flex w-full min-w-1/2 flex-col gap-4 overflow-x-hidden p-0 pt-4" data-testid="projection-sheet">
				<SheetHeader className="flex flex-col items-start py-4" headerClassName="mb-0 sticky -top-4 bg-card z-10 px-4 md:px-8">
					<SheetTitle>{isNew ? t("createTitle") : t("editTitle", { name: editing })}</SheetTitle>
					<SheetDescription>{t("sheetDescription")}</SheetDescription>
				</SheetHeader>

				<form
					className="flex grow flex-col"
					noValidate
					onSubmit={(event) => {
						event.preventDefault();
						void save();
					}}
				>
					<fieldset disabled={isSaving || !canSave} className="m-0 flex min-w-0 grow flex-col gap-5 border-0 px-4 pt-0 pb-6 md:px-8">
						<OriginNote origin={origin} />
						<div className="grid gap-4 md:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="projection-name">{t("form.name")}</Label>
								<Input
									id="projection-name"
									className="font-mono"
									value={form.name}
									onChange={(event) => update({ name: event.target.value })}
									disabled={!isNew}
									placeholder="effort" // i18n-ignore (identifier example)
									data-testid="projection-name-input"
								/>
								<p className="text-muted-foreground text-xs">{isNew ? t("form.nameHelp") : t("form.nameImmutable")}</p>
								{fieldError("name")}
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="projection-type">{t("form.type")}</Label>
								<Select value={form.type} onValueChange={(value) => update({ type: value as ProjectionType })}>
									<SelectTrigger id="projection-type" className="w-full" data-testid="projection-type-select">
										<SelectValue />
									</SelectTrigger>
									<SelectContent>
										{PROJECTION_TYPES.map((type) => (
											<SelectItem key={type} value={type}>
												{t(`types.${type}`)}
											</SelectItem>
										))}
									</SelectContent>
								</Select>
								<p className="text-muted-foreground text-xs">{t(`types.${form.type}Help`)}</p>
							</div>
						</div>

						<div className="space-y-1.5">
							<Label htmlFor="projection-description">{t("form.description")}</Label>
							<Input
								id="projection-description"
								value={form.description}
								onChange={(event) => update({ description: event.target.value })}
								placeholder={t("form.descriptionPlaceholder")}
								data-testid="projection-description-input"
							/>
							{fieldError("description")}
						</div>

						{form.type === "score" ? (
							<>
								{jsonField("inputs", 8)}
								{jsonField("bands", 8)}
								<div className="grid gap-4 md:grid-cols-2">
									<div className="space-y-1.5">
										<Label htmlFor="projection-method">{t("form.method")}</Label>
										<Select value={form.method} onValueChange={(value) => update({ method: value as ProjectionFormValues["method"] })}>
											<SelectTrigger id="projection-method" className="w-full" data-testid="projection-method-select">
												<SelectValue />
											</SelectTrigger>
											<SelectContent>
												{PROJECTION_METHODS.map((method) => (
													<SelectItem key={method} value={method}>
														{t(`methods.${method}`)}
													</SelectItem>
												))}
											</SelectContent>
										</Select>
										<p className="text-muted-foreground text-xs">{t(`methods.${form.method}Help`)}</p>
									</div>
									<div className="space-y-1.5">
										<Label htmlFor="projection-slope">{t("form.slope")}</Label>
										<Input
											id="projection-slope"
											type="number"
											step="any"
											value={form.slope}
											onChange={(event) => update({ slope: event.target.value })}
											data-testid="projection-slope-input"
										/>
										<p className="text-muted-foreground text-xs">{t("form.slopeHelp")}</p>
										{fieldError("slope")}
									</div>
								</div>
							</>
						) : (
							<>
								{jsonField("members", 8)}
								<div className="grid gap-4 md:grid-cols-3">
									<div className="space-y-1.5">
										<Label htmlFor="projection-semantics">{t("form.semantics")}</Label>
										<Select
											value={form.semantics}
											onValueChange={(value) => update({ semantics: value as ProjectionFormValues["semantics"] })}
										>
											<SelectTrigger id="projection-semantics" className="w-full" data-testid="projection-semantics-select">
												<SelectValue />
											</SelectTrigger>
											<SelectContent>
												{PROJECTION_SEMANTICS.map((semantics) => (
													<SelectItem key={semantics} value={semantics}>
														{t(`semantics.${semantics}`)}
													</SelectItem>
												))}
											</SelectContent>
										</Select>
									</div>
									<div className="space-y-1.5">
										<Label htmlFor="projection-temperature">{t("form.temperature")}</Label>
										<Input
											id="projection-temperature"
											type="number"
											step="any"
											value={form.temperature}
											onChange={(event) => update({ temperature: event.target.value })}
											data-testid="projection-temperature-input"
										/>
										{fieldError("temperature")}
									</div>
									<div className="space-y-1.5">
										<Label htmlFor="projection-default">{t("form.default")}</Label>
										<Input
											id="projection-default"
											className="font-mono"
											value={form.default}
											onChange={(event) => update({ default: event.target.value })}
											data-testid="projection-default-input"
										/>
									</div>
								</div>
								<p className="text-muted-foreground text-xs">{t(`semantics.${form.semantics}Help`)}</p>
							</>
						)}

						<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
							<div className="space-y-0.5">
								<Label htmlFor="projection-enabled">{t("form.enabled")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.enabledHelp")}</p>
							</div>
							<Switch
								id="projection-enabled"
								checked={form.enabled}
								onCheckedChange={(checked) => update({ enabled: checked })}
								data-testid="projection-enabled-switch"
							/>
						</div>
					</fieldset>

					<div className="bg-card sticky bottom-0 flex flex-wrap items-center justify-end gap-2 border-t px-4 py-3 md:px-8">
						{submitError && (
							<p className="text-destructive mr-auto text-sm" role="alert" data-testid="projection-sheet-error">
								{submitError}
							</p>
						)}
						{!submitError && Object.keys(errors).length > 0 && (
							<p className="text-destructive mr-auto text-sm" role="alert">
								{t("form.fixErrors")}
							</p>
						)}
						<Button type="button" variant="outline" onClick={onClose} disabled={isSaving} data-testid="projection-sheet-cancel">
							{tc("cancel")}
						</Button>
						<Button type="submit" disabled={isSaving || !canSave} data-testid="projection-sheet-save">
							{isSaving && <LoaderCircle className="size-4 animate-spin" />}
							{isNew ? t("form.create") : tc("save")}
						</Button>
					</div>
				</form>
			</SheetContent>
		</Sheet>
	);
}
