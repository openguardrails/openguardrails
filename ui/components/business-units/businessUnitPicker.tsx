import { useDebouncedValue } from "@/hooks/useDebounce";
import { type BasePickerProps, PickerShell } from "@enterprise/components/org/entityPicker";
import { useGetBusinessUnitsQuery } from "@/lib/store/apis/organizationApi";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";

export function BusinessUnitPicker(props: BasePickerProps) {
	const { t } = useTranslation("org");
	const [search, setSearch] = useState("");
	const debounced = useDebouncedValue(search, 250);
	const { data, isFetching, isError } = useGetBusinessUnitsQuery({ search: debounced || undefined, limit: 100 });
	const options = useMemo(() => (data?.business_units ?? []).map((b) => ({ value: b.id, label: b.name })), [data]);
	return (
		<PickerShell
			options={options}
			isFetching={isFetching}
			isError={isError}
			onSearch={setSearch}
			props={props}
			defaultPlaceholder={t("pickers.selectBusinessUnit")}
		/>
	);
}
