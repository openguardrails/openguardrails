import PageTitle from "@/components/pageTitle";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useGetIdentityConfigQuery, useGetRolesQuery, useUpdateIdentityConfigMutation, useVerifyIdentityMutation } from "@enterprise/lib/store/apis/orgApi";
import { IdentityMappingSection, IdentityReconcileSection, ScimProvisioningSection } from "@/components/identity/identitySyncSections";
import { ProviderPresetSelect, providerFields } from "@/components/identity/providerPresets";
import type { IdentityMappingSettings } from "@/lib/types/identity";
import { Copy } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Section, attempt } from "../org/shared";

const NO_DEFAULT_ROLE = "__none__";

/**
 * Single sign-on with an OIDC identity provider: provider presets, attribute mapping rules,
 * SCIM provisioning and reconcile.
 */
export default function SCIMView() {
	const { t } = useTranslation("org");
	const canUpdate = useRbac(RbacResource.UserProvisioning, RbacOperation.Update);
	const { data, isLoading } = useGetIdentityConfigQuery();
	const { data: roles } = useGetRolesQuery();
	const [enabled, setEnabled] = useState(false);
	const [provider, setProvider] = useState("generic");
	const [cfg, setCfg] = useState<IdentityMappingSettings>({});
	const [scimEnabled, setScimEnabled] = useState(false);
	const [defaultRoleId, setDefaultRoleId] = useState<string | null>(null);
	const [save, { isLoading: saving }] = useUpdateIdentityConfigMutation();
	const [verify, { isLoading: verifying }] = useVerifyIdentityMutation();
	const { copy } = useCopyToClipboard();

	useEffect(() => {
		if (!data) return;
		setEnabled(data.enabled);
		setProvider(data.provider || "generic");
		setCfg(data.config ?? {});
		setScimEnabled(!!data.scim?.enabled);
		setDefaultRoleId(data.default_role_id ?? null);
	}, [data]);

	if (isLoading) return null;
	const set = (patch: Partial<IdentityMappingSettings>) => setCfg({ ...cfg, ...patch });
	const field = (k: keyof IdentityMappingSettings & string, opts?: { secret?: boolean; placeholder?: string }) => (
		<div className="space-y-1" key={k}>
			<Label htmlFor={`idp-${k}`}>{t(`identity.fields.${k}` as "identity.fields.clientId")}</Label>
			<Input
				id={`idp-${k}`}
				type={opts?.secret ? "password" : "text"}
				value={(cfg[k] as string | undefined) ?? ""}
				placeholder={opts?.placeholder}
				disabled={!canUpdate}
				autoComplete="off"
				onChange={(e) => set({ [k]: e.target.value || undefined })}
			/>
		</div>
	);
	const body = { enabled, provider, config: cfg, scim_enabled: scimEnabled, default_role_id: defaultRoleId };
	const connectionFields = providerFields(provider);

	return (
		<div className="mx-auto w-full max-w-4xl space-y-6" data-testid="identity-settings">
			<PageTitle title={t("identity.title")}>{t("identity.description")}</PageTitle>
			<Section
				title={t("identity.sections.provider")}
				action={
					<div className="flex items-center gap-2">
						<Switch id="idp-enabled" checked={enabled} disabled={!canUpdate} onCheckedChange={setEnabled} />
						<Label htmlFor="idp-enabled">{t("identity.enableSso")}</Label>
					</div>
				}
			>
				<div className="grid grid-cols-1 gap-4 md:grid-cols-2">
					<ProviderPresetSelect value={provider} onChange={setProvider} disabled={!canUpdate} />
					{field("clientId")}
					{field("clientSecret", { secret: true })}
					{connectionFields.map((k) => field(k))}
					{field("scopes", { placeholder: "openid profile email groups" })}
					<div className="space-y-1">
						<Label>{t("identity.callbackUrl")}</Label>
						<div className="flex gap-2">
							<Input readOnly value={data?.callback_url ?? ""} />
							<Button variant="outline" size="icon" aria-label={t("actions.copy")} onClick={() => copy(data?.callback_url ?? "")}>
								<Copy className="h-4 w-4" />
							</Button>
						</div>
					</div>
				</div>
				{data?.issuer && <p className="text-muted-foreground mt-3 text-xs">{t("identity.issuer", { issuer: data.issuer })}</p>}
			</Section>

			<Section title={t("identity.sections.signIn")}>
				<div className="grid grid-cols-1 gap-4 md:grid-cols-3">
					<div className="space-y-1">
						<Label>{t("identity.fields.defaultRole")}</Label>
						<Select
							value={defaultRoleId ?? NO_DEFAULT_ROLE}
							disabled={!canUpdate}
							onValueChange={(v) => setDefaultRoleId(v === NO_DEFAULT_ROLE ? null : v)}
						>
							<SelectTrigger aria-label={t("identity.fields.defaultRole")} data-testid="identity-default-role">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								<SelectItem value={NO_DEFAULT_ROLE}>{t("identity.defaultRoleNone")}</SelectItem>
								{(roles?.roles ?? []).map((r) => (
									<SelectItem key={r.id} value={r.id}>
										{r.name}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
					</div>
					{field("userIdField", { placeholder: "sub" })}
					{field("minSessionDuration", { placeholder: "30m" })}
				</div>
				<p className="text-muted-foreground mt-3 text-xs">{t("identity.defaultRoleHint")}</p>
			</Section>

			<IdentityMappingSection cfg={cfg} set={set} field={field} disabled={!canUpdate} />
			<ScimProvisioningSection data={data} cfg={cfg} set={set} scimEnabled={scimEnabled} setScimEnabled={setScimEnabled} disabled={!canUpdate} />

			<div className="flex justify-end gap-2">
				<Button variant="outline" disabled={verifying} onClick={() => attempt(() => verify(body).unwrap(), t("identity.verified"))}>
					{t("identity.verify")}
				</Button>
				<Button disabled={!canUpdate || saving} onClick={() => attempt(() => save(body).unwrap(), t("identity.saved"))} data-testid="identity-save-btn">
					{t("actions.save")}
				</Button>
			</div>

			<IdentityReconcileSection disabled={!canUpdate} />
		</div>
	);
}
