import { Badge } from "@/components/ui/badge";
import { EntityAssociationSelect, type EntityOption } from "@/components/ui/entityAssociationSelect";
import { Label } from "@/components/ui/label";
import { useGetCustomersQuery, useGetTeamsQuery, useGetVirtualKeysQuery } from "@/lib/store";
import { type PolicyScope, SCOPE_DIMENSIONS, type ScopeDimension } from "@/lib/types/guardrailPolicies";
import { useMemo } from "react";
import { useTranslation } from "react-i18next";

const ENTITY = {
	virtual_keys: "virtualKey",
	teams: "team",
	customers: "customer",
	users: "user",
} as const satisfies Record<ScopeDimension, string>;

/** i18n keys of the dimensions. */
export const SCOPE_KEY = {
	virtual_keys: "virtualKeys",
	teams: "teams",
	customers: "customers",
	users: "users",
} as const satisfies Record<ScopeDimension, string>;

/** The scope with `dimension` set, empty lists dropped. Exported for tests. */
export function withScope(scope: PolicyScope | undefined, dimension: ScopeDimension, ids: string[]): PolicyScope | undefined {
	const next: PolicyScope = { ...scope, [dimension]: [...new Set(ids.map((id) => id.trim()).filter(Boolean))] };
	for (const d of SCOPE_DIMENSIONS) if (!next[d]?.length) delete next[d];
	return Object.keys(next).length > 0 ? next : undefined;
}

/** Whose traffic a policy applies to: keys, teams, customers, users. */
export function ScopeFields({
	scope,
	onChange,
	idPrefix,
}: {
	scope?: PolicyScope;
	onChange: (s: PolicyScope | undefined) => void;
	idPrefix: string;
}) {
	const { t } = useTranslation("guardrails");
	const keys = useGetVirtualKeysQuery({ limit: 1000 });
	const teams = useGetTeamsQuery({ limit: 1000 });
	const customers = useGetCustomersQuery({ limit: 1000 });
	const options = useMemo<Record<ScopeDimension, EntityOption[]>>(
		() => ({
			virtual_keys: (keys.data?.virtual_keys ?? []).map((k) => ({ id: k.id, label: k.name, description: k.description })),
			teams: (teams.data?.teams ?? []).map((x) => ({ id: x.id, label: x.name })),
			customers: (customers.data?.customers ?? []).map((x) => ({ id: x.id, label: x.name })),
			users: [],
		}),
		[keys.data, teams.data, customers.data],
	);
	return (
		<section className="flex flex-col gap-3" data-testid={`${idPrefix}-scope`}>
			<div>
				<h3 className="text-sm font-semibold">{t("scope.title")}</h3>
				<p className="text-muted-foreground text-xs">{t("scope.help")}</p>
			</div>
			<div className="grid gap-3 sm:grid-cols-2">
				{SCOPE_DIMENSIONS.map((d) => {
					const value = scope?.[d] ?? [];
					const set = (ids: (string | number)[]) => onChange(withScope(scope, d, ids.map(String)));
					return (
						<div key={d} className="flex flex-col gap-1.5" data-testid={`${idPrefix}-scope-${d}`}>
							<Label>{t(`scope.${SCOPE_KEY[d]}`)}</Label>
							<EntityAssociationSelect
								entityType={ENTITY[d]}
								value={value}
								onChange={set}
								options={options[d]}
								placeholder={d === "users" ? t("scope.usersPlaceholder") : t("scope.anyone")}
								isCreatable={d === "users"}
								onCreateOption={(v) => set([...value, v])}
							/>
						</div>
					);
				})}
			</div>
		</section>
	);
}

/** "Everyone", or what the scope names, for a list row. */
export function ScopeBadges({ scope }: { scope?: PolicyScope }) {
	const { t } = useTranslation("guardrails");
	const parts = SCOPE_DIMENSIONS.filter((d) => scope?.[d]?.length);
	if (parts.length === 0) return <span className="text-muted-foreground text-xs">{t("scope.everyone")}</span>;
	return (
		<span className="flex flex-wrap gap-1">
			{parts.map((d) => (
				<Badge key={d} variant="outline" className="text-xs font-normal">
					{t(`scope.${SCOPE_KEY[d]}`)}: {scope?.[d]?.length}
				</Badge>
			))}
		</span>
	);
}
