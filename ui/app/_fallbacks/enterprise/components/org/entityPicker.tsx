import { SearchSelect } from "@/components/ui/searchSelect";
import { useDebouncedValue } from "@/hooks/useDebounce";
import { cn } from "@/lib/utils";
import { useGetUsersQuery } from "@enterprise/lib/store/apis/orgApi";
import { ChevronDown, X } from "lucide-react";
import { type ReactNode, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";

export interface PickerOption {
	value: string;
	label: string;
	description?: string;
	[key: string]: unknown;
}

export interface BasePickerProps {
	value: string;
	onChange: (value: string) => void;
	disabled?: boolean;
	fallbackOption?: { value: string; label: string } | null;
	placeholder?: string;
	className?: string;
	triggerClassName?: string;
	triggerIcon?: ReactNode;
	contentClassName?: string;
	/** Ids not to offer (already chosen elsewhere). */
	exclude?: string[];
	/** Shows a clear button when something is selected. */
	clearable?: boolean;
}

/** The searchable combobox every picker here (and the Enterprise business unit picker) renders. */
export function PickerShell({
	options,
	isFetching,
	isError,
	onSearch,
	props,
	defaultPlaceholder,
}: {
	options: PickerOption[];
	isFetching: boolean;
	isError: boolean;
	onSearch: (s: string) => void;
	props: BasePickerProps;
	defaultPlaceholder: string;
}) {
	const { value, onChange, disabled, fallbackOption, placeholder, className, triggerClassName, triggerIcon, contentClassName } = props;
	const all = useMemo(() => {
		const list = options.filter((o) => !props.exclude?.includes(o.value));
		if (fallbackOption && !list.some((o) => o.value === fallbackOption.value)) list.unshift(fallbackOption);
		return list;
	}, [options, fallbackOption, props.exclude]);
	const selected = all.find((o) => o.value === value) ?? (value && fallbackOption?.value === value ? fallbackOption : undefined);
	return (
		<SearchSelect
			async
			options={all}
			onSearchChange={onSearch}
			isSearching={isFetching}
			isError={isError}
			disabled={disabled}
			align="start"
			className={cn("w-full", className)}
			contentClassName={contentClassName}
			onValueSelect={(o) => onChange(o.value)}
			label={
				<button
					type="button"
					disabled={disabled}
					className={cn(
						"border-input bg-background flex h-9 w-full items-center gap-2 rounded-sm border px-3 text-left text-sm disabled:opacity-50",
						triggerClassName,
					)}
				>
					{triggerIcon}
					<span className={cn("flex-1 truncate", !selected && "text-muted-foreground")}>
						{selected?.label ?? (value || placeholder || defaultPlaceholder)}
					</span>
					{props.clearable && value ? (
						<X
							className="size-4 opacity-60"
							onClick={(e) => {
								e.stopPropagation();
								onChange("");
							}}
						/>
					) : (
						<ChevronDown className="size-4 opacity-60" />
					)}
				</button>
			}
		/>
	);
}

export function UserPicker(props: BasePickerProps) {
	const { t } = useTranslation("org");
	const [search, setSearch] = useState("");
	const debounced = useDebouncedValue(search, 250);
	const { data, isFetching, isError } = useGetUsersQuery({ search: debounced || undefined, limit: 50 });
	const options = useMemo(
		() =>
			(data?.users ?? []).map((u) => ({
				value: u.id,
				label: u.name || u.email,
				description: u.name ? u.email : undefined,
			})),
		[data],
	);
	return (
		<PickerShell
			options={options}
			isFetching={isFetching}
			isError={isError}
			onSearch={setSearch}
			props={props}
			defaultPlaceholder={t("pickers.selectUser")}
		/>
	);
}

/** A picker over a list already in hand (teams, customers, roles, profiles). */
export function StaticPicker(props: BasePickerProps & { options: PickerOption[] }) {
	const { t } = useTranslation("org");
	const [search, setSearch] = useState("");
	const options = useMemo(
		() => props.options.filter((o) => !search || o.label.toLowerCase().includes(search.toLowerCase())),
		[props.options, search],
	);
	return <PickerShell options={options} isFetching={false} isError={false} onSearch={setSearch} props={props} defaultPlaceholder={t("pickers.select")} />;
}
