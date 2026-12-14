import PageTitle from "@/components/pageTitle";
import { SystemOneModelPicker } from "@/components/systemOneModelPicker";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage, useForcePricingSyncMutation, useGetCoreConfigQuery, useUpdateCoreConfigMutation } from "@/lib/store";
import {
	DEFAULT_LIVE_MODELS_SYNC_INTERVAL,
	DefaultCoreConfig,
	LIVE_MODELS_SYNC_DISABLED,
	MIN_LIVE_MODELS_SYNC_INTERVAL,
} from "@/lib/types/config";
import { routingInputToText, sameRoutingInput, textToRoutingInput } from "@/lib/utils/routingInput";
import { joinModelRef, splitModelRef, systemOneModelFrom } from "@/lib/utils/signals";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { useCallback, useEffect, useMemo } from "react";
import RoutingStateSection from "./routingStateSection";
import { useForm } from "react-hook-form";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

interface ModelSettingsFormData {
	pricing_datasheet_url: string;
	pricing_sync_interval_hours: number;
	model_parameters_url: string;
	routing_chain_max_depth: number;
	/**
	 * Minutes rather than hours, unlike the pricing interval above: the useful
	 * range here starts well below an hour for anyone fronting a fast-moving
	 * upstream. 0 means the background refresh is off.
	 */
	live_models_sync_interval_minutes: number;
	/** The System-1 model, as its provider and model ("provider/model" on the wire). */
	system_one_provider: string;
	system_one_model: string;
	/** client_config.routing_input as editor text: skip patterns and "start | end" blocks, one per line. */
	routing_input_skip: string;
	routing_input_blocks: string;
}

function routingInputFields(config: Parameters<typeof routingInputToText>[0]) {
	const text = routingInputToText(config);
	return { routing_input_skip: text.skip, routing_input_blocks: text.blocks };
}

const SECONDS_PER_MINUTE = 60;
const ROUTING_INPUT_SKIP_EXAMPLE = "^Client context:"; // i18n-ignore (regex example)
const ROUTING_INPUT_BLOCK_EXAMPLE = "<relevant-memories> | </relevant-memories>"; // i18n-ignore (marker example)

/** Server seconds to form minutes, falling back to the default when unset. */
function toSyncMinutes(intervalSeconds: number | undefined): number {
	if (intervalSeconds === LIVE_MODELS_SYNC_DISABLED) return 0;
	const effective = intervalSeconds ?? DEFAULT_LIVE_MODELS_SYNC_INTERVAL;
	return Math.round(effective / SECONDS_PER_MINUTE);
}

/** The form's System-1 fields from client_config, defaulting to the gateway's System-1 model. */
function systemOneFields(defaultModel: string | undefined) {
	const { provider, model } = splitModelRef(systemOneModelFrom({ system_one: { default_model: defaultModel } }));
	return { system_one_provider: provider, system_one_model: model };
}

export default function ModelSettingsView() {
	const { t } = useTranslation("config");
	const hasSettingsUpdateAccess = useRbac(RbacResource.Settings, RbacOperation.Update);
	const { data: ogrConfig } = useGetCoreConfigQuery({ fromDB: true });
	const frameworkConfig = ogrConfig?.framework_config;
	const clientConfig = ogrConfig?.client_config;
	const [updateCoreConfig, { isLoading }] = useUpdateCoreConfigMutation();
	const [forcePricingSync, { isLoading: isForceSyncing }] = useForcePricingSyncMutation();

	const {
		register,
		handleSubmit,
		formState: { errors, isDirty },
		reset,
		watch,
		setValue,
		setError,
		clearErrors,
	} = useForm<ModelSettingsFormData>({
		defaultValues: {
			pricing_datasheet_url: "",
			pricing_sync_interval_hours: 24,
			model_parameters_url: "",
			routing_chain_max_depth: DefaultCoreConfig.routing_chain_max_depth,
			live_models_sync_interval_minutes: DEFAULT_LIVE_MODELS_SYNC_INTERVAL / SECONDS_PER_MINUTE,
			...systemOneFields(undefined),
			...routingInputFields(undefined),
		},
	});

	const formValues = watch();

	useEffect(() => {
		if (!ogrConfig || isDirty) return;
		reset({
			pricing_datasheet_url: frameworkConfig?.pricing_url || "",
			pricing_sync_interval_hours: Math.round((frameworkConfig?.pricing_sync_interval ?? 0) / 3600) || 24,
			model_parameters_url: frameworkConfig?.model_parameters_url || "",
			routing_chain_max_depth: clientConfig?.routing_chain_max_depth ?? DefaultCoreConfig.routing_chain_max_depth,
			live_models_sync_interval_minutes: toSyncMinutes(frameworkConfig?.live_models_sync_interval),
			...systemOneFields(clientConfig?.system_one?.default_model),
			...routingInputFields(clientConfig?.routing_input),
		});
	}, [
		frameworkConfig?.pricing_url,
		frameworkConfig?.pricing_sync_interval,
		frameworkConfig?.model_parameters_url,
		frameworkConfig?.live_models_sync_interval,
		clientConfig?.routing_chain_max_depth,
		clientConfig?.system_one?.default_model,
		clientConfig?.routing_input,
		isDirty,
		reset,
	]);

	const hasChanges = useMemo(() => {
		if (!ogrConfig || !isDirty) return false;
		const serverUrl = frameworkConfig?.pricing_url || "";
		const serverInterval = Math.round((frameworkConfig?.pricing_sync_interval ?? 0) / 3600);
		const serverModelParamsUrl = frameworkConfig?.model_parameters_url || "";
		const serverDepth = clientConfig?.routing_chain_max_depth ?? DefaultCoreConfig.routing_chain_max_depth;
		const serverLiveModelsMinutes = toSyncMinutes(frameworkConfig?.live_models_sync_interval);
		return (
			formValues.pricing_datasheet_url !== serverUrl ||
			formValues.pricing_sync_interval_hours !== serverInterval ||
			formValues.model_parameters_url !== serverModelParamsUrl ||
			formValues.routing_chain_max_depth !== serverDepth ||
			formValues.live_models_sync_interval_minutes !== serverLiveModelsMinutes ||
			joinModelRef(formValues.system_one_provider, formValues.system_one_model) !== systemOneModelFrom(clientConfig) ||
			!sameRoutingInput(
				textToRoutingInput({ skip: formValues.routing_input_skip, blocks: formValues.routing_input_blocks }).config,
				clientConfig?.routing_input,
			)
		);
	}, [ogrConfig, frameworkConfig, clientConfig, formValues, isDirty]);

	const onSubmit = async (data: ModelSettingsFormData) => {
		const systemOneModel = joinModelRef(data.system_one_provider, data.system_one_model);
		if (!systemOneModel) {
			setError("system_one_model", { message: t("modelSettings.systemOneModelRequired") });
			return;
		}
		const routingInput = textToRoutingInput({ skip: data.routing_input_skip, blocks: data.routing_input_blocks });
		if (routingInput.error) {
			setError("routing_input_blocks", {
				message:
					routingInput.error.key === "blockFormat"
						? t("modelSettings.routingInputBlockFormat", { line: routingInput.error.line })
						: t("modelSettings.routingInputTooMany", { max: routingInput.error.max }),
			});
			return;
		}
		try {
			await updateCoreConfig({
				...ogrConfig!,
				framework_config: {
					...frameworkConfig,
					id: ogrConfig?.framework_config.id || 0,
					pricing_url: data.pricing_datasheet_url,
					pricing_sync_interval: data.pricing_sync_interval_hours * 3600,
					model_parameters_url: data.model_parameters_url,
					live_models_sync_interval: data.live_models_sync_interval_minutes * SECONDS_PER_MINUTE,
				},
				client_config: {
					...clientConfig!,
					routing_chain_max_depth: data.routing_chain_max_depth,
					system_one: { ...clientConfig?.system_one, default_model: systemOneModel },
					routing_input: routingInput.config,
				},
			}).unwrap();
			toast.success(t("modelSettings.toastSaved"));
			reset(data);
		} catch (error) {
			toast.error(getErrorMessage(error));
		}
	};

	const selectSystemOneModel = useCallback(
		(next: { provider: string; model: string }) => {
			setValue("system_one_provider", next.provider, { shouldDirty: true });
			setValue("system_one_model", next.model, { shouldDirty: true });
			clearErrors("system_one_model");
		},
		[setValue, clearErrors],
	);

	const handleForceSync = async () => {
		try {
			await forcePricingSync().unwrap();
			toast.success(t("modelSettings.toastSynced"));
		} catch (error) {
			toast.error(getErrorMessage(error));
		}
	};

	return (
		<div className="mx-auto w-full max-w-7xl space-y-4" data-testid="model-settings-view">
			<form onSubmit={handleSubmit(onSubmit)} className="space-y-4">
				<PageTitle title={t("modelSettings.title")}>{t("modelSettings.description")}</PageTitle>

				<div className="space-y-4">
					<div className="space-y-2 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="pricing-datasheet-url">{t("modelSettings.pricingUrl")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.pricingUrlHelp")}</p>
						</div>
						<Input
							id="pricing-datasheet-url"
							type="text"
							placeholder="https://example.com/pricing.json"
							data-testid="pricing-datasheet-url-input"
							{...register("pricing_datasheet_url", {
								validate: {
									checkIfValidUrl: (value) => {
										if (!value) return true;
										return value.startsWith("http://") || value.startsWith("https://") || t("modelSettings.urlScheme");
									},
								},
							})}
							className={errors.pricing_datasheet_url ? "border-destructive" : ""}
						/>
						{errors.pricing_datasheet_url && <p className="text-destructive text-sm">{errors.pricing_datasheet_url.message}</p>}
					</div>

					<div className="space-y-2 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="model-parameters-url">{t("modelSettings.modelParamsUrl")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.modelParamsUrlHelp")}</p>
						</div>
						<Input
							id="model-parameters-url"
							type="text"
							placeholder="https://example.com/model-parameters.json"
							data-testid="model-parameters-url-input"
							{...register("model_parameters_url", {
								validate: {
									checkIfValidUrl: (value) => {
										if (!value) return true;
										return value.startsWith("http://") || value.startsWith("https://") || t("modelSettings.urlScheme");
									},
								},
							})}
							className={errors.model_parameters_url ? "border-destructive" : ""}
						/>
						{errors.model_parameters_url && <p className="text-destructive text-sm">{errors.model_parameters_url.message}</p>}
					</div>

					{/* Pricing Sync Interval */}
					<div className="space-y-2 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="pricing-sync-interval">{t("modelSettings.pricingSyncInterval")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.pricingSyncIntervalHelp")}</p>
						</div>
						<Input
							id="pricing-sync-interval"
							type="number"
							data-testid="pricing-sync-interval-input"
							className={errors.pricing_sync_interval_hours ? "border-destructive" : ""}
							{...register("pricing_sync_interval_hours", {
								required: t("modelSettings.pricingSyncRequired"),
								min: { value: 1, message: t("modelSettings.pricingSyncMin") },
								max: { value: 8760, message: t("modelSettings.pricingSyncMax") },
								valueAsNumber: true,
							})}
						/>
						{errors.pricing_sync_interval_hours && <p className="text-destructive text-sm">{errors.pricing_sync_interval_hours.message}</p>}
					</div>

					{/* Model Discovery Interval */}
					<div className="space-y-2 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="live-models-sync-interval">{t("modelSettings.modelDiscoveryInterval")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.modelDiscoveryIntervalHelp")}</p>
						</div>
						<Input
							id="live-models-sync-interval"
							type="number"
							data-testid="live-models-sync-interval-input"
							className={errors.live_models_sync_interval_minutes ? "border-destructive" : ""}
							{...register("live_models_sync_interval_minutes", {
								required: t("modelSettings.discoveryRequired"),
								validate: (value) => {
									if (value === 0) return true;
									if (value < MIN_LIVE_MODELS_SYNC_INTERVAL / SECONDS_PER_MINUTE) {
										return t("modelSettings.discoveryMin", { min: MIN_LIVE_MODELS_SYNC_INTERVAL / SECONDS_PER_MINUTE });
									}
									if (value > 1440) return t("modelSettings.discoveryMax");
									return true;
								},
								valueAsNumber: true,
							})}
						/>
						{errors.live_models_sync_interval_minutes && (
							<p className="text-destructive text-sm">{errors.live_models_sync_interval_minutes.message}</p>
						)}
						{formValues.live_models_sync_interval_minutes === 0 && !errors.live_models_sync_interval_minutes && (
							<p className="text-muted-foreground text-sm">{t("modelSettings.modelDiscoveryOffHelp")}</p>
						)}
					</div>

					<div className="flex items-center justify-between rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="routing-chain-max-depth">{t("modelSettings.routingChainMaxDepth")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.routingChainMaxDepthHelp")}</p>
						</div>
						<Input
							id="routing-chain-max-depth"
							type="number"
							className={`w-24 ${errors.routing_chain_max_depth ? "border-destructive" : ""}`}
							data-testid="routing-chain-max-depth-input"
							{...register("routing_chain_max_depth", {
								required: t("modelSettings.routingDepthRequired"),
								min: { value: 1, message: t("modelSettings.routingDepthMin") },
								max: { value: 100, message: t("modelSettings.routingDepthMax") },
								valueAsNumber: true,
							})}
						/>
					</div>
					{errors.routing_chain_max_depth && <p className="text-destructive text-sm">{errors.routing_chain_max_depth.message}</p>}

					<div className="space-y-3 rounded-sm border p-4" data-testid="system-one-model-setting">
						<div className="space-y-0.5">
							<Label>{t("modelSettings.systemOneModel")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.systemOneModelHelp")}</p>
						</div>
						<SystemOneModelPicker
							idPrefix="system-one-default"
							provider={formValues.system_one_provider}
							model={formValues.system_one_model}
							onChange={selectSystemOneModel}
							disabled={!hasSettingsUpdateAccess}
						/>
						{errors.system_one_model && <p className="text-destructive text-sm">{errors.system_one_model.message}</p>}
					</div>

					<div className="space-y-3 rounded-sm border p-4" data-testid="routing-input-setting">
						<div className="space-y-0.5">
							<Label>{t("modelSettings.routingInput")}</Label>
							<p className="text-muted-foreground text-sm">{t("modelSettings.routingInputHelp")}</p>
						</div>
						<div className="space-y-1">
							<Label htmlFor="routing-input-skip" className="text-xs">
								{t("modelSettings.routingInputSkip")}
							</Label>
							<Textarea
								id="routing-input-skip"
								rows={3}
								className="font-mono text-xs"
								placeholder={ROUTING_INPUT_SKIP_EXAMPLE}
								data-testid="routing-input-skip"
								disabled={!hasSettingsUpdateAccess}
								{...register("routing_input_skip")}
							/>
						</div>
						<div className="space-y-1">
							<Label htmlFor="routing-input-blocks" className="text-xs">
								{t("modelSettings.routingInputBlocks")}
							</Label>
							<Textarea
								id="routing-input-blocks"
								rows={3}
								className="font-mono text-xs"
								placeholder={ROUTING_INPUT_BLOCK_EXAMPLE}
								data-testid="routing-input-blocks"
								disabled={!hasSettingsUpdateAccess}
								{...register("routing_input_blocks", { onChange: () => clearErrors("routing_input_blocks") })}
							/>
						</div>
						{errors.routing_input_blocks && <p className="text-destructive text-sm">{errors.routing_input_blocks.message}</p>}
					</div>
				</div>

				<div className="bg-card sticky bottom-0 flex justify-end gap-2 py-2">
					<Button
						variant="outline"
						type="button"
						onClick={handleForceSync}
						disabled={isForceSyncing || isLoading || hasChanges || !hasSettingsUpdateAccess}
						data-testid="pricing-force-sync-btn"
					>
						{isForceSyncing ? t("modelSettings.syncing") : t("modelSettings.forceSync")}
					</Button>
					<Button type="submit" disabled={!hasChanges || isLoading || !hasSettingsUpdateAccess} data-testid="model-settings-save-btn">
						{isLoading ? t("saving") : t("saveChanges")}
					</Button>
				</div>
			</form>
			<RoutingStateSection />
		</div>
	);
}
