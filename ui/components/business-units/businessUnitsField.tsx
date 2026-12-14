import { Label } from "@/components/ui/label";
import { ChipList } from "@enterprise/components/org/shared";
import { useGetBusinessUnitsQuery } from "@/lib/store/apis/organizationApi";
import { useTranslation } from "react-i18next";
import { BusinessUnitPicker } from "./businessUnitPicker";

/** Business units to put a new user in (the create-user dialog). */
export function BusinessUnitsField({ value, onChange }: { value: string[]; onChange: (ids: string[]) => void }) {
	const { t } = useTranslation("org");
	const { data: bus } = useGetBusinessUnitsQuery({ limit: 500 });
	const name = (id: string) => bus?.business_units.find((x) => x.id === id)?.name ?? id;
	return (
		<div className="space-y-1">
			<Label>{t("users.fields.businessUnits")}</Label>
			<ChipList
				items={value.map((id) => ({ id, label: name(id) }))}
				onRemove={(id) => onChange(value.filter((x) => x !== id))}
				emptyText={t("users.noBusinessUnits")}
				adder={
					<BusinessUnitPicker
						value=""
						exclude={value}
						placeholder={t("users.addBusinessUnit")}
						onChange={(v) => v && onChange([...value, v])}
					/>
				}
			/>
		</div>
	);
}
