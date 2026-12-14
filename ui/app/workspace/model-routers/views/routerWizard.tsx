import FullPageLoader from "@/components/fullPageLoader";
import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import { Button } from "@/components/ui/button";
import { Form } from "@/components/ui/form";
import { WizardLayout, type WizardStep } from "@/components/wizardLayout";
import { useGetCoreConfigQuery } from "@/lib/store";
import {
	useCreateModelRouterMutation,
	useGetModelRouterDefaultsQuery,
	useGetModelRouterPresetsQuery,
} from "@/lib/store/apis/governanceApi";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { toSelectorForm } from "@/app/workspace/complexity-router/formSchema";
import { useGetSignalsQuery } from "@/lib/store/apis/signalsApi";
import { systemOneModelFrom } from "@/lib/utils/signals";
import { AnalyzerConfig, ClassifierMode, ModelRouter, ModelRouterPreset } from "@/lib/types/complexityRouter";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { zodResolver } from "@hookform/resolvers/zod";
import { ArrowLeft, ArrowRight, LoaderCircle } from "lucide-react";
import { useMemo, useState } from "react";
import { useForm } from "react-hook-form";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
	RouterConfigurationActions,
	RouterConfigurationEditor,
	RouterConfigurationRestoreButton,
	RouterConfigurationSheets,
} from "./routerConfigurationEditor";
import { modelRouterIdentitySchema, type ModelRouterIdentityFormSchema } from "@/lib/types/schemas";
import { RouterIdentityFields } from "./routerIdentityFields";
import { ClassifierChoice } from "@/app/workspace/complexity-router/views/sections";
import { newRouterDefaults } from "./newRouterDefaults";
import { useRouterConfigForm } from "./useRouterConfigForm";

const STEP_KEYS = ["general", "classifier", "configuration"] as const;

interface RouterWizardProps {
	onCancel: () => void;
	// Called with the new router's id once it is created.
	onCreated: (id: string) => void;
}

// RouterWizard creates a model router in three steps: its name, its
// classifier, and what that classifier works from. Nothing is saved until the
// last step, so leaving part-way leaves nothing behind. The router's models
// and routing are set on its page once it exists.
export default function RouterWizard({ onCancel, onCreated }: RouterWizardProps) {
	const { t } = useTranslation("models", { keyPrefix: "routing.modelRouters" });
	const { t: tc } = useTranslation("common");
	const canCreate = useRbac(RbacResource.Routers, RbacOperation.Create);
	const { data: defaults, isLoading, error, refetch } = useGetModelRouterDefaultsQuery();
	const [createRouter] = useCreateModelRouterMutation();
	// New routers start on the decision classifier with the gateway's System-1
	// model: the signals list reports it, and the config holds it.
	const { data: signalsData } = useGetSignalsQuery();
	const { data: coreConfig } = useGetCoreConfigQuery({ fromDB: true });
	const systemOneModel = signalsData?.system_one?.default_model || systemOneModelFrom(coreConfig?.client_config);
	const startingConfig = useMemo(
		() => (defaults ? newRouterDefaults(defaults.config, systemOneModel) : undefined),
		[defaults, systemOneModel],
	);
	const [stepIndex, setStepIndex] = useState(0);
	// A one-click router to start from (escalate, targets, multi_factor).
	const { data: presetsData } = useGetModelRouterPresetsQuery();
	const [preset, setPreset] = useState<string>("");

	const identity = useForm<ModelRouterIdentityFormSchema>({
		resolver: zodResolver(modelRouterIdentitySchema),
		defaultValues: { name: "", description: "" },
	});
	const createDefaults = useMemo(
		() => (defaults ? { decision: defaults.decision_defaults, llmPrompt: defaults.llm_default_prompt } : undefined),
		[defaults],
	);
	const config = useRouterConfigForm({
		saved: startingConfig,
		canUpdate: canCreate,
		createDefaults,
		save: async (payload) => {
			const { name, description } = identity.getValues();
			const created = await createRouter({
				...payload,
				name,
				description,
				...(preset ? { preset } : {}),
			} as ModelRouter & { preset?: string }).unwrap();
			toast.success(t("created"), { position: "top-right" });
			onCreated(created.id);
			return created;
		},
	});

	const steps: WizardStep[] = STEP_KEYS.map((key) => ({
		key,
		title: t(`wizard.${key}`),
		description: t(`wizard.${key}Description`),
	}));
	const stepKey = STEP_KEYS[stepIndex];

	// Starting from a preset fills the classifier and its block, and the name
	// and description when they are still empty.
	const applyPreset = (id: string) => {
		const p = presetsData?.presets.find((candidate: ModelRouterPreset) => candidate.id === id);
		setPreset(id === "none" ? "" : id);
		if (!p) return;
		if (!identity.getValues("name")) identity.setValue("name", p.name);
		if (!identity.getValues("description")) identity.setValue("description", p.description ?? "");
		if (p.classifier) config.form.setValue("classifier", p.classifier as ClassifierMode, { shouldDirty: true });
		config.form.setValue("selector", toSelectorForm(p as unknown as AnalyzerConfig), { shouldDirty: true });
	};

	const next = async () => {
		if (stepKey === "general" && !(await identity.trigger())) return;
		const nextIndex = Math.min(STEP_KEYS.length - 1, stepIndex + 1);
		setStepIndex(nextIndex);
		// Semantic cannot classify without an embedding model, so go straight
		// to the one place that sets it.
		if (STEP_KEYS[nextIndex] === "configuration" && config.live.classifier === "semantic" && !config.derived.isClassifierConfigured) {
			config.sheets.setOpen("embedding");
		}
	};

	const pageTitle = <PageTitle breadcrumbs={[{ label: t("title"), to: "/workspace/model-routers" }, { label: t("newRouter") }]} beta />;

	if (isLoading) {
		return (
			<>
				{pageTitle}
				<FullPageLoader />
			</>
		);
	}
	if (!defaults) {
		return (
			<>
				{pageTitle}
				<LoadErrorView
					entity="model router defaults"
					error={error}
					onRetry={() => void refetch()}
					testId="model-router-defaults-load-error"
				/>
			</>
		);
	}

	return (
		<div className="no-padding-parent flex h-full min-h-0 w-full flex-col p-4" data-testid="model-router-wizard">
			{pageTitle}
			<WizardLayout
				steps={steps}
				currentIndex={stepIndex}
				onSelect={setStepIndex}
				testIdPrefix="model-router-wizard"
				actions={stepKey === "configuration" ? <RouterConfigurationActions config={config} /> : undefined}
				footer={
					<>
						<Button
							type="button"
							variant="ghost"
							onClick={stepIndex === 0 ? onCancel : () => setStepIndex(stepIndex - 1)}
							disabled={config.isSaving}
							data-testid="model-router-wizard-back"
						>
							<ArrowLeft className="h-4 w-4" />
							{stepIndex === 0 ? t("title") : tc("back")}
						</Button>
						<div className="flex items-center gap-2">
							{stepKey === "configuration" && <RouterConfigurationRestoreButton config={config} />}
							{stepKey === "configuration" ? (
								<Button
									type="button"
									onClick={() => void config.submit()}
									disabled={!config.canSave || config.isSaving}
									data-testid="model-router-wizard-create"
								>
									{config.isSaving && <LoaderCircle className="h-4 w-4 animate-spin" />}
									{t("createRouter")}
								</Button>
							) : (
								<Button type="button" onClick={() => void next()} data-testid="model-router-wizard-next">
									{tc("next")}
									<ArrowRight className="h-4 w-4" />
								</Button>
							)}
						</div>
					</>
				}
			>
				{stepKey === "general" && (
					<Form {...identity}>
						<form
							className="max-w-3xl space-y-4"
							onSubmit={(event) => {
								event.preventDefault();
								void next();
							}}
							noValidate
						>
							{(presetsData?.presets.length ?? 0) > 0 && (
								<div className="space-y-1">
									<Label htmlFor="model-router-preset">{t("presets.label")}</Label>
									<Select value={preset || "none"} onValueChange={applyPreset}>
										<SelectTrigger id="model-router-preset" className="w-full md:w-96" data-testid="model-router-preset-select">
											<SelectValue />
										</SelectTrigger>
										<SelectContent>
											<SelectItem value="none">{t("presets.none")}</SelectItem>
											{presetsData?.presets.map((p: ModelRouterPreset) => (
												<SelectItem key={p.id} value={p.id}>
													{p.name}
												</SelectItem>
											))}
										</SelectContent>
									</Select>
									<p className="text-muted-foreground text-xs">{t("presets.help")}</p>
								</div>
							)}
							<RouterIdentityFields control={identity.control} />
						</form>
					</Form>
				)}
				{stepKey === "classifier" && (
					<ClassifierChoice value={config.live.classifier} onChange={config.selectClassifier} includeLlm includeSignal includeSelectors />
				)}
				{stepKey === "configuration" && <RouterConfigurationEditor config={config} />}
			</WizardLayout>
			<RouterConfigurationSheets config={config} />
		</div>
	);
}
