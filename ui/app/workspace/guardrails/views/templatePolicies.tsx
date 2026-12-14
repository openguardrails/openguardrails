import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import {
	getErrorMessage,
	useGetMyDataKindsQuery,
	useGetPolicyTemplatesQuery,
	useSaveGuardrailPolicyMutation,
	useRenameGuardrailPolicyMutation,
} from "@/lib/store";
import {
	detectOf,
	type GuardrailPolicy,
	type MyDataEntry,
	type MyDataKind,
	POLICY_TEMPLATES,
	type PolicyApplyPoint,
	type PolicyDetector,
	type PolicyTemplate,
	type PolicyTemplateId,
	TEMPLATE_GROUPS,
} from "@/lib/types/guardrailPolicies";
import { Bot, KeyRound, MessageSquareWarning, PencilRuler, Plus, ShieldAlert, UserRoundSearch, X } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { APPLY_POINT_KEY, StreamingWarning } from "./policySheet";
import { ScopeFields } from "./scopeFields";

// i18n keys of the templates (ids are snake_case).
export const TEMPLATE_KEY = {
	customer_service_injection: "injection",
	topic_restriction: "topic",
	secrets_vault: "secretsVault",
	privacy_vault: "privacyVault",
	agent_action: "agentAction",
} as const satisfies Record<PolicyTemplateId, string>;

const GROUP_KEY = { personal_agent: "personalAgent", customer_service: "customerService" } as const;

export const TEMPLATE_ICON: Record<PolicyTemplateId, ReactNode> = {
	customer_service_injection: <ShieldAlert className="size-5" />,
	topic_restriction: <MessageSquareWarning className="size-5" />,
	secrets_vault: <KeyRound className="size-5" />,
	privacy_vault: <UserRoundSearch className="size-5" />,
	agent_action: <Bot className="size-5" />,
};

/** Where the vaults may look: what goes to the model. */
export const VAULT_POINTS: PolicyApplyPoint[] = ["input", "tool_result", "mcp_tool_result"];

/** The policy with its detector replaced (`ngila` writes only its settings). Exported for tests. */
export function withDetect(policy: GuardrailPolicy, kind: PolicyDetector, config: Record<string, unknown>): GuardrailPolicy {
	const clean = Object.fromEntries(Object.entries(config).filter(([, v]) => v !== undefined && !(Array.isArray(v) && v.length === 0)));
	const next = { ...policy };
	if (kind === "ngila") {
		if (Object.keys(clean).length > 0) next.detect = clean;
		else delete next.detect;
	} else {
		next.detect = Object.keys(clean).length > 0 ? { type: kind, ...clean } : kind;
	}
	return next;
}

/** The policy with `point` added or removed, in the canonical order of `points`. Exported for tests. */
export function toggledApply(
	policy: GuardrailPolicy,
	point: PolicyApplyPoint,
	on: boolean,
	points: PolicyApplyPoint[],
): PolicyApplyPoint[] {
	const now = policy.apply_to ?? ["input"];
	const all = [...points, ...now.filter((p) => !points.includes(p))];
	return all.filter((p) => (p === point ? on : now.includes(p)));
}

/** The template a policy was made from, if OpenGuardrails knows it. Exported for tests. */
export function templateOf(policy: GuardrailPolicy): PolicyTemplateId | null {
	return policy.template && (POLICY_TEMPLATES as readonly string[]).includes(policy.template)
		? (policy.template as PolicyTemplateId)
		: null;
}

/** `base`, or `base-2`, `base-3`, … whichever is free. Exported for tests. */
export function freeName(base: string, taken: string[]): string {
	if (!taken.includes(base)) return base;
	for (let i = 2; ; i++) if (!taken.includes(`${base}-${i}`)) return `${base}-${i}`;
}

/** Whether a personal-data entry can be saved: custom values need a stand-in, and no stand-in may equal its value. Exported for tests. */
export function myDataProblem(entries: MyDataEntry[]): boolean {
	return entries.some((e) => {
		const value = e.value.trim();
		const fake = (e.fake ?? "").trim();
		if (!value) return false;
		return (e.kind === "custom" && !fake) || fake.toLowerCase() === value.toLowerCase();
	});
}

/** A template policy being edited, or a new one being made from its template. */
export interface TemplateEditing {
	template: PolicyTemplateId;
	policy: GuardrailPolicy;
	isNew: boolean;
}

/** Who a template is for, when the gateway has not said. */
const fallbackGroup = (id: PolicyTemplateId) =>
	id === "customer_service_injection" || id === "topic_restriction" ? "customer_service" : "personal_agent";

/**
 * New policy: pick a template (grouped by who it is for) or start a custom one.
 * A template opens its own editor with the template's settings and a free name.
 */
export function NewPolicyPicker({
	open,
	onOpenChange,
	names,
	onTemplate,
	onCustom,
}: {
	open: boolean;
	onOpenChange: (open: boolean) => void;
	names: string[];
	onTemplate: (editing: TemplateEditing) => void;
	onCustom: () => void;
}) {
	const { t } = useTranslation("guardrails");
	const templatesQuery = useGetPolicyTemplatesQuery();
	const templates = new Map<string, PolicyTemplate>((templatesQuery.data ?? []).map((tpl) => [tpl.id, tpl]));
	const pick = (id: PolicyTemplateId) => {
		const tpl = templates.get(id);
		if (!tpl) return;
		onOpenChange(false);
		onTemplate({
			template: id,
			policy: { ...tpl.policy, name: freeName(tpl.policy.name, names), template: id, enabled: true },
			isNew: true,
		});
	};
	const card = (key: string, icon: ReactNode, name: string, summary: string, onClick: () => void, disabled: boolean, testId: string) => (
		<button
			key={key}
			type="button"
			disabled={disabled}
			onClick={onClick}
			className="hover:bg-muted/50 flex items-start gap-3 rounded-md border p-3 text-left transition-colors disabled:opacity-50"
			data-testid={testId}
		>
			<div className="text-muted-foreground pt-0.5">{icon}</div>
			<div className="flex flex-col gap-1">
				<span className="text-sm font-medium">{name}</span>
				<span className="text-muted-foreground text-xs">{summary}</span>
			</div>
		</button>
	);
	return (
		<Dialog open={open} onOpenChange={onOpenChange}>
			<DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-2xl" data-testid="guardrail-new-policy">
				<DialogHeader>
					<DialogTitle>{t("policyEditor.createTitle")}</DialogTitle>
					<DialogDescription>{t("templates.pickHelp")}</DialogDescription>
				</DialogHeader>
				<div className="flex flex-col gap-5">
					{TEMPLATE_GROUPS.map((group) => (
						<section key={group} className="flex flex-col gap-2" data-testid={`guardrail-templates-${group}`}>
							<div>
								<h3 className="text-sm font-semibold">{t(`templates.groups.${GROUP_KEY[group]}.title`)}</h3>
								<p className="text-muted-foreground text-xs">{t(`templates.groups.${GROUP_KEY[group]}.description`)}</p>
							</div>
							<div className="grid gap-2 sm:grid-cols-2">
								{POLICY_TEMPLATES.filter((id) => id !== "agent_action" && (templates.get(id)?.group ?? fallbackGroup(id)) === group).map(
									(id) =>
										card(
											id,
											TEMPLATE_ICON[id],
											t(`builtins.${TEMPLATE_KEY[id]}.name`),
											t(`builtins.${TEMPLATE_KEY[id]}.summary`),
											() => pick(id),
											!templates.has(id),
											`guardrail-template-${id}`,
										),
								)}
							</div>
						</section>
					))}
					<section className="flex flex-col gap-2">
						<h3 className="text-sm font-semibold">{t("templates.custom.title")}</h3>
						{card(
							"custom",
							<PencilRuler className="size-5" />,
							t("templates.custom.name"),
							t("templates.custom.summary"),
							() => {
								onOpenChange(false);
								onCustom();
							},
							false,
							"guardrail-new-custom",
						)}
					</section>
				</div>
			</DialogContent>
		</Dialog>
	);
}

export function SwitchRow({
	id,
	label,
	help,
	checked,
	onChange,
}: {
	id: string;
	label: string;
	help?: string;
	checked: boolean;
	onChange: (v: boolean) => void;
}) {
	return (
		<div className="flex items-center justify-between gap-4 rounded-sm border p-3">
			<div className="space-y-0.5">
				<Label htmlFor={id}>{label}</Label>
				{help && <p className="text-muted-foreground text-xs">{help}</p>}
			</div>
			<Switch id={id} checked={checked} onCheckedChange={onChange} data-testid={id} />
		</div>
	);
}

export function TemplateSheet({ editing, names, onClose }: { editing: TemplateEditing | null; names: string[]; onClose: () => void }) {
	const { t } = useTranslation("guardrails");
	const [draft, setDraft] = useState<GuardrailPolicy | null>(editing?.policy ?? null);
	const [error, setError] = useState<string | null>(null);
	const [savePolicy, { isLoading: updating }] = useSaveGuardrailPolicyMutation();
	const [renamePolicy, { isLoading: renaming }] = useRenameGuardrailPolicyMutation();
	const saving = updating || renaming;

	useEffect(() => {
		setDraft(editing?.policy ?? null);
		setError(null);
	}, [editing]);

	const id = editing?.template;
	const key = id ? TEMPLATE_KEY[id] : null;

	const onSave = async () => {
		if (!draft || !editing) return;
		const name = draft.name.trim();
		if (!name) return setError(t("policyEditor.errors.name"));
		if (draft.apply_to?.length === 0) return setError(t("policyEditor.errors.applyTo"));
		const isRename = !editing.isNew && name !== editing.policy.name;
		if ((editing.isNew || isRename) && names.includes(name)) return setError(t("policyEditor.errors.nameTaken"));
		if (draft.threshold !== undefined && (!Number.isFinite(draft.threshold) || draft.threshold < 0 || draft.threshold > 1)) {
			return setError(t("policyEditor.errors.threshold"));
		}
		const rate = draft.sampling_rate ?? 100;
		if (!Number.isFinite(rate) || rate < 0 || rate > 100) return setError(t("policyEditor.errors.sampling"));
		const entries = (detectOf(draft).config.entries as MyDataEntry[] | undefined) ?? [];
		if (id === "privacy_vault" && myDataProblem(entries)) return setError(t("myData.errors.fake"));
		try {
			const policy = { ...draft, name, template: editing.template };
			if (isRename) {
				await renamePolicy({ originalName: editing.policy.name, policy }).unwrap();
			} else {
				await savePolicy(policy).unwrap();
			}
			toast.success(t("policies.saved"));
			onClose();
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	return (
		<Sheet open={!!editing} onOpenChange={(o) => !o && onClose()}>
			<SheetContent
				className="flex w-full flex-col gap-0 overflow-x-hidden p-0 pt-4 sm:max-w-[40rem]"
				data-testid="guardrail-template-sheet"
			>
				{draft && id && key && editing && (
					<>
						<SheetHeader
							className="w-full flex-col items-start gap-1 p-0 py-4"
							headerClassName="mb-0 bg-card sticky -top-4 z-10 px-4 md:px-8"
						>
							<SheetTitle className="font-medium">{t(`builtins.${key}.name`)}</SheetTitle>
							<SheetDescription className="line-clamp-3">{t(`builtins.${key}.details`)}</SheetDescription>
						</SheetHeader>
						<div className="flex flex-1 flex-col gap-6 px-4 pb-8 md:px-8">
							<div className="flex flex-col gap-2">
								<Label htmlFor="template-name">{t("common.name")}</Label>
								<Input
									id="template-name"
									value={draft.name}
									onChange={(e) => setDraft({ ...draft, name: e.target.value })}
									data-testid="guardrail-template-name"
								/>
								{editing.isNew && <p className="text-muted-foreground text-xs">{t("templates.nameHelp")}</p>}
							</div>
							<SwitchRow
								id="builtin-enabled"
								label={t("common.enabled")}
								checked={draft.enabled ?? true}
								onChange={(v) => setDraft({ ...draft, enabled: v })}
							/>
							{(id === "customer_service_injection" || id === "topic_restriction") && (
								<ModelFields id={id} draft={draft} setDraft={setDraft} />
							)}
							{id === "secrets_vault" && <VaultFields draft={draft} setDraft={setDraft} />}
							{id === "privacy_vault" && <MyDataFields draft={draft} setDraft={setDraft} />}

							<ScopeFields idPrefix="template" scope={draft.scope} onChange={(scope) => setDraft({ ...draft, scope })} />
							<div className="flex max-w-48 flex-col gap-2">
								<Label htmlFor="template-sampling">{t("policyEditor.samplingRate")}</Label>
								<Input
									id="template-sampling"
									type="number"
									min={0}
									max={100}
									placeholder="100"
									value={draft.sampling_rate ?? ""}
									onChange={(e) => setDraft({ ...draft, sampling_rate: e.target.value === "" ? undefined : Number(e.target.value) })}
									data-testid="guardrail-template-sampling"
								/>
								<p className="text-muted-foreground text-xs">{t("templates.samplingHelp")}</p>
							</div>
							{error && (
								<p className="text-destructive text-sm" role="alert">
									{error}
								</p>
							)}
						</div>
						<div className="bg-card sticky bottom-0 flex justify-end gap-2 border-t px-4 py-4 md:px-8">
							<Button variant="outline" onClick={onClose}>
								{t("common.cancel")}
							</Button>
							<Button onClick={onSave} disabled={saving} data-testid="guardrail-builtin-save">
								{saving ? t("common.saving") : t("common.save")}
							</Button>
						</div>
					</>
				)}
			</SheetContent>
		</Sheet>
	);
}

interface FieldsProps {
	draft: GuardrailPolicy;
	setDraft: (p: GuardrailPolicy) => void;
}

/** Injection and topic restriction: Ngila on the input, the output if asked for. */
function ModelFields({ id, draft, setDraft }: FieldsProps & { id: "customer_service_injection" | "topic_restriction" }) {
	const { t } = useTranslation("guardrails");
	const { config } = detectOf(draft);
	const checksOutput = (draft.apply_to ?? ["input"]).includes("output");
	const detectors = Array.isArray(config.detectors) ? (config.detectors as string[]) : [];
	const preset = (name: "customerService" | "children") => {
		const rule = t(`builtins.topic.presets.${name}Rule`);
		const withHarmful = name === "children" ? [...new Set([...detectors, "harmful"])] : detectors.filter((d) => d !== "harmful");
		setDraft({ ...withDetect(draft, "ngila", { ...config, detectors: withHarmful }), rule });
	};
	return (
		<>
			{id === "topic_restriction" && (
				<div className="flex flex-col gap-2">
					<Label htmlFor="builtin-rule">{t("builtins.topic.rule")}</Label>
					<div className="flex flex-wrap gap-2">
						<Button
							variant="outline"
							size="sm"
							onClick={() => preset("customerService")}
							data-testid="builtin-topic-preset-customer-service"
						>
							{t("builtins.topic.presets.customerService")}
						</Button>
						<Button variant="outline" size="sm" onClick={() => preset("children")} data-testid="builtin-topic-preset-children">
							{t("builtins.topic.presets.children")}
						</Button>
					</div>
					<Textarea id="builtin-rule" rows={5} value={draft.rule ?? ""} onChange={(e) => setDraft({ ...draft, rule: e.target.value })} />
					<p className="text-muted-foreground text-xs">{t("builtins.topic.ruleHelp")}</p>
					<label className="flex items-center gap-2 text-sm">
						<Checkbox
							checked={detectors.includes("harmful")}
							onCheckedChange={(v) =>
								setDraft(
									withDetect(draft, "ngila", {
										...config,
										detectors: v === true ? [...detectors, "harmful"] : detectors.filter((d) => d !== "harmful"),
									}),
								)
							}
						/>
						{t("builtins.topic.harmful")}
					</label>
				</div>
			)}
			<div className="flex flex-col gap-2">
				<Label htmlFor="builtin-threshold">{t("policyEditor.threshold")}</Label>
				<Input
					id="builtin-threshold"
					type="number"
					min={0}
					max={1}
					step={0.05}
					placeholder="0.5"
					value={draft.threshold ?? ""}
					onChange={(e) => setDraft({ ...draft, threshold: e.target.value === "" ? undefined : Number(e.target.value) })}
				/>
				<p className="text-muted-foreground text-xs">{t("policyEditor.thresholdHelp")}</p>
			</div>
			<SwitchRow
				id="builtin-output"
				label={t("builtins.checkOutput")}
				help={t("builtins.checkOutputHelp")}
				checked={checksOutput}
				onChange={(v) => setDraft({ ...draft, apply_to: toggledApply(draft, "output", v, ["input", "output"]) })}
			/>
			{checksOutput && <StreamingWarning />}
		</>
	);
}

/** Secrets vault: what goes to the model, local first, then Ngila. */
function VaultFields({ draft, setDraft }: FieldsProps) {
	const { t } = useTranslation("guardrails");
	const { kind, config } = detectOf(draft);
	const applyTo = draft.apply_to ?? ["input"];
	return (
		<>
			<div className="flex flex-col gap-2">
				<Label>{t("builtins.vault.where")}</Label>
				<div className="flex flex-col gap-2 rounded-md border p-3">
					{VAULT_POINTS.map((point) => (
						<label key={point} className="flex items-center gap-2 text-sm">
							<Checkbox
								checked={applyTo.includes(point)}
								onCheckedChange={(v) => setDraft({ ...draft, apply_to: toggledApply(draft, point, v === true, VAULT_POINTS) })}
								data-testid={`builtin-vault-apply-${point}`}
							/>
							{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
						</label>
					))}
				</div>
				<p className="text-muted-foreground text-xs">{t("builtins.vault.whereHelp")}</p>
			</div>
			<SwitchRow
				id="builtin-vault-ngila"
				label={t("policyEditor.vaultNgila")}
				help={t("policyEditor.vaultNgilaHelp")}
				checked={config.ngila !== false}
				onChange={(v) => setDraft(withDetect(draft, kind, { ...config, ngila: v }))}
			/>
			<SwitchRow
				id="builtin-vault-restore"
				label={t("policyEditor.restore")}
				help={t("policyEditor.restoreHelp")}
				checked={draft.redact?.restore ?? false}
				onChange={(v) => setDraft({ ...draft, action: "redact", redact: { strategy: "replace", ...draft.redact, restore: v } })}
			/>
		</>
	);
}

/** Privacy vault: the user's own values and their stand-ins. */
function MyDataFields({ draft, setDraft }: FieldsProps) {
	const { t } = useTranslation("guardrails");
	const kindsQuery = useGetMyDataKindsQuery();
	const kinds: MyDataKind[] = kindsQuery.data ?? [];
	const { config } = detectOf(draft);
	const entries: MyDataEntry[] = Array.isArray(config.entries) ? (config.entries as MyDataEntry[]) : [];
	const applyTo = draft.apply_to ?? ["input"];
	const write = (next: MyDataEntry[]) => setDraft({ ...draft, detect: { ...config, type: "my_data", entries: next } });
	const update = (i: number, patch: Partial<MyDataEntry>) => write(entries.map((e, j) => (j === i ? { ...e, ...patch } : e)));
	const defaultOf = (kind: string) => kinds.find((k) => k.id === kind)?.default_fake ?? null;
	return (
		<>
			<section className="flex flex-col gap-3" data-testid="my-data">
				<div>
					<h3 className="text-sm font-semibold">{t("myData.title")}</h3>
					<p className="text-muted-foreground text-xs">{t("myData.help")}</p>
				</div>
				{entries.length === 0 && <p className="text-muted-foreground text-sm">{t("myData.empty")}</p>}
				{entries.map((entry, i) => {
					const fallback = defaultOf(entry.kind);
					return (
						<div key={i} className="grid gap-2 rounded-md border p-3 sm:grid-cols-[10rem_1fr_1fr_auto]" data-testid={`my-data-row-${i}`}>
							<Select value={entry.kind} onValueChange={(kind) => update(i, { kind })}>
								<SelectTrigger aria-label={t("myData.kind")} data-testid={`my-data-kind-${i}`}>
									<SelectValue />
								</SelectTrigger>
								<SelectContent>
									{kinds.map((k) => (
										<SelectItem key={k.id} value={k.id}>
											{t(`myData.kinds.${k.id}`, { defaultValue: k.id })}
										</SelectItem>
									))}
								</SelectContent>
							</Select>
							<Input
								aria-label={t("myData.value")}
								placeholder={t("myData.value")}
								value={entry.value}
								autoComplete="off"
								onChange={(e) => update(i, { value: e.target.value })}
								data-testid={`my-data-value-${i}`}
							/>
							<Input
								aria-label={t("myData.fake")}
								placeholder={fallback ? t("myData.fakeDefault", { value: fallback }) : t("myData.fakeRequired")}
								value={entry.fake ?? ""}
								autoComplete="off"
								onChange={(e) => update(i, { fake: e.target.value })}
								data-testid={`my-data-fake-${i}`}
							/>
							<Button variant="ghost" size="icon" aria-label={t("myData.remove")} onClick={() => write(entries.filter((_, j) => j !== i))}>
								<X className="size-4" />
							</Button>
							<Input
								className="sm:col-span-3 sm:col-start-2"
								aria-label={t("myData.label")}
								placeholder={t("myData.label")}
								value={entry.label ?? ""}
								onChange={(e) => update(i, { label: e.target.value })}
							/>
						</div>
					);
				})}
				<div className="flex flex-wrap gap-2">
					{kinds.map((k) => (
						<Button
							key={k.id}
							variant="outline"
							size="sm"
							onClick={() => write([...entries, { kind: k.id, value: "" }])}
							data-testid={`my-data-add-${k.id}`}
						>
							<Plus className="size-3" />
							{t(`myData.kinds.${k.id}`, { defaultValue: k.id })}
						</Button>
					))}
				</div>
			</section>
			<div className="flex flex-col gap-2">
				<Label>{t("builtins.vault.where")}</Label>
				<div className="flex flex-col gap-2 rounded-md border p-3">
					{VAULT_POINTS.map((point) => (
						<label key={point} className="flex items-center gap-2 text-sm">
							<Checkbox
								checked={applyTo.includes(point)}
								onCheckedChange={(v) => setDraft({ ...draft, apply_to: toggledApply(draft, point, v === true, VAULT_POINTS) })}
								data-testid={`builtin-vault-apply-${point}`}
							/>
							{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
						</label>
					))}
				</div>
			</div>
		</>
	);
}
