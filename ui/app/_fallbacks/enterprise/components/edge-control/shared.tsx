import { PIN_SHADOW_RIGHT } from "@/components/table/columnPinning";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdownMenu";
import { Input } from "@/components/ui/input";
import { TableCell, TableHead, TableRow } from "@/components/ui/table";
import { MoreHorizontal, Search, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";

export function SearchInput({ value, onChange, testId }: { value: string; onChange: (v: string) => void; testId: string }) {
	const { t } = useTranslation("config");
	return (
		<div className="relative max-w-sm flex-1">
			<Search className="text-muted-foreground absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2" />
			<Input
				aria-label={t("edge.search")}
				placeholder={t("edge.search")}
				value={value}
				onChange={(e) => onChange(e.target.value)}
				className="pl-9"
				data-testid={testId}
			/>
		</div>
	);
}

export function NoMatchRow({ colSpan, empty }: { colSpan: number; empty?: string }) {
	const { t } = useTranslation("config");
	return (
		<TableRow>
			<TableCell colSpan={colSpan} className="h-24 text-center">
				<span className="text-muted-foreground text-sm">{empty ?? t("edge.noMatch")}</span>
			</TableCell>
		</TableRow>
	);
}

/** The pinned last column of every list: header cell. */
export function ActionsHead() {
	return <TableHead className={`bg-muted sticky right-0 z-10 w-[56px] text-right ${PIN_SHADOW_RIGHT}`} />;
}

interface DeleteMenuCellProps {
	label: string;
	disabled: boolean;
	onSelect: () => void;
	testId: string;
}

/** The pinned last column of every list: a row menu with one destructive action. */
export function DeleteMenuCell({ label, disabled, onSelect, testId }: DeleteMenuCellProps) {
	const { t } = useTranslation("common");
	return (
		<TableCell
			className={`group-hover:bg-muted dark:bg-card dark:group-hover:bg-muted sticky right-0 z-10 bg-white text-right ${PIN_SHADOW_RIGHT}`}
		>
			<DropdownMenu>
				<DropdownMenuTrigger asChild>
					<Button variant="ghost" size="icon" className="h-8 w-8" aria-label={t("actions")} data-testid={`${testId}-menu`}>
						<MoreHorizontal className="h-4 w-4" />
					</Button>
				</DropdownMenuTrigger>
				<DropdownMenuContent align="end">
					<DropdownMenuItem variant="destructive" className="cursor-pointer" disabled={disabled} onSelect={onSelect} data-testid={testId}>
						<Trash2 className="h-4 w-4" />
						{label}
					</DropdownMenuItem>
				</DropdownMenuContent>
			</DropdownMenu>
		</TableCell>
	);
}
