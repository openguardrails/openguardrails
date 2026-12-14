import { SystemOneModelPicker } from "@/components/systemOneModelPicker";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Separator } from "@/components/ui/separator";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useCreateSignalMutation, useUpdateSignalMutation } from "@/lib/store/apis/signalsApi";
import {
	SIGNAL_MAX_CHOICES,
	SIGNAL_MAX_LEVELS,
	SIGNAL_MAX_TIMEOUT_MS,
	SIGNAL_MAX_TURNS,
	SIGNAL_MIN_CHOICES,
	SIGNAL_MIN_LEVELS,
	SIGNAL_MIN_TIMEOUT_MS,
	SIGNAL_MIN_TURNS,
	SIGNAL_QUESTION_TYPES,
	SIGNAL_SESSION_MODES,
	type SignalQuestionType,
	type SignalSessionMode,
} from "@/lib/types/signals";
import {
	formToSignal,
	type SignalFormErrors,
	type SignalFormValues,
	signalUpdateBody,
	validateSignalForm,
	withQuestionType,
} from "@/lib/utils/signals";
import { LoaderCircle, Plus, Trash2 } from "lucide-react";
import { useCallback, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { SignalTestBox } from "./signalTestBox";

interface SignalSheetProps {
	// The signal's name when editing; absent when creating.
	editing?: string;
	initial: SignalFormValues;
	// The System-1 model a signal without a model asks.
	systemOneModel: string;
	canSave: boolean;
	onClose: () => void;
}

const numberValue = (value: number) => (Number.isFinite(value) ? value : "");
const toNumber = (raw: string) => (raw.trim() === "" ? Number.NaN : Number(raw));

// SignalSheet creates or edits one signal: the question, how sure an answer
// must be, what the model sees, and which model asks it. The test box asks the
// unsaved draft, so a question can be tuned before any rule reads it. Mount it
// only while open, so each opening starts from `initial`.
export function SignalSheet({ editing, initial, systemOneModel, canSave, onClose }: SignalSheetProps) {
	const { t } = useTranslation("models", { keyPrefix: "signals" });
	const { t: tc } = useTranslation("common");
	const [form, setForm] = useState<SignalFormValues>(initial);
	const [errors, setErrors] = useState<SignalFormErrors>({});
	const [submitted, setSubmitted] = useState(false);
	const [submitError, setSubmitError] = useState<string | null>(null);
	const [createSignal, { isLoading: isCreating }] = useCreateSignalMutation();
	const [updateSignal, { isLoading: isUpdating }] = useUpdateSignalMutation();
	const isSaving = isCreating || isUpdating;
	const isNew = editing === undefined;

	const apply = (next: SignalFormValues) => {
		setForm(next);
		if (submitted) setErrors(validateSignalForm(next, { isNew }));
	};
	const update = (changes: Partial<SignalFormValues>) => apply({ ...form, ...changes });
	const isSet = form.type === "set";
	const maxChoices = SIGNAL_MAX_CHOICES;

	const errorText = (path: string) => {
		const error = errors[path];
		return error ? t(`errors.${error.key}`, error.values) : null;
	};
	const fieldError = (path: string) => {
		const text = errorText(path);
		return text ? (
			<p className="text-destructive text-xs" data-testid={`signal-error-${path.replace(/\./g, "-")}`}>
				{text}
			</p>
		) : null;
	};

	const getDraft = useCallback(() => {
		const draftErrors = validateSignalForm(form, { isNew: false });
		if (Object.keys(draftErrors).length > 0) {
			setErrors(draftErrors);
			return null;
		}
		const signal = formToSignal(form);
		// The test endpoint needs a name; an untitled draft is asked as "draft".
		return { ...signal, name: signal.name || "draft" };
	}, [form]);

	const save = async () => {
		setSubmitted(true);
		setSubmitError(null);
		const checked = validateSignalForm(form, { isNew });
		setErrors(checked);
		if (Object.keys(checked).length > 0) return;
		const signal = formToSignal(form);
		try {
			if (isNew) {
				await createSignal(signal).unwrap();
				toast.success(t("created", { name: signal.name }), { position: "top-right" });
			} else {
				await updateSignal({ name: editing, data: signalUpdateBody(signal) }).unwrap();
				toast.success(t("updated", { name: editing }), { position: "top-right" });
			}
			onClose();
		} catch (err) {
			setSubmitError(getErrorMessage(err));
		}
	};

	const setChoice = (index: number, changes: Partial<SignalFormValues["choices"][number]>) =>
		update({ choices: form.choices.map((choice, i) => (i === index ? { ...choice, ...changes } : choice)) });
	const setLevel = (index: number, changes: Partial<SignalFormValues["levels"][number]>) =>
		update({ levels: form.levels.map((level, i) => (i === index ? { ...level, ...changes } : level)) });

	return (
		<Sheet open onOpenChange={(open) => !open && !isSaving && onClose()}>
			<SheetContent className="flex w-full min-w-1/2 flex-col gap-4 overflow-x-hidden p-0 pt-4" data-testid="signal-sheet">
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
						<div className="grid gap-4 md:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="signal-name">{t("form.name")}</Label>
								<Input
									id="signal-name"
									className="font-mono"
									value={form.name}
									onChange={(event) => update({ name: event.target.value })}
									disabled={!isNew}
									placeholder="request_kind" // i18n-ignore (identifier example)
									data-testid="signal-name-input"
								/>
								<p className="text-muted-foreground text-xs">{isNew ? t("form.nameHelp") : t("form.nameImmutable")}</p>
								{fieldError("name")}
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="signal-type">{t("form.type")}</Label>
								<Select value={form.type} onValueChange={(value) => apply(withQuestionType(form, value as SignalQuestionType))}>
									<SelectTrigger id="signal-type" className="w-full" data-testid="signal-type-select">
										<SelectValue />
									</SelectTrigger>
									<SelectContent>
										{SIGNAL_QUESTION_TYPES.map((type) => (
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
							<Label htmlFor="signal-description">{t("form.description")}</Label>
							<Input
								id="signal-description"
								value={form.description}
								onChange={(event) => update({ description: event.target.value })}
								placeholder={t("form.descriptionPlaceholder")}
								data-testid="signal-description-input"
							/>
						</div>

						<div className="space-y-1.5">
							<Label htmlFor="signal-instructions">{t("form.instructions")}</Label>
							<Textarea
								id="signal-instructions"
								value={form.instructions}
								onChange={(event) => update({ instructions: event.target.value })}
								placeholder={t("form.instructionsPlaceholder")}
								rows={3}
								data-testid="signal-instructions-input"
							/>
							{fieldError("instructions")}
						</div>

						{(form.type === "choice" || isSet) && (
							<div className="space-y-2" data-testid="signal-choices">
								<Label>{isSet ? t("form.labels") : t("form.choices")}</Label>
								<p className="text-muted-foreground text-xs">
									{isSet
										? t("form.labelsHelp", { min: SIGNAL_MIN_CHOICES, max: SIGNAL_MAX_CHOICES })
										: t("form.choicesHelp", { min: SIGNAL_MIN_CHOICES, max: SIGNAL_MAX_CHOICES })}
								</p>
								{form.choices.map((choice, index) => (
									<div key={index} className="space-y-1">
										<div className="flex items-start gap-2">
											<Input
												className="w-40 shrink-0 font-mono"
												value={choice.key}
												onChange={(event) => setChoice(index, { key: event.target.value })}
												placeholder={t("form.choiceKey")}
												aria-label={t("form.choiceKey")}
												data-testid={`signal-choice-${index}-key`}
											/>
											<Input
												value={choice.description}
												onChange={(event) => setChoice(index, { description: event.target.value })}
												placeholder={t("form.choiceDescription")}
												aria-label={t("form.choiceDescription")}
												data-testid={`signal-choice-${index}-description`}
											/>
											<Button
												type="button"
												variant="ghost"
												size="icon"
												aria-label={t("form.remove")}
												disabled={form.choices.length <= SIGNAL_MIN_CHOICES}
												onClick={() => update({ choices: form.choices.filter((_, i) => i !== index) })}
											>
												<Trash2 className="size-4" />
											</Button>
										</div>
										{fieldError(`choices.${index}.key`)}
									</div>
								))}
								{fieldError("choices")}
								<Button
									type="button"
									variant="outline"
									size="sm"
									disabled={form.choices.length >= maxChoices}
									onClick={() => update({ choices: [...form.choices, { key: "", description: "" }] })}
									data-testid="signal-add-choice"
								>
									<Plus className="size-3.5" />
									{isSet ? t("form.addLabel") : t("form.addChoice")}
								</Button>
							</div>
						)}

						{isSet && (
							<div className="grid gap-4 md:grid-cols-2" data-testid="signal-set-options">
								<div className="space-y-1.5">
									<Label htmlFor="signal-set-threshold">{t("form.threshold")}</Label>
									<Input
										id="signal-set-threshold"
										type="number"
										min={0}
										max={1}
										step={0.05}
										className="w-32"
										value={numberValue(form.threshold)}
										onChange={(event) => update({ threshold: toNumber(event.target.value) })}
										data-testid="signal-set-threshold-input"
									/>
									<p className="text-muted-foreground text-xs">{t("form.setThresholdHelp")}</p>
									{fieldError("threshold")}
								</div>
								<div className="space-y-1.5">
									<Label htmlFor="signal-max-selected">{t("form.maxSelected")}</Label>
									<Input
										id="signal-max-selected"
										type="number"
										min={1}
										max={form.choices.length}
										step={1}
										className="w-32"
										value={numberValue(form.max_selected)}
										onChange={(event) => update({ max_selected: toNumber(event.target.value) })}
										placeholder={t("form.optional")}
										data-testid="signal-max-selected-input"
									/>
									<p className="text-muted-foreground text-xs">{t("form.maxSelectedHelp")}</p>
									{fieldError("max_selected")}
								</div>
							</div>
						)}

						{form.type === "predicate" && (
							<div className="space-y-3" data-testid="signal-criteria">
								<div className="grid gap-4 md:grid-cols-2">
									<div className="space-y-1.5">
										<Label htmlFor="signal-criteria-true">{t("form.criteriaTrue")}</Label>
										<Textarea
											id="signal-criteria-true"
											rows={2}
											value={form.criteriaTrue}
											onChange={(event) => update({ criteriaTrue: event.target.value })}
											placeholder={t("form.optional")}
										/>
									</div>
									<div className="space-y-1.5">
										<Label htmlFor="signal-criteria-false">{t("form.criteriaFalse")}</Label>
										<Textarea
											id="signal-criteria-false"
											rows={2}
											value={form.criteriaFalse}
											onChange={(event) => update({ criteriaFalse: event.target.value })}
											placeholder={t("form.optional")}
										/>
									</div>
								</div>
								<div className="space-y-1.5">
									<Label htmlFor="signal-threshold">{t("form.threshold")}</Label>
									<Input
										id="signal-threshold"
										type="number"
										min={0}
										max={1}
										step={0.05}
										className="w-32"
										value={numberValue(form.threshold)}
										onChange={(event) => update({ threshold: toNumber(event.target.value) })}
										data-testid="signal-threshold-input"
									/>
									<p className="text-muted-foreground text-xs">{t("form.thresholdHelp")}</p>
									{fieldError("threshold")}
								</div>
							</div>
						)}

						{form.type === "score" && (
							<div className="space-y-2" data-testid="signal-levels">
								<Label>{t("form.levels")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.levelsHelp", { min: SIGNAL_MIN_LEVELS, max: SIGNAL_MAX_LEVELS })}</p>
								{form.levels.map((level, index) => (
									<div key={index} className="space-y-1">
										<div className="flex items-start gap-2">
											<span className="text-muted-foreground w-6 shrink-0 pt-2 text-right font-mono text-xs">{index}</span>
											<Input
												className="w-40 shrink-0"
												value={level.label}
												onChange={(event) => setLevel(index, { label: event.target.value })}
												placeholder={t("form.levelLabel")}
												aria-label={t("form.levelLabel")}
												data-testid={`signal-level-${index}-label`}
											/>
											<Input
												value={level.description}
												onChange={(event) => setLevel(index, { description: event.target.value })}
												placeholder={t("form.levelDescription")}
												aria-label={t("form.levelDescription")}
											/>
											<Button
												type="button"
												variant="ghost"
												size="icon"
												aria-label={t("form.remove")}
												disabled={form.levels.length <= SIGNAL_MIN_LEVELS}
												onClick={() => update({ levels: form.levels.filter((_, i) => i !== index) })}
											>
												<Trash2 className="size-4" />
											</Button>
										</div>
										{fieldError(`levels.${index}.label`)}
									</div>
								))}
								{fieldError("levels")}
								<Button
									type="button"
									variant="outline"
									size="sm"
									disabled={form.levels.length >= SIGNAL_MAX_LEVELS}
									onClick={() => update({ levels: [...form.levels, { label: "", description: "" }] })}
								>
									<Plus className="size-3.5" />
									{t("form.addLevel")}
								</Button>
							</div>
						)}

						<Separator />

						<div className="grid gap-4 md:grid-cols-3">
							<div className="space-y-1.5">
								<Label htmlFor="signal-min-confidence">{t("form.minConfidence")}</Label>
								<Input
									id="signal-min-confidence"
									type="number"
									min={0}
									max={1}
									step={0.05}
									value={numberValue(form.min_confidence)}
									onChange={(event) => update({ min_confidence: toNumber(event.target.value) })}
									data-testid="signal-min-confidence-input"
								/>
								<p className="text-muted-foreground text-xs">{t("form.minConfidenceHelp")}</p>
								{fieldError("min_confidence")}
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="signal-turns">{t("form.turns")}</Label>
								<Input
									id="signal-turns"
									type="number"
									min={SIGNAL_MIN_TURNS}
									max={SIGNAL_MAX_TURNS}
									step={1}
									value={numberValue(form.turns)}
									onChange={(event) => update({ turns: toNumber(event.target.value) })}
									data-testid="signal-turns-input"
								/>
								<p className="text-muted-foreground text-xs">{t("form.turnsHelp")}</p>
								{fieldError("turns")}
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="signal-timeout">{t("form.timeout")}</Label>
								<Input
									id="signal-timeout"
									type="number"
									min={SIGNAL_MIN_TIMEOUT_MS}
									max={SIGNAL_MAX_TIMEOUT_MS}
									step={100}
									value={numberValue(form.timeout_ms)}
									onChange={(event) => update({ timeout_ms: toNumber(event.target.value) })}
									data-testid="signal-timeout-input"
								/>
								<p className="text-muted-foreground text-xs">{t("form.timeoutHelp")}</p>
								{fieldError("timeout_ms")}
							</div>
						</div>

						<div className="space-y-1.5">
							<Label htmlFor="signal-session">{t("form.session")}</Label>
							<Select value={form.session} onValueChange={(value) => update({ session: value as SignalSessionMode | "auto" })}>
								<SelectTrigger id="signal-session" className="w-full" data-testid="signal-session-select">
									<SelectValue />
								</SelectTrigger>
								<SelectContent>
									<SelectItem value="auto">{t("form.sessionModes.auto")}</SelectItem>
									{SIGNAL_SESSION_MODES.map((mode) => (
										<SelectItem key={mode} value={mode}>
											{t(`form.sessionModes.${mode}`)}
										</SelectItem>
									))}
								</SelectContent>
							</Select>
							<p className="text-muted-foreground text-xs">{t("form.sessionHelp")}</p>
						</div>

						<div className="space-y-1.5">
							<Label htmlFor="signal-stage">{t("form.stage")}</Label>
							<Select value={form.stage} onValueChange={(value) => update({ stage: value as SignalFormValues["stage"] })}>
								<SelectTrigger id="signal-stage" className="w-full" data-testid="signal-stage-select">
									<SelectValue />
								</SelectTrigger>
								<SelectContent>
									<SelectItem value="request">{t("form.stages.request")}</SelectItem>
									<SelectItem value="response">{t("form.stages.response")}</SelectItem>
								</SelectContent>
							</Select>
							<p className="text-muted-foreground text-xs">{t("form.stageHelp")}</p>
						</div>

						{form.stage === "response" && (
							<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
								<div className="space-y-0.5">
									<Label htmlFor="signal-always-ask">{t("form.alwaysAsk")}</Label>
									<p className="text-muted-foreground text-xs">{t("form.alwaysAskHelp")}</p>
								</div>
								<Switch
									id="signal-always-ask"
									checked={form.always_ask}
									onCheckedChange={(checked) => update({ always_ask: checked })}
									data-testid="signal-always-ask"
								/>
							</div>
						)}

						<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
							<div className="space-y-0.5">
								<Label htmlFor="signal-include-system">{t("form.includeSystem")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.includeSystemHelp")}</p>
							</div>
							<Switch
								id="signal-include-system"
								checked={form.include_system}
								onCheckedChange={(checked) => update({ include_system: checked })}
							/>
						</div>

						<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
							<div className="space-y-0.5">
								<Label htmlFor="signal-media">{t("form.media")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.mediaHelp")}</p>
							</div>
							<Switch
								id="signal-media"
								disabled={form.stage === "response"}
								checked={form.media}
								onCheckedChange={(checked) => update({ media: checked })}
								data-testid="signal-media"
							/>
						</div>

						<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
							<div className="space-y-0.5">
								<Label htmlFor="signal-scan">{t("form.scan")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.scanHelp")}</p>
							</div>
							<Switch
								id="signal-scan"
								disabled={form.stage === "response"}
								checked={form.scan}
								onCheckedChange={(checked) => update({ scan: checked })}
								data-testid="signal-scan"
							/>
						</div>

						<div className="space-y-3 rounded-sm border p-4">
							<div className="flex items-center justify-between gap-4">
								<div className="space-y-0.5">
									<Label htmlFor="signal-use-system-one">{t("form.useSystemOne")}</Label>
									<p className="text-muted-foreground text-xs">{t("form.useSystemOneHelp", { model: systemOneModel })}</p>
								</div>
								<Switch
									id="signal-use-system-one"
									checked={form.useSystemOne}
									onCheckedChange={(checked) => update({ useSystemOne: checked })}
									data-testid="signal-use-system-one-switch"
								/>
							</div>
							{!form.useSystemOne && (
								<>
									<SystemOneModelPicker
										idPrefix="signal-model"
										provider={form.provider}
										model={form.model}
										onChange={(next) => update(next)}
										disabled={isSaving || !canSave}
									/>
									{fieldError("model")}
								</>
							)}
						</div>

						<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
							<div className="space-y-0.5">
								<Label htmlFor="signal-enabled">{t("form.enabled")}</Label>
								<p className="text-muted-foreground text-xs">{t("form.enabledHelp")}</p>
							</div>
							<Switch
								id="signal-enabled"
								checked={form.enabled}
								onCheckedChange={(checked) => update({ enabled: checked })}
								data-testid="signal-enabled-switch"
							/>
						</div>

						<SignalTestBox getSignal={getDraft} answerStage={form.stage === "response"} />
					</fieldset>

					<div className="bg-card sticky bottom-0 flex flex-wrap items-center justify-end gap-2 border-t px-4 py-3 md:px-8">
						{submitError && (
							<p className="text-destructive mr-auto text-sm" role="alert" data-testid="signal-sheet-error">
								{submitError}
							</p>
						)}
						{!submitError && Object.keys(errors).length > 0 && (
							<p className="text-destructive mr-auto text-sm" role="alert">
								{t("form.fixErrors")}
							</p>
						)}
						<Button type="button" variant="outline" onClick={onClose} disabled={isSaving} data-testid="signal-sheet-cancel">
							{tc("cancel")}
						</Button>
						<Button type="submit" disabled={isSaving || !canSave} data-testid="signal-sheet-save">
							{isSaving && <LoaderCircle className="size-4 animate-spin" />}
							{isNew ? t("form.create") : tc("save")}
						</Button>
					</div>
				</form>
			</SheetContent>
		</Sheet>
	);
}
