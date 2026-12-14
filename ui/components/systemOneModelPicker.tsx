import { DecisionModelSelector, DecisionProviderSelector } from "@/components/ui/decisionModelSelector";
import { Label } from "@/components/ui/label";
import { useGetProvidersQuery } from "@/lib/store";
import { useGetAllKeysQuery } from "@/lib/store/apis/providersApi";
import { useCallback, useMemo } from "react";
import { useTranslation } from "react-i18next";

interface SystemOneModelPickerProps {
	provider: string;
	model: string;
	onChange: (next: { provider: string; model: string }) => void;
	disabled?: boolean;
	idPrefix: string;
}

// SystemOneModelPicker picks a System-1 (decision) model as a provider and a
// model, with the same pickers the Complexity Router and guardrails use, so
// what counts as a decision provider stays one decision.
export function SystemOneModelPicker({ provider, model, onChange, disabled, idPrefix }: SystemOneModelPickerProps) {
	const { t } = useTranslation("models");
	const { data: providers = [] } = useGetProvidersQuery();
	const { data: keys = [] } = useGetAllKeysQuery();
	const keyIds = useMemo(
		() => keys.filter((key) => key.provider === provider && key.enabled !== false).map((key) => key.key_id),
		[keys, provider],
	);
	const selectModel = useCallback((next: string) => onChange({ provider, model: next }), [onChange, provider]);

	return (
		<div className="grid gap-3 md:grid-cols-2">
			<div className="space-y-1.5">
				<Label htmlFor={`${idPrefix}-provider`} className="text-xs">
					{t("signals.form.provider")}
				</Label>
				<DecisionProviderSelector
					inputId={`${idPrefix}-provider`}
					data-testid={`${idPrefix}-provider-select`}
					providers={providers}
					value={provider}
					onChange={(next, defaultModel) => onChange({ provider: next, model: defaultModel })}
					disabled={disabled}
				/>
			</div>
			<div className="space-y-1.5">
				<Label htmlFor={`${idPrefix}-model`} className="text-xs">
					{t("signals.form.model")}
				</Label>
				<DecisionModelSelector
					inputId={`${idPrefix}-model`}
					data-testid={`${idPrefix}-model-select`}
					providerName={provider}
					provider={providers.find((candidate) => candidate.name === provider)}
					keys={keyIds}
					value={model}
					onChange={selectModel}
					disabled={disabled}
				/>
			</div>
		</div>
	);
}
