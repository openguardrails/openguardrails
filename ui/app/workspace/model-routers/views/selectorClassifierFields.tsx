import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { Controller, type FieldPath } from "react-hook-form";
import { useTranslation } from "react-i18next";
import type { AnalyzerFormValues } from "@/app/workspace/complexity-router/formSchema";
import type { RouterConfigForm } from "./useRouterConfigForm";

// SelectorClassifierFields edits the block of a candidate classifier:
// `targets` (the System-1 model picks a candidate by its description),
// `multi_factor` (a weighted score of quality, latency, cost and load) and
// `escalate` (cheap model first, the next one when the System-1 check of the
// answer fails). The candidates themselves are set on the Models tab.
export function SelectorClassifierFields({ config }: { config: RouterConfigForm }) {
	const { t } = useTranslation("models", { keyPrefix: "routing.modelRouters.selectors" });
	const { form, canUpdate, live } = config;
	const classifier = live.classifier;
	const errors = config.errors.selector;
	const accept = form.watch("selector.escalate.accept");

	const number = (name: FieldPath<AnalyzerFormValues>, label: string, help?: string, error?: string, step = "any") => (
		<div className="space-y-1">
			<Label htmlFor={`model-router-${name}`}>{label}</Label>
			<Input
				id={`model-router-${name}`}
				type="number"
				step={step}
				disabled={!canUpdate}
				data-testid={`model-router-${name}`}
				{...form.register(name, { valueAsNumber: true })}
			/>
			{help && <p className="text-muted-foreground text-xs">{help}</p>}
			{error && <p className="text-destructive text-xs">{error}</p>}
		</div>
	);
	const text = (name: FieldPath<AnalyzerFormValues>, label: string, help?: string) => (
		<div className="space-y-1">
			<Label htmlFor={`model-router-${name}`}>{label}</Label>
			<Input
				id={`model-router-${name}`}
				disabled={!canUpdate}
				placeholder={t("modelPlaceholder")}
				data-testid={`model-router-${name}`}
				{...form.register(name)}
			/>
			{help && <p className="text-muted-foreground text-xs">{help}</p>}
		</div>
	);
	const choice = (name: FieldPath<AnalyzerFormValues>, label: string, options: { value: string; label: string }[]) => (
		<div className="space-y-1">
			<Label htmlFor={`model-router-${name}`}>{label}</Label>
			<Controller
				control={form.control}
				name={name}
				render={({ field }) => (
					<Select value={String(field.value)} onValueChange={field.onChange} disabled={!canUpdate}>
						<SelectTrigger id={`model-router-${name}`} className="w-full" data-testid={`model-router-${name}`}>
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							{options.map((option) => (
								<SelectItem key={option.value} value={option.value}>
									{option.label}
								</SelectItem>
							))}
						</SelectContent>
					</Select>
				)}
			/>
		</div>
	);

	return (
		<div className="bg-card space-y-4 rounded-sm border p-4" data-testid="model-router-selector-classifier">
			<div className="space-y-0.5">
				<p className="text-sm font-semibold">{t(`${classifier as "targets" | "multi_factor" | "escalate"}.title`)}</p>
				<p className="text-muted-foreground text-sm">{t(`${classifier as "targets" | "multi_factor" | "escalate"}.help`)}</p>
			</div>
			{classifier === "targets" && (
				<div className="grid gap-4 md:grid-cols-2">
					{text("selector.system_one.model", t("model"), t("modelHelp"))}
					{number(
						"selector.system_one.min_confidence",
						t("minConfidence"),
						t("targets.minConfidenceHelp"),
						errors?.system_one?.min_confidence?.message,
					)}
					{number("selector.system_one.timeout_ms", t("timeoutMs"), undefined, undefined, "1")}
					<div className="space-y-1 md:col-span-2">
						<Label htmlFor="model-router-selector-instructions">{t("targets.instructions")}</Label>
						<Textarea
							id="model-router-selector-instructions"
							rows={3}
							disabled={!canUpdate}
							placeholder={t("targets.instructionsPlaceholder")}
							data-testid="model-router-selector-instructions"
							{...form.register("selector.system_one.instructions")}
						/>
					</div>
				</div>
			)}
			{classifier === "multi_factor" && (
				<div className="space-y-4">
					<div className="space-y-1">
						<p className="text-sm font-medium">{t("multi_factor.weights")}</p>
						<p className="text-muted-foreground text-xs">{t("multi_factor.weightsHelp")}</p>
					</div>
					<div className="grid gap-4 md:grid-cols-4">
						{number("selector.multi_factor.weights.quality", t("multi_factor.quality"))}
						{number("selector.multi_factor.weights.cost", t("multi_factor.cost"))}
						{number("selector.multi_factor.weights.latency", t("multi_factor.latency"))}
						{number("selector.multi_factor.weights.load", t("multi_factor.load"))}
					</div>
					<div className="space-y-1">
						<p className="text-sm font-medium">{t("multi_factor.slo")}</p>
						<p className="text-muted-foreground text-xs">{t("multi_factor.sloHelp")}</p>
					</div>
					<div className="grid gap-4 md:grid-cols-3">
						{number("selector.multi_factor.slo.max_latency_ms", t("multi_factor.maxLatency"))}
						{number("selector.multi_factor.slo.max_cost", t("multi_factor.maxCost"))}
						{number("selector.multi_factor.slo.max_inflight", t("multi_factor.maxInflight"), undefined, undefined, "1")}
					</div>
					<div className="grid gap-4 md:grid-cols-3">
						{number(
							"selector.multi_factor.quality_min",
							t("multi_factor.qualityMin"),
							t("multi_factor.qualityMinHelp"),
							errors?.multi_factor?.quality_min?.message,
						)}
						{choice("selector.multi_factor.on_no_candidates", t("multi_factor.onNoCandidates"), [
							{ value: "cheapest", label: t("multi_factor.cheapest") },
							{ value: "first", label: t("multi_factor.first") },
							{ value: "fail", label: t("multi_factor.fail") },
						])}
						{number(
							"selector.multi_factor.expected_output_tokens",
							t("multi_factor.expectedOutputTokens"),
							t("multi_factor.expectedOutputTokensHelp"),
							undefined,
							"1",
						)}
					</div>
				</div>
			)}
			{classifier === "escalate" && (
				<div className="grid gap-4 md:grid-cols-2">
					{choice("selector.escalate.accept", t("escalate.accept"), [
						{ value: "answer_check", label: t("escalate.answerCheck") },
						{ value: "refusal", label: t("escalate.refusal") },
					])}
					{accept === "answer_check" ? (
						number("selector.escalate.gte", t("escalate.gte"), t("escalate.gteHelp"), errors?.escalate?.gte?.message)
					) : (
						<div />
					)}
					{choice("selector.escalate.order", t("escalate.order"), [
						{ value: "listed", label: t("escalate.listed") },
						{ value: "cost", label: t("escalate.cost") },
					])}
					{choice("selector.escalate.on_error", t("escalate.onError"), [
						{ value: "last_attempt", label: t("escalate.lastAttempt") },
						{ value: "fail", label: t("escalate.fail") },
					])}
					{text("selector.escalate.model", t("model"), t("modelHelp"))}
					{number("selector.escalate.timeout_ms", t("timeoutMs"), undefined, undefined, "1")}
					<p className="text-muted-foreground text-xs md:col-span-2">{t("escalate.note")}</p>
				</div>
			)}
			<p className="text-muted-foreground text-xs">{t("candidatesNote")}</p>
		</div>
	);
}
