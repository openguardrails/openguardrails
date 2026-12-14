/**
 * CEL Fields Configuration for Routing Rules
 * Defines available fields for building routing rule expressions
 */

import { getProviderLabel } from "@/lib/constants/logs";
import i18n from "@/lib/i18n";
import { COMPLEXITY_TIER_VALUES } from "@/lib/types/complexityRouter";
import type { Signal } from "@/lib/types/signals";
import { allSignalCelVariables, type SignalCelVariable } from "@/lib/utils/signals";
import type { ParseKeys } from "i18next";

export interface CELFieldDefinition {
	name: string;
	label: string;
	placeholder?: string;
	inputType?: "text" | "select" | "keyValue" | "number";
	valueEditorType?:
		| "text"
		| "select"
		| "keyValue"
		| "number"
		| "textarea"
		| "budgetNumber"
		| ((operator: string) => "text" | "select" | "keyValue" | "number" | "textarea" | "budgetNumber");
	operators?: string[];
	defaultOperator?: string;
	defaultValue?: any;
	values?: Array<{ name: string; label: string; disabled?: boolean }>;
	metricOptions?: Array<{ name: string; label: string }>; // For budgetNumber type
	description?: string; // Helpful note for the user
}

type ModelsKey = ParseKeys<"models">;

const COMPLEXITY_TIER_LABEL_KEYS: Record<(typeof COMPLEXITY_TIER_VALUES)[number], ModelsKey> = {
	SIMPLE: "routing.complexityUi.tierSimple",
	MEDIUM: "routing.complexityUi.tierMedium",
	COMPLEX: "routing.complexityUi.tierComplex",
};

// Labels resolve through i18n when read (getters), so the shared field list follows the
// active locale without every consumer having to thread a translator through.
const tm = (key: ModelsKey, options?: Record<string, string>): string => i18n.t(key, { ns: "models", ...options });

function opt(name: string, labelKey: ModelsKey): { name: string; label: string } {
	return {
		name,
		get label(): string {
			return tm(labelKey);
		},
	};
}

interface FieldTextKeys {
	label: ModelsKey;
	placeholder?: ModelsKey;
	/** A literal example (a number, a regex) instead of a translated placeholder. */
	example?: string;
	description?: ModelsKey;
}

function field(definition: Omit<CELFieldDefinition, "label" | "placeholder" | "description">, keys: FieldTextKeys): CELFieldDefinition {
	return {
		...definition,
		get label(): string {
			return tm(keys.label);
		},
		get placeholder(): string | undefined {
			return keys.placeholder ? tm(keys.placeholder) : keys.example;
		},
		get description(): string | undefined {
			return keys.description ? tm(keys.description) : undefined;
		},
	};
}

export const baseRoutingFields: CELFieldDefinition[] = [
	field(
		{
			name: "model",
			inputType: "text",
			valueEditorType: (operator: string) =>
				operator === "=" || operator === "!=" ? "select" : operator === "in" || operator === "notIn" ? "select" : "text",
			operators: ["=", "!=", "in", "notIn", "contains", "beginsWith", "endsWith", "matches"],
			defaultOperator: "=",
		},
		{ label: "routing.cel.fields.model", placeholder: "routing.cel.placeholders.model" },
	),
	field(
		{
			name: "provider",
			inputType: "select",
			valueEditorType: (operator: string) =>
				operator === "matches" ? "text" : operator === "in" || operator === "notIn" ? "select" : "select",
			operators: ["=", "!=", "in", "notIn", "matches", "null", "notNull"],
			defaultOperator: "=",
		},
		{ label: "routing.cel.fields.provider", placeholder: "routing.complexityUi.selectProvider" },
	),
	field(
		{
			name: "request_type",
			inputType: "select",
			valueEditorType: (operator: string) =>
				operator === "matches" ? "text" : operator === "in" || operator === "notIn" ? "select" : "select",
			operators: ["=", "!=", "in", "notIn", "matches"],
			defaultOperator: "=",
			values: [
				opt("text_completion", "routing.cel.requestTypes.text_completion"),
				opt("text_completion_stream", "routing.cel.requestTypes.text_completion_stream"),
				opt("chat_completion", "routing.cel.requestTypes.chat_completion"),
				opt("chat_completion_stream", "routing.cel.requestTypes.chat_completion_stream"),
				opt("responses", "routing.cel.requestTypes.responses"),
				opt("responses_stream", "routing.cel.requestTypes.responses_stream"),
				opt("embedding", "routing.cel.requestTypes.embedding"),
				opt("image_generation", "routing.cel.requestTypes.image_generation"),
				opt("image_generation_stream", "routing.cel.requestTypes.image_generation_stream"),
				opt("image_edit", "routing.cel.requestTypes.image_edit"),
				opt("image_edit_stream", "routing.cel.requestTypes.image_edit_stream"),
				opt("image_variation", "routing.cel.requestTypes.image_variation"),
				opt("speech", "routing.cel.requestTypes.speech"),
				opt("speech_stream", "routing.cel.requestTypes.speech_stream"),
				opt("transcription", "routing.cel.requestTypes.transcription"),
				opt("transcription_stream", "routing.cel.requestTypes.transcription_stream"),
				opt("count_tokens", "routing.cel.requestTypes.count_tokens"),
				opt("rerank", "routing.cel.requestTypes.rerank"),
				opt("decisions", "routing.cel.requestTypes.decisions"),
				opt("video_generation", "routing.cel.requestTypes.video_generation"),
			],
		},
		{
			label: "routing.cel.fields.requestType",
			placeholder: "routing.cel.placeholders.requestType",
			description: "routing.cel.descriptions.requestType",
		},
	),
	field(
		{
			name: "headers",
			inputType: "keyValue",
			valueEditorType: "keyValue",
			operators: ["=", "!=", "contains", "beginsWith", "endsWith", "matches", "null", "notNull"],
			defaultOperator: "=",
		},
		{ label: "routing.cel.fields.header", placeholder: "routing.cel.placeholders.header" },
	),
	field(
		{
			name: "tokens_used",
			inputType: "text",
			valueEditorType: "number",
			operators: ["=", "!=", ">", "<", ">=", "<="],
			defaultOperator: ">=",
		},
		{
			label: "routing.cel.fields.tokensUsed",
			placeholder: "routing.cel.placeholders.percentExample80",
			description: "routing.cel.descriptions.tokensUsed",
		},
	),
	field(
		{
			name: "request",
			inputType: "text",
			valueEditorType: "number",
			operators: ["=", "!=", ">", "<", ">=", "<="],
			defaultOperator: ">=",
		},
		{
			label: "routing.cel.fields.request",
			placeholder: "routing.cel.placeholders.percentExample80",
			description: "routing.cel.descriptions.request",
		},
	),
	field(
		{
			name: "budget_used",
			inputType: "text",
			valueEditorType: "number",
			operators: ["=", "!=", ">", "<", ">=", "<="],
			defaultOperator: ">=",
		},
		{
			label: "routing.cel.fields.budgetUsed",
			placeholder: "routing.cel.placeholders.percentExample50",
			description: "routing.cel.descriptions.budgetUsed",
		},
	),
	field(
		{
			name: "complexity_tier",
			inputType: "select",
			valueEditorType: "select",
			operators: ["=", "!=", "in", "notIn"],
			defaultOperator: "=",
			values: COMPLEXITY_TIER_VALUES.map((tier) => opt(tier, COMPLEXITY_TIER_LABEL_KEYS[tier])),
		},
		{ label: "routing.cel.fields.complexityTier", placeholder: "routing.cel.placeholders.complexityTier" },
	),
	field(
		{
			name: "params",
			inputType: "keyValue",
			valueEditorType: "keyValue",
			operators: ["=", "!=", "contains", "beginsWith", "endsWith", "matches", "null", "notNull"],
			defaultOperator: "=",
		},
		{ label: "routing.cel.fields.queryParameter", placeholder: "routing.cel.placeholders.queryParameter" },
	),
];

/** ISO 639-1 codes the language guess can give. */
export const FACT_LANGUAGES = ["en", "es", "fr", "de", "it", "pt", "nl", "ru", "zh", "ja", "ko", "ar", "he", "el", "th", "hi"] as const;

const BOOL_VALUES = [
	{ name: "true", label: "true" }, // i18n-ignore (CEL literal)
	{ name: "false", label: "false" }, // i18n-ignore (CEL literal)
];

const factNumber = (name: string, label: ModelsKey, description: ModelsKey, example: string) =>
	field(
		{
			name,
			inputType: "number",
			valueEditorType: "number",
			operators: [">", ">=", "<", "<=", "=", "!="],
			defaultOperator: ">",
		},
		{ label, description, example },
	);

const factBool = (name: string, label: ModelsKey, description: ModelsKey) =>
	field(
		{
			name,
			inputType: "select",
			valueEditorType: "select",
			operators: ["=", "!="],
			defaultOperator: "=",
			defaultValue: "true",
			values: BOOL_VALUES,
		},
		{ label, description },
	);

/**
 * Builder fields for the content facts routing rules can read without asking
 * a model (input size, turns, media, tools, tool loop, language, keywords).
 */
export const factRoutingFields: CELFieldDefinition[] = [
	factNumber("input_tokens", "routing.cel.fields.inputTokens", "routing.cel.descriptions.inputTokens", "8000"), // i18n-ignore (number example)
	factNumber("turns", "routing.cel.fields.turns", "routing.cel.descriptions.turns", "3"), // i18n-ignore (number example)
	factBool("has_image", "routing.cel.fields.hasImage", "routing.cel.descriptions.hasImage"),
	factBool("has_audio", "routing.cel.fields.hasAudio", "routing.cel.descriptions.hasAudio"),
	factBool("has_tools", "routing.cel.fields.hasTools", "routing.cel.descriptions.hasTools"),
	factBool("in_tool_loop", "routing.cel.fields.inToolLoop", "routing.cel.descriptions.inToolLoop"),
	factNumber("tool_definitions", "routing.cel.fields.toolDefinitions", "routing.cel.descriptions.toolDefinitions", "10"), // i18n-ignore (number example)
	factNumber("tool_calls", "routing.cel.fields.toolCalls", "routing.cel.descriptions.toolCalls", "20"), // i18n-ignore (number example)
	factNumber("tool_results", "routing.cel.fields.toolResults", "routing.cel.descriptions.toolResults", "20"), // i18n-ignore (number example)
	factNumber("failed_tool_results", "routing.cel.fields.failedToolResults", "routing.cel.descriptions.failedToolResults", "2"), // i18n-ignore (number example)
	factNumber("invalid_tool_calls", "routing.cel.fields.invalidToolCalls", "routing.cel.descriptions.invalidToolCalls", "1"), // i18n-ignore (number example)
	factBool("active_tool_loop", "routing.cel.fields.activeToolLoop", "routing.cel.descriptions.activeToolLoop"),
	field(
		{
			name: "language",
			inputType: "select",
			valueEditorType: "select",
			operators: ["=", "!=", "in", "notIn"],
			defaultOperator: "=",
			values: FACT_LANGUAGES.map((code) => ({ name: code, label: code })),
		},
		{ label: "routing.cel.fields.language", description: "routing.cel.descriptions.language" },
	),
	field(
		{
			name: "last_user_text",
			inputType: "text",
			valueEditorType: "text",
			operators: ["matches", "contains", "beginsWith", "endsWith"],
			defaultOperator: "matches",
		},
		{
			label: "routing.cel.fields.lastUserText",
			description: "routing.cel.descriptions.lastUserText",
			example: "(?i)refund|invoice", // i18n-ignore (regex example)
		},
	),
];

/**
 * Get routing fields with dynamic providers and models
 * Provider field values are populated dynamically from available providers
 * Metric options for rate limits and budget are populated from available providers and models
 */
export function getRoutingFields(providers: string[] = [], models: string[] = [], signals: Signal[] = []): CELFieldDefinition[] {
	// Create provider field values
	const providerValues =
		providers.length > 0
			? providers.map((provider) => ({
					name: provider,
					label: getProviderLabel(provider),
				}))
			: [{ name: "_no_providers", label: tm("routing.cel.noProvidersConfigured"), disabled: true }];

	// Create model field values
	const modelValues =
		models.length > 0
			? models.map((model) => ({
					name: model,
					label: model,
				}))
			: [];

	// Create metric options for scope input: providers + models
	const scopeOptions = [
		{ name: "", label: tm("routing.cel.providerLevel") }, // Empty scope for provider-level
		...providers.map((provider) => ({
			name: provider,
			label: tm("routing.cel.scopeProvider", { provider }),
		})),
		...models.map((model) => ({
			name: model,
			label: tm("routing.cel.scopeModel", { model }),
		})),
	];

	// Update provider field with dynamic values and rate limit/budget fields with scope options
	const fieldsWithDynamicValues = baseRoutingFields.map((field) => {
		if (field.name === "provider") {
			return {
				...field,
				values: providerValues,
			};
		}
		if (field.name === "model") {
			return {
				...field,
				values: modelValues,
			};
		}
		if (field.name === "tokens_used" || field.name === "request" || field.name === "budget_used") {
			return {
				...field,
				metricOptions: scopeOptions,
			};
		}
		return field;
	});

	return [...fieldsWithDynamicValues, ...factRoutingFields, ...signalRoutingFields(signals)];
}

/**
 * The builder fields for `signals.*`: one per CEL variable a signal gives a
 * rule (see signalCelVariables). Labels are the CEL paths themselves, since
 * the signal's name is what the operator chose. "Is set" / "is not set" map to
 * has(), as an unknown answer is absent.
 */
export function signalRoutingFields(signals: Signal[] = []): CELFieldDefinition[] {
	return allSignalCelVariables(signals).map((variable) => signalField(variable, signals));
}

function signalField(variable: SignalCelVariable, signals: Signal[]): CELFieldDefinition {
	const signal = signals.find((candidate) => candidate.name === variable.signal);
	const description = variable.label
		? tm("signals.cel.labelProbabilityField", { name: variable.signal, label: variable.label })
		: variable.probability
			? tm("signals.cel.probabilityField", { name: variable.signal })
			: signal?.description || undefined;
	if (variable.kind === "labels") {
		return {
			name: variable.path,
			label: variable.path,
			inputType: "select",
			valueEditorType: "select",
			operators: ["contains", "notNull", "null"],
			defaultOperator: "contains",
			values: (variable.values ?? []).map((value) => ({ name: value, label: value })),
			description,
		};
	}
	if (variable.kind === "string") {
		return {
			name: variable.path,
			label: variable.path,
			inputType: "select",
			valueEditorType: "select",
			operators: ["=", "!=", "in", "notIn", "notNull", "null"],
			defaultOperator: "=",
			values: (variable.values ?? []).map((value) => ({ name: value, label: value })),
			description,
		};
	}
	if (variable.kind === "bool") {
		return {
			name: variable.path,
			label: variable.path,
			inputType: "select",
			valueEditorType: "select",
			operators: ["=", "!=", "notNull", "null"],
			defaultOperator: "=",
			defaultValue: "true",
			values: [
				{ name: "true", label: "true" }, // i18n-ignore (CEL literal)
				{ name: "false", label: "false" }, // i18n-ignore (CEL literal)
			],
			description,
		};
	}
	return {
		name: variable.path,
		label: variable.path,
		inputType: "number",
		valueEditorType: "number",
		operators: variable.probability ? [">=", ">", "<=", "<"] : [">=", ">", "<=", "<", "=", "!=", "notNull", "null"],
		defaultOperator: ">=",
		placeholder: variable.probability ? "0.7" : "1.5", // i18n-ignore (number example)
		description,
	};
}

export const PROVIDER_DISPLAY_NAMES: Record<string, string> = {
	openai: "OpenAI",
	anthropic: "Anthropic",
	azure: "Azure OpenAI",
	gemini: "Google Gemini",
	vertex: "Vertex AI",
	cohere: "Cohere",
};
