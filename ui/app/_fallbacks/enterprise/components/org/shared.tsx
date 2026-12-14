import {
	AlertDialog,
	AlertDialogAction,
	AlertDialogCancel,
	AlertDialogContent,
	AlertDialogDescription,
	AlertDialogFooter,
	AlertDialogHeader,
	AlertDialogTitle,
} from "@/components/ui/alertDialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { getErrorMessage } from "@/lib/store";
import { cn } from "@/lib/utils";
import { ChevronLeft, ChevronRight, Search } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

/** Runs a mutation, toasting its error; returns whether it succeeded. */
export async function attempt(fn: () => Promise<unknown>, success?: string): Promise<boolean> {
	try {
		await fn();
		if (success) toast.success(success);
		return true;
	} catch (e) {
		toast.error(getErrorMessage(e));
		return false;
	}
}

/** A membership's origin: typed in, or synced from the identity provider. */
export function SourceBadge({ source }: { source?: string }) {
	const { t } = useTranslation("org");
	if (!source || source === "manual") return null;
	return (
		<Badge variant="outline" className="text-[10px] uppercase" title={t("source.syncedHint")}>
			{t(`source.${source}` as "source.scim", { defaultValue: source })}
		</Badge>
	);
}

export function SearchBox({ value, onChange, placeholder, testId }: { value: string; onChange: (v: string) => void; placeholder: string; testId?: string }) {
	return (
		<div className="relative max-w-sm flex-1">
			<Search className="text-muted-foreground absolute top-1/2 left-3 h-4 w-4 -translate-y-1/2" />
			<Input aria-label={placeholder} placeholder={placeholder} value={value} onChange={(e) => onChange(e.target.value)} className="pl-9" data-testid={testId} />
		</div>
	);
}

export function Pager({ offset, limit, total, onChange }: { offset: number; limit: number; total: number; onChange: (o: number) => void }) {
	const { t } = useTranslation("org");
	if (total <= limit) return null;
	return (
		<div className="text-muted-foreground mt-3 flex items-center justify-end gap-2 text-sm">
			<span>{t("pager.range", { from: offset + 1, to: Math.min(offset + limit, total), total })}</span>
			<Button variant="ghost" size="icon" aria-label={t("pager.previous")} disabled={offset === 0} onClick={() => onChange(Math.max(0, offset - limit))}>
				<ChevronLeft className="h-4 w-4" />
			</Button>
			<Button variant="ghost" size="icon" aria-label={t("pager.next")} disabled={offset + limit >= total} onClick={() => onChange(offset + limit)}>
				<ChevronRight className="h-4 w-4" />
			</Button>
		</div>
	);
}

export function ConfirmDialog({
	open,
	onOpenChange,
	title,
	description,
	confirmLabel,
	onConfirm,
	busy,
	destructive = true,
	children,
}: {
	open: boolean;
	onOpenChange: (o: boolean) => void;
	title: string;
	description?: ReactNode;
	confirmLabel: string;
	onConfirm: () => void;
	busy?: boolean;
	destructive?: boolean;
	children?: ReactNode;
}) {
	const { t } = useTranslation("common");
	return (
		<AlertDialog open={open} onOpenChange={onOpenChange}>
			<AlertDialogContent>
				<AlertDialogHeader>
					<AlertDialogTitle>{title}</AlertDialogTitle>
					{description && <AlertDialogDescription>{description}</AlertDialogDescription>}
				</AlertDialogHeader>
				{children}
				<AlertDialogFooter>
					<AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
					<AlertDialogAction onClick={onConfirm} disabled={busy} className={cn(destructive && "bg-red-600 hover:bg-red-700")}>
						{confirmLabel}
					</AlertDialogAction>
				</AlertDialogFooter>
			</AlertDialogContent>
		</AlertDialog>
	);
}

export function Section({ title, action, children }: { title: string; action?: ReactNode; children: ReactNode }) {
	return (
		<div className="space-y-2">
			<div className="flex items-center justify-between">
				<h3 className="text-muted-foreground text-xs font-medium tracking-wider uppercase">{title}</h3>
				{action}
			</div>
			<div className="rounded-md border px-4 py-3">{children}</div>
		</div>
	);
}

export function Empty({ children }: { children: ReactNode }) {
	return <p className="text-muted-foreground py-2 text-center text-sm">{children}</p>;
}

export function formatDate(iso?: string | null): string {
	if (!iso) return "—";
	const d = new Date(iso);
	return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

/** Chips for a set of linked records, each removable, plus an adder control. */
export function ChipList({
	items,
	onRemove,
	adder,
	emptyText,
	disabled,
}: {
	items: Array<{ id: string; label: string; source?: string }>;
	onRemove?: (id: string) => void;
	adder?: ReactNode;
	emptyText: string;
	disabled?: boolean;
}) {
	const { t } = useTranslation("org");
	return (
		<div className="space-y-2">
			{items.length === 0 ? (
				<Empty>{emptyText}</Empty>
			) : (
				<div className="flex flex-wrap gap-2">
					{items.map((i) => (
						<Badge key={i.id} variant="secondary" className="gap-1 py-1">
							<span>{i.label}</span>
							<SourceBadge source={i.source} />
							{onRemove && !disabled && (
								<button type="button" aria-label={t("actions.removeNamed", { name: i.label })} className="ml-1 opacity-60 hover:opacity-100" onClick={() => onRemove(i.id)}>
									×
								</button>
							)}
						</Badge>
					))}
				</div>
			)}
			{adder}
		</div>
	);
}
