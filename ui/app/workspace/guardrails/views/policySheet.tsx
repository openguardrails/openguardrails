import { linesToList } from "./shared";

import { Button } from "@/components/ui/button";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage, useSaveGuardrailPolicyMutation } from "@/lib/store";
import {
	detectOf,
	type GuardrailPolicy,
	MODEL_DETECTORS,
	NGILA_DETECTORS,
	type NgilaDetector,
	POLICY_ACTIONS,
	POLICY_APPLY_POINTS,
	type PolicyAction,
	type PolicyApplyPoint,
	type PolicyDetector,
	type PolicyRedactMode,
	type PolicyRedactStrategy,
	type PolicyScope,
	SELECTABLE_DETECTORS,
	VAULT_DETECTORS,
} from "@/lib/types/guardrailPolicies";
import { AlertTriangle } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { GATEWAY_GROUPS } from "@/lib/types/guardrailPolicies";
import { ScopeFields } from "./scopeFields";

/** `action` left out: the detector decides. */
const DETECTOR_DECIDES = "detector";
type ActionChoice = PolicyAction | typeof DETECTOR_DECIDES;

const STRATEGIES: PolicyRedactStrategy[] = ["replace", "mask", "hash"];
const MODES: PolicyRedactMode[] = ["runtime", "logs_only", "runtime+reversible_logs"];
// i18next reads `+` in keys its own way: name the keys.
const MODE_KEY = {
	runtime: "runtime",
	logs_only: "logsOnly",
	"runtime+reversible_logs": "reversibleLogs",
} as const satisfies Record<PolicyRedactMode, string>;
export const APPLY_POINT_KEY = {
	input: "input",
	output: "output",
	tool_call: "toolCall",
	tool_result: "toolResult",
	mcp_tool_call: "mcpToolCall",
	mcp_tool_result: "mcpToolResult",
} as const satisfies Record<PolicyApplyPoint, string>;
export const ACTION_KEY = {
	hard_block: "hardBlock",
	soft_block: "softBlock",
	redact: "redact",
	detect_only: "detectOnly",
	detector: "detector",
} as const satisfies Record<ActionChoice, string>;
export const DETECTOR_KEY = {
	ngila: "ngila",
	secrets: "secrets",
	privacy: "privacy",
	my_data: "myData",
	regex: "regex",
	agent_action: "agentAction",
	prompt: "prompt",
} as const satisfies Record<PolicyDetector, string>;
const NGILA_KEY = {
	prompt_injection: "promptInjection",
	jailbreak: "jailbreak",
	harmful: "harmful",
	pii: "pii",
	secrets: "secrets",
	hallucination: "hallucination",
	refusal: "refusal",
} as const satisfies Record<NgilaDetector, string>;

/** The editor's state: a policy with its detector taken apart. */
export interface PolicyForm {
	name: string;
	description: string;
	enabled: boolean;
	apply_to: PolicyApplyPoint[];
	detector: PolicyDetector;
	/** The detector's own settings, as the API takes them. */
	config: Record<string, unknown>;
	rule: string;
	action: ActionChoice;
	strategy: PolicyRedactStrategy;
	restore: boolean;
	mode: PolicyRedactMode;
	when: string;
	scope?: PolicyScope;
	sampling_rate?: number;
	timeout_ms?: number;
	threshold?: number;
	max_turns_to_send?: number;
}

export function emptyPolicyForm(): PolicyForm {
	return {
		name: "",
		description: "",
		enabled: true,
		apply_to: ["input"],
		detector: "ngila",
		config: {},
		rule: "",
		action: "hard_block",
		strategy: "replace",
		restore: false,
		mode: "runtime",
		when: "",
	};
}

export function policyToForm(p: GuardrailPolicy): PolicyForm {
	const { kind, config } = detectOf(p);
	return {
		...emptyPolicyForm(),
		name: p.name,
		description: p.description ?? "",
		enabled: p.enabled ?? true,
		apply_to: p.apply_to ?? ["input"],
		detector: kind,
		config,
		rule: p.rule ?? "",
		action: actionChoice(p.action),
		strategy: p.redact?.strategy ?? "replace",
		restore: p.redact?.restore ?? false,
		mode: p.redact?.mode ?? "runtime",
		when: p.when ?? "",
		scope: p.scope,
		sampling_rate: p.sampling_rate,
		timeout_ms: p.timeout_ms,
		threshold: p.threshold,
		max_turns_to_send: p.max_turns_to_send,
	};
}

/** The editor's action for a stored one; an unknown action reads as soft block. */
export function actionChoice(action: string | undefined): ActionChoice {
	if (action === undefined) return DETECTOR_DECIDES;
	return (POLICY_ACTIONS as readonly string[]).includes(action) ? (action as PolicyAction) : "soft_block";
}

/** Whether checking `output` with this detector holds back streamed answers. */
export const holdsBackStreams = (detector: PolicyDetector, applyTo: PolicyApplyPoint[]) =>
	applyTo.includes("tool_call") || (applyTo.includes("output") && MODEL_DETECTORS.includes(detector));

/** The policy the API stores: nothing that only repeats a default. */
export function formToPolicy(f: PolicyForm): GuardrailPolicy {
	const config = Object.fromEntries(
		Object.entries(f.config).filter(([, v]) => !(Array.isArray(v) && v.length === 0) && v !== "" && v != null),
	);
	const p: GuardrailPolicy = { name: f.name.trim(), enabled: f.enabled, apply_to: f.apply_to };
	if (f.description.trim()) p.description = f.description.trim();
	if (f.detector === "ngila") {
		if (Object.keys(config).length > 0) p.detect = config;
		if (f.rule.trim()) p.rule = f.rule.trim();
		if (f.threshold !== undefined) p.threshold = f.threshold;
	} else {
		p.detect = Object.keys(config).length > 0 ? { type: f.detector, ...config } : f.detector;
	}
	if (f.action !== DETECTOR_DECIDES) p.action = f.action;
	if (f.action === "redact") {
		p.redact = { strategy: f.strategy, mode: f.mode };
		if (f.restore) p.redact.restore = true;
	}
	if (f.scope) p.scope = f.scope;
	if (f.when.trim() && f.when.trim() !== "true") p.when = f.when.trim();
	if (f.sampling_rate !== undefined && f.sampling_rate !== 100) p.sampling_rate = f.sampling_rate;
	if (f.timeout_ms !== undefined) p.timeout_ms = f.timeout_ms;
	if (f.max_turns_to_send !== undefined) p.max_turns_to_send = f.max_turns_to_send;
	return p;
}

/** Returns the i18n key of the first validation error, or null. Exported for tests. */
export function validatePolicyForm(f: PolicyForm) {
	if (!f.name.trim()) return "policyEditor.errors.name" as const;
	if (f.apply_to.length === 0) return "policyEditor.errors.applyTo" as const;
	if (f.detector === "prompt" && !(str(f.config.judge_provider) && str(f.config.judge_model) && str(f.config.rule))) {
		return "policyEditor.errors.prompt" as const;
	}
	if (f.detector === "regex" && !f.config.template && linesOf(f.config.patterns).length === 0) return "policyEditor.errors.regex" as const;
	const numbered = f.restore || f.mode === "runtime+reversible_logs";
	if (f.action === "redact" && numbered && f.strategy !== "replace") return "policyEditor.errors.restoreStrategy" as const;
	if (f.action === "redact" && f.restore && f.mode === "logs_only") return "policyEditor.errors.restoreLogsOnly" as const;
	const rate = f.sampling_rate ?? 100;
	if (!Number.isFinite(rate) || rate < 0 || rate > 100) return "policyEditor.errors.sampling" as const;
	if (f.threshold !== undefined && (!Number.isFinite(f.threshold) || f.threshold < 0 || f.threshold > 1)) {
		return "policyEditor.errors.threshold" as const;
	}
	return null;
}

const str = (v: unknown) => (typeof v === "string" ? v.trim() : "");
/** Regex patterns as lines: the editor shows the expressions, the settings of each are kept. */
const linesOf = (patterns: unknown): string[] =>
	Array.isArray(patterns)
		? patterns.map((p) => (p && typeof p === "object" ? str((p as { pattern?: unknown }).pattern) : "")).filter(Boolean)
		: [];

function Field({ label, help, children, htmlFor }: { label: string; help?: string; children: ReactNode; htmlFor?: string }) {
	return (
		<div className="flex flex-col gap-2">
			<Label htmlFor={htmlFor}>{label}</Label>
			{children}
			{help && <p className="text-muted-foreground text-xs">{help}</p>}
		</div>
	);
}

function NumberField({
	id,
	label,
	help,
	value,
	onChange,
	...rest
}: {
	id: string;
	label: string;
	help?: string;
	value: number | undefined;
	onChange: (v: number | undefined) => void;
	min?: number;
	max?: number;
	step?: number;
	placeholder?: string;
}) {
	return (
		<Field label={label} help={help} htmlFor={id}>
			<Input
				id={id}
				type="number"
				value={value ?? ""}
				onChange={(e) => onChange(e.target.value === "" ? undefined : Number(e.target.value))}
				{...rest}
			/>
		</Field>
	);
}

/** Shown when a model checks the output: streamed answers wait for the check. */
export function StreamingWarning() {
	const { t } = useTranslation("guardrails");
	return (
		<Alert data-testid="guardrail-streaming-warning">
			<AlertTriangle className="size-4" />
			<AlertDescription>{t("policyEditor.outputStreamingWarning")}</AlertDescription>
		</Alert>
	);
}

interface Props {
	open: boolean;
	onOpenChange: (open: boolean) => void;
	policy: GuardrailPolicy | null;
	/** Names in use: a new policy of one of them would replace it. */
	names: string[];
}

export function PolicySheet({ open, onOpenChange, policy, names }: Props) {
	const { t } = useTranslation("guardrails");
	const [form, setForm] = useState<PolicyForm>(emptyPolicyForm);
	const [error, setError] = useState<string | null>(null);
	const [savePolicy, { isLoading: saving }] = useSaveGuardrailPolicyMutation();

	useEffect(() => {
		if (open) {
			setForm(policy ? policyToForm(policy) : emptyPolicyForm());
			setError(null);
		}
	}, [open, policy]);

	const set = <K extends keyof PolicyForm>(key: K, value: PolicyForm[K]) => setForm((f) => ({ ...f, [key]: value }));
	const setConfig = (key: string, value: unknown) => setForm((f) => ({ ...f, config: { ...f.config, [key]: value } }));
	const toggleApply = (point: PolicyApplyPoint, on: boolean) =>
		set(
			"apply_to",
			POLICY_APPLY_POINTS.filter((p) => (p === point ? on : form.apply_to.includes(p))),
		);
	const ngilaDetectors = Array.isArray(form.config.detectors) ? (form.config.detectors as string[]) : [];
	const toggleNgila = (name: NgilaDetector, on: boolean) =>
		setConfig(
			"detectors",
			NGILA_DETECTORS.filter((d) => (d === name ? on : ngilaDetectors.includes(d))),
		);
	const setPatterns = (text: string) => {
		const before = Array.isArray(form.config.patterns) ? (form.config.patterns as { pattern?: string }[]) : [];
		setConfig(
			"patterns",
			linesToList(text).map((pattern) => before.find((p) => p?.pattern === pattern) ?? { pattern }),
		);
	};

	const onSave = async () => {
		const invalid = validatePolicyForm(form);
		if (invalid) {
			setError(t(invalid));
			return;
		}
		if (!policy && names.includes(form.name.trim())) {
			setError(t("policyEditor.errors.nameTaken"));
			return;
		}
		setError(null);
		try {
			await savePolicy(formToPolicy(form)).unwrap();
			toast.success(t("policies.saved"));
			onOpenChange(false);
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	return (
		<Sheet open={open} onOpenChange={onOpenChange}>
			<SheetContent className="flex w-full flex-col gap-0 overflow-x-hidden p-0 pt-4 sm:max-w-[40rem]" data-testid="guardrail-policy-sheet">
				<SheetHeader className="w-full flex-col items-start gap-1 p-0 py-4" headerClassName="mb-0 bg-card sticky -top-4 z-10 px-4 md:px-8">
					<SheetTitle className="font-medium">{policy ? t("policyEditor.editTitle") : t("policyEditor.createTitle")}</SheetTitle>
					<SheetDescription className="line-clamp-2">{t("policyEditor.subtitle")}</SheetDescription>
				</SheetHeader>
				<div className="flex flex-1 flex-col gap-6 px-4 pb-8 md:px-8">
					<Field label={t("common.name")} htmlFor="policy-name">
						<Input
							id="policy-name"
							value={form.name}
							disabled={!!policy}
							placeholder={t("policyEditor.namePlaceholder")}
							onChange={(e) => set("name", e.target.value)}
							data-testid="guardrail-policy-name"
						/>
					</Field>
					<Field label={t("common.description")} htmlFor="policy-description">
						<Input id="policy-description" value={form.description} onChange={(e) => set("description", e.target.value)} />
					</Field>
					<div className="flex items-center justify-between gap-4 rounded-sm border p-3">
						<Label htmlFor="policy-enabled">{t("common.enabled")}</Label>
						<Switch id="policy-enabled" checked={form.enabled} onCheckedChange={(v) => set("enabled", v)} />
					</div>

					{/* Where */}
					<section className="flex flex-col gap-3">
						<div>
							<h3 className="text-sm font-semibold">{t("policyEditor.where")}</h3>
							<p className="text-muted-foreground text-xs">{t("policyEditor.whereHelp")}</p>
						</div>
						<div className="grid gap-3 sm:grid-cols-2">
							{GATEWAY_GROUPS.map((g) => (
								<div key={g.key} className="flex flex-col gap-2 rounded-md border p-3">
									<span className="text-muted-foreground text-xs font-medium uppercase">{t(`policyEditor.groups.${g.key}`)}</span>
									{g.points.map((point) => (
										<label key={point} className="flex items-center gap-2 text-sm">
											<Checkbox
												checked={form.apply_to.includes(point)}
												onCheckedChange={(v) => toggleApply(point, v === true)}
												data-testid={`guardrail-policy-apply-${point}`}
											/>
											{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
										</label>
									))}
								</div>
							))}
						</div>
						{holdsBackStreams(form.detector, form.apply_to) && <StreamingWarning />}
					</section>

					{/* What */}
					<section className="flex flex-col gap-3">
						<div>
							<h3 className="text-sm font-semibold">{t("policyEditor.what")}</h3>
							<p className="text-muted-foreground text-xs">{t("policyEditor.whatHelp")}</p>
						</div>
						<Select
							value={form.detector}
							onValueChange={(v) =>
								setForm((f) => ({
									...f,
									detector: v as PolicyDetector,
									// The vaults ask Ngila too unless told not to.
									config: VAULT_DETECTORS.includes(v as PolicyDetector) ? { ngila: true } : {},
									rule: "",
									threshold: undefined,
								}))
							}
						>
							<SelectTrigger className="w-full" data-testid="guardrail-policy-detector">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								{[...SELECTABLE_DETECTORS, ...(SELECTABLE_DETECTORS.includes(form.detector) ? [] : [form.detector])].map((d) => (
									<SelectItem key={d} value={d}>
										{t(`detectors.${DETECTOR_KEY[d]}`)}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
						<p className="text-muted-foreground text-xs">{t(`detectorHelp.${DETECTOR_KEY[form.detector]}`)}</p>

						{form.detector === "ngila" && (
							<>
								<Field label={t("policyEditor.rule")} help={t("policyEditor.ruleHelp")} htmlFor="policy-rule">
									<Textarea
										id="policy-rule"
										rows={2}
										value={form.rule}
										placeholder={t("policyEditor.rulePlaceholder")}
										onChange={(e) => set("rule", e.target.value)}
										data-testid="guardrail-policy-rule"
									/>
								</Field>
								<Field label={t("policyEditor.looksFor")} help={t("policyEditor.looksForHelp")}>
									<div className="grid gap-2 sm:grid-cols-2">
										{NGILA_DETECTORS.map((d) => (
											<label key={d} className="flex items-center gap-2 text-sm">
												<Checkbox checked={ngilaDetectors.includes(d)} onCheckedChange={(v) => toggleNgila(d, v === true)} />
												{t(`ngilaDetectors.${NGILA_KEY[d]}`)}
											</label>
										))}
									</div>
								</Field>
								<NumberField
									id="policy-threshold"
									label={t("policyEditor.threshold")}
									help={t("policyEditor.thresholdHelp")}
									value={form.threshold}
									onChange={(v) => set("threshold", v)}
									min={0}
									max={1}
									step={0.05}
									placeholder="0.5"
								/>
							</>
						)}
						{VAULT_DETECTORS.includes(form.detector) && (
							<div className="flex items-start gap-3">
								<Switch
									id="policy-vault-ngila"
									checked={form.config.ngila !== false}
									onCheckedChange={(v) => setConfig("ngila", v)}
									data-testid="guardrail-policy-vault-ngila"
								/>
								<div className="flex flex-col gap-1">
									<Label htmlFor="policy-vault-ngila">{t("policyEditor.vaultNgila")}</Label>
									<p className="text-muted-foreground text-xs">{t("policyEditor.vaultNgilaHelp")}</p>
								</div>
							</div>
						)}
						{form.detector === "regex" && (
							<>
								<label className="flex items-center gap-2 text-sm">
									<Checkbox
										checked={form.config.template === "pii"}
										onCheckedChange={(v) => setConfig("template", v === true ? "pii" : undefined)}
									/>
									{t("policyEditor.piiTemplate")}
								</label>
								<Field label={t("policyEditor.patterns")} help={t("common.onePerLine")} htmlFor="policy-patterns">
									<Textarea
										id="policy-patterns"
										rows={4}
										className="font-mono text-sm"
										spellCheck={false}
										value={linesOf(form.config.patterns).join("\n")}
										onChange={(e) => setPatterns(e.target.value)}
									/>
								</Field>
							</>
						)}
						{form.detector === "prompt" && (
							<>
								<div className="grid gap-4 sm:grid-cols-2">
									<Field label={t("policyEditor.judgeProvider")} htmlFor="policy-judge-provider">
										<Input
											id="policy-judge-provider"
											value={str(form.config.judge_provider)}
											onChange={(e) => setConfig("judge_provider", e.target.value)}
										/>
									</Field>
									<Field label={t("policyEditor.judgeModel")} htmlFor="policy-judge-model">
										<Input
											id="policy-judge-model"
											value={str(form.config.judge_model)}
											onChange={(e) => setConfig("judge_model", e.target.value)}
										/>
									</Field>
								</div>
								<Field label={t("policyEditor.rule")} htmlFor="policy-judge-rule">
									<Textarea
										id="policy-judge-rule"
										rows={2}
										value={typeof form.config.rule === "string" ? form.config.rule : ""}
										onChange={(e) => setConfig("rule", e.target.value)}
									/>
								</Field>
							</>
						)}
					</section>

					{/* Then */}

					<section className="flex flex-col gap-3">
						<div>
							<h3 className="text-sm font-semibold">{t("policyEditor.then")}</h3>
							<p className="text-muted-foreground text-xs">{t("policyEditor.thenHelp")}</p>
						</div>
						<Select value={form.action} onValueChange={(v) => set("action", v as ActionChoice)}>
							<SelectTrigger className="w-full" data-testid="guardrail-policy-action">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								{[...POLICY_ACTIONS, DETECTOR_DECIDES as ActionChoice].map((a) => (
									<SelectItem key={a} value={a}>
										{t(`actions.${ACTION_KEY[a]}`)}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
						<p className="text-muted-foreground text-xs">{t(`actionHelp.${ACTION_KEY[form.action]}`)}</p>

						{form.action === "redact" && (
							<div className="flex flex-col gap-4 rounded-md border p-3">
								<div className="grid gap-4 sm:grid-cols-2">
									<Field label={t("policyEditor.strategy")}>
										<Select value={form.strategy} onValueChange={(v) => set("strategy", v as PolicyRedactStrategy)}>
											<SelectTrigger className="w-full">
												<SelectValue />
											</SelectTrigger>
											<SelectContent>
												{STRATEGIES.map((s) => (
													<SelectItem key={s} value={s}>
														{t(`redactStrategy.${s}`)}
													</SelectItem>
												))}
											</SelectContent>
										</Select>
									</Field>
									<Field label={t("policyEditor.mode")}>
										<Select value={form.mode} onValueChange={(v) => set("mode", v as PolicyRedactMode)}>
											<SelectTrigger className="w-full">
												<SelectValue />
											</SelectTrigger>
											<SelectContent>
												{MODES.map((m) => (
													<SelectItem key={m} value={m}>
														{t(`redactMode.${MODE_KEY[m]}`)}
													</SelectItem>
												))}
											</SelectContent>
										</Select>
									</Field>
								</div>
								<div className="flex items-start gap-3">
									<Switch id="policy-restore" checked={form.restore} onCheckedChange={(v) => set("restore", v)} />
									<div className="flex flex-col gap-1">
										<Label htmlFor="policy-restore">{t("policyEditor.restore")}</Label>
										<p className="text-muted-foreground text-xs">{t("policyEditor.restoreHelp")}</p>
									</div>
								</div>
							</div>
						)}
					</section>

					<ScopeFields idPrefix="policy" scope={form.scope} onChange={(scope) => set("scope", scope)} />

					{/* Fine print */}
					<section className="flex flex-col gap-3">
						<h3 className="text-sm font-semibold">{t("policyEditor.advanced")}</h3>
						<Field label={t("policyEditor.when")} help={t("policyEditor.whenHelp")} htmlFor="policy-when">
							<Input
								id="policy-when"
								className="font-mono text-sm"
								spellCheck={false}
								value={form.when}
								// i18n-ignore: a CEL example, code in every language
								placeholder="team == 'support' && tool_name == 'Bash'"
								onChange={(e) => set("when", e.target.value)}
							/>
						</Field>
						<div className="grid gap-4 sm:grid-cols-3">
							<NumberField
								id="policy-sampling"
								label={t("policyEditor.samplingRate")}
								value={form.sampling_rate}
								onChange={(v) => set("sampling_rate", v)}
								min={0}
								max={100}
								placeholder="100"
							/>
							<NumberField
								id="policy-timeout"
								label={t("policyEditor.timeoutMs")}
								value={form.timeout_ms}
								onChange={(v) => set("timeout_ms", v)}
								min={0}
								placeholder="60000"
							/>
							<NumberField
								id="policy-turns"
								label={t("policyEditor.maxTurns")}
								value={form.max_turns_to_send}
								onChange={(v) => set("max_turns_to_send", v)}
								min={0}
							/>
						</div>
					</section>

					{error && (
						<p className="text-destructive text-sm" role="alert" data-testid="guardrail-policy-error">
							{error}
						</p>
					)}
				</div>
				<div className="bg-card sticky bottom-0 flex justify-end gap-2 border-t px-4 py-4 md:px-8">
					<Button variant="outline" onClick={() => onOpenChange(false)}>
						{t("common.cancel")}
					</Button>
					<Button onClick={onSave} disabled={saving} data-testid="guardrail-policy-save">
						{saving ? t("common.saving") : t("common.save")}
					</Button>
				</div>
			</SheetContent>
		</Sheet>
	);
}
