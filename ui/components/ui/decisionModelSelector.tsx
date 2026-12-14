import { Input } from "@/components/ui/input";
import { ModelSelector } from "@/components/ui/modelSelector";
import { ProviderSelector } from "@/components/ui/providerSelector";
import { useGetModelsQuery } from "@/lib/store/apis/providersApi";
import type { ModelProvider } from "@/lib/types/config";
import {
	clefModelFromProvider,
	decisionProviderIconKey,
	defaultDecisionModel,
	isDecisionProvider,
	listsDecisionModels,
} from "@/lib/utils/decisionModelProviders";
import { useEffect } from "react";
import { useTranslation } from "react-i18next";

// The decision-model pickers. Every surface that picks a decision model (the
// Complexity Router, Prompt Guardrails' decision judge) uses these, so what
// counts as a decision provider and which models it offers stays one decision.

interface DecisionProviderSelectorProps {
	value: string;
	// Every configured provider; the selector offers only decision providers. A
	// newly picked provider is handed back with its default decision model, since
	// a model name only means something on its own provider.
	providers: ModelProvider[];
	onChange: (provider: string, defaultModel: string) => void;
	disabled?: boolean;
	inputId?: string;
	"data-testid"?: string;
}

// DecisionProviderSelector lists the providers that answer decisions natively,
// with the Laya, Nimble, and Clef logos on custom providers that serve them.
export function DecisionProviderSelector({
	value,
	providers,
	onChange,
	disabled,
	inputId,
	"data-testid": testId,
}: DecisionProviderSelectorProps) {
	return (
		<ProviderSelector
			inputId={inputId}
			data-testid={testId}
			filter={isDecisionProvider}
			resolveIconKey={decisionProviderIconKey}
			value={value}
			onChange={(next: string) => {
				if (next === value) return;
				onChange(next, defaultDecisionModel(providers.find((candidate) => candidate.name === next)));
			}}
			disabled={disabled}
		/>
	);
}

interface DecisionModelSelectorProps {
	providerName: string;
	// The selected provider's configuration, when it is configured.
	provider: ModelProvider | undefined;
	value: string;
	onChange: (model: string) => void;
	// Ids of the provider's enabled keys, narrowing its model list to what those keys may serve.
	keys?: string[];
	disabled?: boolean;
	inputId?: string;
	"data-testid"?: string;
	// Test id of the read-only field shown when the provider fixes the model; defaults to data-testid.
	fixedModelTestId?: string;
	className?: string;
}

// DecisionModelSelector uses the selected provider's model listing.
// The Clef URL fixes the model, and mixed catalogs are filtered to decision models.
export function DecisionModelSelector({
	providerName,
	provider,
	value,
	onChange,
	keys = [],
	disabled,
	inputId,
	"data-testid": testId,
	fixedModelTestId = testId,
	className,
}: DecisionModelSelectorProps) {
	const { t } = useTranslation("models");
	const listsDecisions = listsDecisionModels(provider, providerName);
	const servesJev = providerName === "typesafe";
	const fixedModel = clefModelFromProvider(provider);
	const autoSelect = !disabled && !value && !fixedModel && provider?.custom_provider_config?.base_provider_type === "typesafe";
	const { currentData: listed } = useGetModelsQuery(
		{ provider: providerName, keys: keys.length > 0 ? keys : undefined, limit: 1 },
		{ skip: !autoSelect || !providerName },
	);
	useEffect(() => {
		const first = listed?.models[0]?.name;
		if (autoSelect && first) onChange(first);
	}, [autoSelect, listed, onChange]);

	if (fixedModel !== undefined) {
		return <Input id={inputId} data-testid={fixedModelTestId} value={value} readOnly disabled className="font-mono" />;
	}

	if (listsDecisions) {
		return (
			<ModelSelector
				inputId={inputId}
				data-testid={testId}
				hideSearchIcon
				openWithEmptySearch
				provider={providerName}
				keys={keys}
				decisions
				value={value}
				onChange={onChange}
				placeholder={t("decisionModel.searchDecisionModels")}
				emptyMessage={t("decisionModel.noDecisionModels")}
				disabled={disabled}
				className={className}
			/>
		);
	}
	return (
		<ModelSelector
			inputId={inputId}
			data-testid={testId}
			hideSearchIcon
			openWithEmptySearch
			provider={providerName || undefined}
			keys={keys}
			value={value}
			onChange={onChange}
			allowCustomModel
			placeholder={
				!providerName
					? t("routing.complexityUi.selectProviderFirst")
					: servesJev
						? t("decisionModel.searchOrTypeJev")
						: t("decisionModel.searchOrType")
			}
			disabled={disabled || !providerName}
			className={className}
		/>
	);
}
