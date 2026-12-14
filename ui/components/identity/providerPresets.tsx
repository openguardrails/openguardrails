// Identity provider presets beyond generic OIDC (Okta, Entra ID, Keycloak, ...): the
// provider list and the connection fields each one asks for.
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import type { IdentityProviderSettings } from "@enterprise/lib/types/org";
import { useTranslation } from "react-i18next";

export const IDENTITY_PROVIDERS = ["okta", "entra", "keycloak", "zitadel", "google", "auth0", "generic"] as const;

/** Provider-specific connection fields, beyond client id and secret. */
const PROVIDER_FIELDS: Record<string, Array<keyof IdentityProviderSettings & string>> = {
	okta: ["issuerUrl", "audience"],
	entra: ["tenantId", "cloud"],
	keycloak: ["serverUrl", "realm"],
	zitadel: ["domain"],
	google: ["domain"],
	auth0: ["domain", "audience"],
	generic: ["issuerUrl", "audience"],
};

export function providerFields(provider: string): Array<keyof IdentityProviderSettings & string> {
	return PROVIDER_FIELDS[provider] ?? PROVIDER_FIELDS.generic;
}

export function ProviderPresetSelect({ value, onChange, disabled }: { value: string; onChange: (v: string) => void; disabled?: boolean }) {
	const { t } = useTranslation("org");
	return (
		<div className="space-y-1">
			<Label>{t("identity.fields.provider")}</Label>
			<Select value={value} onValueChange={onChange} disabled={disabled}>
				<SelectTrigger aria-label={t("identity.fields.provider")}>
					<SelectValue />
				</SelectTrigger>
				<SelectContent>
					{IDENTITY_PROVIDERS.map((p) => (
						<SelectItem key={p} value={p}>
							{t(`identity.providers.${p}`)}
						</SelectItem>
					))}
				</SelectContent>
			</Select>
		</div>
	);
}
