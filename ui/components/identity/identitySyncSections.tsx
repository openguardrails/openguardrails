// Identity sync: claim-to-role/team mapping rules, SCIM provisioning and its token, and
// preview/reconcile of the rules over existing users.
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { Section, attempt } from "@enterprise/components/org/shared";
import type { IdentityConfig } from "@enterprise/lib/types/org";
import { useCreateScimTokenMutation, usePreviewIdentitySyncMutation, useReconcileIdentityMutation } from "@/lib/store/apis/organizationApi";
import type { IdentityMappingSettings, IdentityPreview, IdentityRule } from "@/lib/types/identity";
import { Copy, Plus, Trash2 } from "lucide-react";
import { type ReactNode, useState } from "react";
import { useTranslation } from "react-i18next";

const MAPPINGS = [
	{ key: "attributeRoleMappings", target: "role" },
	{ key: "attributeTeamMappings", target: "team" },
	{ key: "attributeBusinessUnitMappings", target: "businessUnit" },
	{ key: "attributeAccessProfileMappings", target: "accessProfile" },
] as const;

interface SettingsProps {
	cfg: IdentityMappingSettings;
	set: (patch: Partial<IdentityMappingSettings>) => void;
	/** Renders one text field of the provider settings (the core view owns the field look). */
	field: (k: keyof IdentityMappingSettings & string, opts?: { placeholder?: string }) => ReactNode;
	disabled: boolean;
}

/** Group/role claims and the attribute mapping rules. */
export function IdentityMappingSection({ cfg, set, field, disabled }: SettingsProps) {
	const { t } = useTranslation("org");
	return (
		<>
			<Section title={t("identity.sections.claimMapping")}>
				<div className="grid grid-cols-1 gap-4 md:grid-cols-3">
					{field("teamIdsField", { placeholder: "groups" })}
					{field("rolesField", { placeholder: "roles" })}
					<div className="space-y-1">
						<Label>{t("identity.fields.roleResolutionStrategy")}</Label>
						<Select
							value={cfg.roleResolutionStrategy ?? "highestPermissionCount"}
							disabled={disabled}
							onValueChange={(v) => set({ roleResolutionStrategy: v })}
						>
							<SelectTrigger aria-label={t("identity.fields.roleResolutionStrategy")}>
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								<SelectItem value="highestPermissionCount">{t("identity.strategy.highest")}</SelectItem>
								<SelectItem value="order">{t("identity.strategy.order")}</SelectItem>
							</SelectContent>
						</Select>
					</div>
				</div>
			</Section>
			<Section title={t("identity.sections.mappings")}>
				<p className="text-muted-foreground mb-3 text-xs">{t("identity.mappingsHint")}</p>
				<div className="space-y-5">
					{MAPPINGS.map(({ key, target }) => (
						<RuleList
							key={key}
							title={t(`identity.mappings.${target}`)}
							target={target}
							rules={cfg[key] ?? []}
							disabled={disabled}
							onChange={(rules) => set({ [key]: rules })}
						/>
					))}
				</div>
			</Section>
		</>
	);
}

/** SCIM provisioning: on/off, base URL, bearer token, where memberships come from. */
export function ScimProvisioningSection({
	data,
	cfg,
	set,
	scimEnabled,
	setScimEnabled,
	disabled,
}: Omit<SettingsProps, "field"> & { data?: IdentityConfig; scimEnabled: boolean; setScimEnabled: (v: boolean) => void }) {
	const { t } = useTranslation("org");
	const [token, setToken] = useState<string | null>(null);
	const [rotate] = useCreateScimTokenMutation();
	const { copy } = useCopyToClipboard();
	return (
		<Section
			title={t("identity.sections.scim")}
			action={
				<div className="flex items-center gap-2">
					<Switch id="scim-enabled" checked={scimEnabled} disabled={disabled} onCheckedChange={setScimEnabled} />
					<Label htmlFor="scim-enabled">{t("identity.enableScim")}</Label>
				</div>
			}
		>
			<div className="space-y-4">
				<div className="space-y-1">
					<Label>{t("identity.scimBaseUrl")}</Label>
					<div className="flex gap-2">
						<Input readOnly value={data?.scim?.base_url ?? ""} />
						<Button variant="outline" size="icon" aria-label={t("actions.copy")} onClick={() => copy(data?.scim?.base_url ?? "")}>
							<Copy className="h-4 w-4" />
						</Button>
					</div>
				</div>
				<div className="flex flex-wrap items-center gap-3">
					{data?.scim?.token_set ? (
						<Badge variant="outline">{t("identity.tokenSet", { prefix: data.scim.token_prefix ?? "" })}</Badge>
					) : (
						<Badge variant="secondary">{t("identity.noToken")}</Badge>
					)}
					<Button
						size="sm"
						variant="outline"
						disabled={disabled}
						onClick={() => attempt(async () => setToken((await rotate().unwrap()).token))}
					>
						{data?.scim?.token_set ? t("identity.rotateToken") : t("identity.createToken")}
					</Button>
				</div>
				{token && (
					<div className="bg-muted space-y-1 rounded p-3">
						<p className="text-xs">{t("identity.tokenOnce")}</p>
						<div className="flex gap-2">
							<code className="flex-1 font-mono text-xs break-all" data-testid="scim-token-value">
								{token}
							</code>
							<Button variant="ghost" size="icon" aria-label={t("actions.copy")} onClick={() => copy(token)}>
								<Copy className="h-4 w-4" />
							</Button>
						</div>
					</div>
				)}
				<div className="space-y-1">
					<Label>{t("identity.fields.claimsSyncMode")}</Label>
					<Select
						value={cfg.claimsSyncMode ?? "both"}
						disabled={disabled || !scimEnabled}
						onValueChange={(v) => set({ claimsSyncMode: v as "both" | "scim" })}
					>
						<SelectTrigger className="w-72" aria-label={t("identity.fields.claimsSyncMode")}>
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							<SelectItem value="both">{t("identity.syncMode.both")}</SelectItem>
							<SelectItem value="scim">{t("identity.syncMode.scim")}</SelectItem>
						</SelectContent>
					</Select>
				</div>
			</div>
		</Section>
	);
}

/** Preview, then apply, the saved mapping rules to every synced user. */
export function IdentityReconcileSection({ disabled }: { disabled: boolean }) {
	const { t } = useTranslation("org");
	const [keepMissing, setKeepMissing] = useState(true);
	const [preview, setPreview] = useState<IdentityPreview | null>(null);
	const [runPreview, { isLoading: previewing }] = usePreviewIdentitySyncMutation();
	const [reconcile, { isLoading: reconciling }] = useReconcileIdentityMutation();
	return (
		<Section title={t("identity.sections.reconcile")}>
			<p className="text-muted-foreground mb-3 text-xs">{t("identity.reconcileHint")}</p>
			<div className="flex flex-wrap items-center gap-3">
				<div className="flex items-center gap-2">
					<Checkbox id="keep-missing" checked={keepMissing} onCheckedChange={(v) => setKeepMissing(v === true)} />
					<Label htmlFor="keep-missing">{t("identity.keepMissing")}</Label>
				</div>
				<Button
					size="sm"
					variant="outline"
					disabled={previewing}
					onClick={() => attempt(async () => setPreview(await runPreview({ keep_missing: keepMissing }).unwrap()))}
				>
					{t("identity.preview")}
				</Button>
				<Button
					size="sm"
					disabled={disabled || reconciling || !preview}
					onClick={() =>
						attempt(async () => {
							const r = await reconcile({ keep_missing: keepMissing }).unwrap();
							setPreview(null);
							return r;
						}, t("identity.reconciled"))
					}
				>
					{t("identity.reconcile")}
				</Button>
			</div>
			{preview && (
				<div className="mt-3 space-y-2 text-sm">
					<p>
						{t("identity.previewSummary", {
							considered: preview.users_considered,
							changing: preview.users_changing,
							skipped: preview.users_skipped,
						})}
					</p>
					{preview.sample.length > 0 && (
						<pre className="bg-muted max-h-72 overflow-auto rounded p-2 text-xs">{JSON.stringify(preview.sample, null, 2)}</pre>
					)}
				</div>
			)}
		</Section>
	);
}

function RuleList({
	title,
	target,
	rules,
	onChange,
	disabled,
}: {
	title: string;
	target: "role" | "team" | "businessUnit" | "accessProfile";
	rules: IdentityRule[];
	onChange: (r: IdentityRule[]) => void;
	disabled: boolean;
}) {
	const { t } = useTranslation("org");
	const setRule = (i: number, patch: Partial<IdentityRule>) => onChange(rules.map((r, j) => (j === i ? { ...r, ...patch } : r)));
	return (
		<div className="space-y-2">
			<div className="flex items-center justify-between">
				<Label>{title}</Label>
				<Button
					size="sm"
					variant="ghost"
					disabled={disabled}
					onClick={() => onChange([...rules, { attribute: "groups", value: "", [target]: "" }])}
				>
					<Plus className="h-4 w-4" />
					{t("identity.addRule")}
				</Button>
			</div>
			{rules.map((r, i) => (
				<div key={i} className="grid grid-cols-[1fr_1fr_1fr_auto] items-center gap-2">
					<Input
						aria-label={t("identity.rule.attribute")}
						placeholder={t("identity.rule.attribute")}
						value={r.attribute}
						disabled={disabled}
						onChange={(e) => setRule(i, { attribute: e.target.value })}
					/>
					<Input
						aria-label={t("identity.rule.value")}
						placeholder={t("identity.rule.value")}
						value={r.value}
						disabled={disabled}
						onChange={(e) => setRule(i, { value: e.target.value })}
					/>
					<Input
						aria-label={t(`identity.mappings.${target}`)}
						placeholder={t(`identity.rule.target.${target}`)}
						value={(r[target] as string | undefined) ?? ""}
						disabled={disabled}
						onChange={(e) => setRule(i, { [target]: e.target.value })}
					/>
					<Button
						variant="ghost"
						size="icon"
						disabled={disabled}
						aria-label={t("actions.remove")}
						onClick={() => onChange(rules.filter((_, j) => j !== i))}
					>
						<Trash2 className="h-4 w-4" />
					</Button>
				</div>
			))}
		</div>
	);
}
