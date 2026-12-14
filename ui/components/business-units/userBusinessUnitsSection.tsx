import { StaticPicker } from "@enterprise/components/org/entityPicker";
import { ChipList, Section, attempt } from "@enterprise/components/org/shared";
import type { Membership } from "@enterprise/lib/types/user";
import { useGetBusinessUnitsQuery, useSetUserBusinessUnitsMutation } from "@/lib/store/apis/organizationApi";
import { useTranslation } from "react-i18next";

/** A user's business units, in the user sheet's memberships tab. */
export function UserBusinessUnitsSection({
	userId,
	businessUnits,
	disabled,
}: {
	userId: string;
	businessUnits: Membership[];
	disabled: boolean;
}) {
	const { t } = useTranslation("org");
	const { data: bus } = useGetBusinessUnitsQuery({ limit: 500 });
	const [setBus] = useSetUserBusinessUnitsMutation();
	const buIds = businessUnits.map((m) => m.id);
	return (
		<Section title={t("users.fields.businessUnits")}>
			<ChipList
				disabled={disabled}
				items={businessUnits.map((m) => ({ id: m.id, label: m.name, source: m.source }))}
				emptyText={t("users.noBusinessUnits")}
				onRemove={(id) => attempt(() => setBus({ id: userId, business_unit_ids: buIds.filter((x) => x !== id) }).unwrap())}
				adder={
					!disabled && (
						<StaticPicker
							value=""
							exclude={buIds}
							placeholder={t("users.addBusinessUnit")}
							options={(bus?.business_units ?? []).map((x) => ({ value: x.id, label: x.name }))}
							onChange={(v) => v && attempt(() => setBus({ id: userId, business_unit_ids: [...buIds, v] }).unwrap())}
						/>
					)
				}
			/>
			<p className="text-muted-foreground mt-2 text-xs">{t("users.syncedHint")}</p>
		</Section>
	);
}
