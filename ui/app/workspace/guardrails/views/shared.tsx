import { Alert, AlertDescription } from "@/components/ui/alert";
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
import { Button } from "@/components/ui/button";
import { getErrorMessage } from "@/lib/store";
import { AlertTriangle } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";

export function PageHeader({ title, description, actions }: { title: string; description?: string; actions?: ReactNode }) {
	return (
		<div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
			<div className="flex flex-col gap-1">
				<h1 className="text-lg font-semibold">{title}</h1>
				{description && <p className="text-muted-foreground max-w-3xl text-sm">{description}</p>}
			</div>
			{actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
		</div>
	);
}

export function LoadError({ error, onRetry }: { error: unknown; onRetry: () => void }) {
	const { t } = useTranslation("guardrails");
	return (
		<Alert variant="destructive" data-testid="guardrails-load-error">
			<AlertTriangle className="size-4" />
			<AlertDescription className="flex flex-wrap items-center justify-between gap-2">
				<span>
					{t("common.loadFailed")}: {getErrorMessage(error)}
				</span>
				<Button size="sm" variant="outline" onClick={onRetry}>
					{t("common.retry")}
				</Button>
			</AlertDescription>
		</Alert>
	);
}

export function EmptyState({ icon, title, hint, action }: { icon: ReactNode; title: string; hint?: string; action?: ReactNode }) {
	return (
		<div className="flex flex-col items-center justify-center gap-3 rounded-md border border-dashed px-6 py-16 text-center">
			<div className="text-muted-foreground">{icon}</div>
			<div className="flex flex-col gap-1">
				<p className="font-medium">{title}</p>
				{hint && <p className="text-muted-foreground max-w-md text-sm">{hint}</p>}
			</div>
			{action}
		</div>
	);
}

export function ConfirmDelete({
	open,
	onOpenChange,
	title,
	body,
	onConfirm,
}: {
	open: boolean;
	onOpenChange: (open: boolean) => void;
	title: string;
	body: string;
	onConfirm: () => void;
}) {
	const { t } = useTranslation("guardrails");
	return (
		<AlertDialog open={open} onOpenChange={onOpenChange}>
			<AlertDialogContent>
				<AlertDialogHeader>
					<AlertDialogTitle>{title}</AlertDialogTitle>
					<AlertDialogDescription>{body}</AlertDialogDescription>
				</AlertDialogHeader>
				<AlertDialogFooter>
					<AlertDialogCancel>{t("common.cancel")}</AlertDialogCancel>
					<AlertDialogAction onClick={onConfirm} className="bg-destructive hover:bg-destructive/90 text-white">
						{t("common.delete")}
					</AlertDialogAction>
				</AlertDialogFooter>
			</AlertDialogContent>
		</AlertDialog>
	);
}

/** Splits a textarea value into trimmed non-empty lines. */
export const linesToList = (value: string): string[] =>
	value
		.split("\n")
		.map((s) => s.trim())
		.filter(Boolean);

export const listToLines = (value: unknown): string => (Array.isArray(value) ? value.join("\n") : "");
