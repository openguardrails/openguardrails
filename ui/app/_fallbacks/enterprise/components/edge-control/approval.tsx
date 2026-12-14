import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdownMenu";
import { EDGE_APPROVALS, EdgeApproval, EdgeKind } from "@/lib/types/edge";
import { getErrorMessage, useDecideEdgeMutation } from "@/lib/store";
import { edgeApp } from "@/lib/constants/edge";
import { AppWindow, Check, MoreVertical, RotateCcw, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

const VARIANT = { approved: "success", pending: "secondary", denied: "destructive" } as const;
const ICON = { approved: Check, denied: X, pending: RotateCcw } as const;
const ACTION_ORDER: EdgeApproval[] = ["approved", "denied", "pending"];

export function ApprovalBadge({ status }: { status: EdgeApproval }) {
	const { t } = useTranslation("config");
	return <Badge variant={VARIANT[status]}>{t(`edge.approval.${status}`)}</Badge>;
}

/** Decide on one or many entries, for the whole fleet. */
export function useDecide() {
	const { t } = useTranslation("config");
	const [decide, { isLoading }] = useDecideEdgeMutation();
	const run = async (kind: EdgeKind, keys: string[], status: EdgeApproval) => {
		try {
			await decide({ kind, keys, status }).unwrap();
			toast.success(t("edge.approval.updated"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	return { run, isLoading };
}

interface MenuProps {
	status: EdgeApproval;
	disabled: boolean;
	onSelect: (status: EdgeApproval) => void;
	testId: string;
}

export function ApprovalMenu({ status, disabled, onSelect, testId }: MenuProps) {
	const { t } = useTranslation("config");
	const { t: tCommon } = useTranslation("common");
	return (
		<DropdownMenu>
			<DropdownMenuTrigger asChild>
				<Button variant="ghost" size="icon" className="h-8 w-8" aria-label={tCommon("actions")} data-testid={`${testId}-menu`}>
					<MoreVertical className="h-4 w-4" />
				</Button>
			</DropdownMenuTrigger>
			<DropdownMenuContent align="end">
				{ACTION_ORDER.filter((s) => s !== status).map((s) => {
					const Icon = ICON[s];
					return (
						<DropdownMenuItem
							key={s}
							className="cursor-pointer"
							disabled={disabled}
							onSelect={() => onSelect(s)}
							data-testid={`${testId}-${s}`}
						>
							<Icon className="h-4 w-4" />
							{t(`edge.approval.to.${s}`)}
						</DropdownMenuItem>
					);
				})}
			</DropdownMenuContent>
		</DropdownMenu>
	);
}

export function AppLabel({ appKey, showKey }: { appKey: string; showKey?: boolean }) {
	const app = edgeApp(appKey);
	return (
		<span className="flex min-w-0 items-center gap-2">
			{app.icon ? (
				<img src={app.icon} alt="" className="size-4 shrink-0 object-contain" />
			) : (
				<AppWindow className="text-muted-foreground size-4 shrink-0" />
			)}
			<span className="truncate font-medium">{app.name}</span>
			{showKey && app.name !== app.key && <span className="text-muted-foreground truncate">{app.key}</span>}
		</span>
	);
}

/** approved / pending / denied counts, in badge order. */
export const countByStatus = (items: { status: EdgeApproval }[]) =>
	EDGE_APPROVALS.map((status) => ({ status, count: items.filter((i) => i.status === status).length }));
