// Data access control (DAC): which records a role's permissions reach — its own, its
// teams', business units', customers', or all.
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import type { DacScope } from "@enterprise/lib/types/org";
import { useTranslation } from "react-i18next";

export const DAC_SCOPES: DacScope[] = ["own-data", "team-data", "business-unit-data", "customer-data", "all-data"];
const INHERIT = "__inherit__";

/** The role's data access scope. */
export function RoleDataAccessField({
	value,
	onChange,
	disabled,
}: {
	value: DacScope;
	onChange: (v: DacScope) => void;
	disabled?: boolean;
}) {
	const { t } = useTranslation("org");
	return (
		<div className="space-y-1">
			<Label>{t("rbac.fields.dac")}</Label>
			<Select value={value} onValueChange={(v) => onChange(v as DacScope)} disabled={disabled}>
				<SelectTrigger aria-label={t("rbac.fields.dac")}>
					<SelectValue />
				</SelectTrigger>
				<SelectContent>
					{DAC_SCOPES.map((s) => (
						<SelectItem key={s} value={s}>
							{t(`rbac.scopes.${s}`)}
						</SelectItem>
					))}
				</SelectContent>
			</Select>
			<p className="text-muted-foreground text-xs">{t("rbac.dacHint")}</p>
		</div>
	);
}

/** One resource's scope override; `undefined` inherits the role's scope. */
export function ResourceDataAccessSelect({
	resource,
	value,
	onChange,
	disabled,
}: {
	resource: string;
	value: DacScope | undefined;
	onChange: (v: DacScope | undefined) => void;
	disabled?: boolean;
}) {
	const { t } = useTranslation("org");
	return (
		<Select value={value ?? INHERIT} disabled={disabled} onValueChange={(v) => onChange(v === INHERIT ? undefined : (v as DacScope))}>
			<SelectTrigger className="h-8 w-40" aria-label={t("rbac.scopeFor", { name: resource })}>
				<SelectValue />
			</SelectTrigger>
			<SelectContent>
				<SelectItem value={INHERIT}>{t("rbac.inherit")}</SelectItem>
				{DAC_SCOPES.map((s) => (
					<SelectItem key={s} value={s}>
						{t(`rbac.scopes.${s}`)}
					</SelectItem>
				))}
			</SelectContent>
		</Select>
	);
}
