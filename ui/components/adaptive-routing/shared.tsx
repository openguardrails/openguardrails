import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { getErrorMessage } from "@/lib/store/apis/baseApi";
import { cn } from "@/lib/utils";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useGetAdaptiveRoutingHoldsQuery, useReleaseAdaptiveRoutingHoldsMutation } from "@/lib/store/apis/adaptiveRoutingApi";
import type { FailureClass, HoldView, ReleaseRequest } from "@/lib/types/adaptiveRouting";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { type AnyState, formatDuration, stateBadgeClass } from "./utils";

export function StateBadge({ state, className }: { state: AnyState | null | undefined; className?: string }) {
	const { t } = useTranslation("config");
	return (
		<Badge variant="outline" className={cn("font-normal", stateBadgeClass(state), className)}>
			{state ? t(`adaptiveRouting.states.${state}`) : t("adaptiveRouting.states.noData")}
		</Badge>
	);
}

export function useReasonLabel() {
	const { t } = useTranslation("config");
	return (reason: string | null | undefined) =>
		reason ? t(`adaptiveRouting.reasons.${reason as FailureClass}`, { defaultValue: reason }) : "—";
}

/** Releases holds and reports the outcome in a toast. */
export function useReleaseHolds() {
	const { t } = useTranslation("config");
	const canUpdate = useRbac(RbacResource.AdaptiveRouter, RbacOperation.Update);
	const [release, { isLoading }] = useReleaseAdaptiveRoutingHoldsMutation();
	const run = async (body: ReleaseRequest) => {
		try {
			const r = await release(body).unwrap();
			toast.success(t("adaptiveRouting.holds.released", { count: r.released }));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	return { release: run, isReleasing: isLoading, canUpdate };
}

/** The time until a held key's next check, or "due" once it has passed. */
export function NextCheck({ hold }: { hold: HoldView }) {
	const { t } = useTranslation("config");
	if (hold.probing) return <span>{t("adaptiveRouting.holds.checking")}</span>;
	const left = hold.until - Date.now();
	return <span>{left <= 0 ? t("adaptiveRouting.holds.due") : t("adaptiveRouting.holds.inTime", { time: formatDuration(left) })}</span>;
}

/** Every hold, with Release per key or model and Release all. */
export function HeldKeysSheet({ open, onOpenChange, provider }: { open: boolean; onOpenChange: (o: boolean) => void; provider?: string }) {
	const { t } = useTranslation("config");
	const reason = useReasonLabel();
	const { data, isLoading } = useGetAdaptiveRoutingHoldsQuery(undefined, { skip: !open, pollingInterval: open ? 15_000 : 0 });
	const { release, isReleasing, canUpdate } = useReleaseHolds();
	const holds = (data?.holds ?? []).filter((h) => !provider || h.provider === provider);
	return (
		<Sheet open={open} onOpenChange={onOpenChange}>
			<SheetContent className="max-w-[900px] overflow-y-auto p-0 pt-4" data-testid="adaptive-held-keys-sheet">
				<SheetHeader className="px-6">
					<SheetTitle>{t("adaptiveRouting.holds.title")}</SheetTitle>
					<SheetDescription>{t("adaptiveRouting.holds.description")}</SheetDescription>
				</SheetHeader>
				<div className="flex flex-col gap-3 px-6 pb-6">
					<div className="flex justify-end">
						<Button
							variant="outline"
							size="sm"
							disabled={!canUpdate || isReleasing || holds.length === 0}
							onClick={() => release(provider ? { provider } : {})}
							data-testid="adaptive-release-all"
						>
							{t("adaptiveRouting.holds.releaseAll")}
						</Button>
					</div>
					<div className="rounded-sm border">
						<Table>
							<TableHeader>
								<TableRow>
									<TableHead>{t("adaptiveRouting.holds.key")}</TableHead>
									<TableHead>{t("adaptiveRouting.holds.model")}</TableHead>
									<TableHead>{t("adaptiveRouting.holds.reason")}</TableHead>
									<TableHead>{t("adaptiveRouting.holds.heldFor")}</TableHead>
									<TableHead>{t("adaptiveRouting.holds.nextCheck")}</TableHead>
									<TableHead />
								</TableRow>
							</TableHeader>
							<TableBody>
								{!isLoading && holds.length === 0 && (
									<TableRow>
										<TableCell colSpan={6} className="text-muted-foreground py-8 text-center">
											{t("adaptiveRouting.holds.empty")}
										</TableCell>
									</TableRow>
								)}
								{holds.map((h) => (
									<TableRow key={`${h.provider}/${h.key_id}/${h.model ?? "*"}`}>
										<TableCell>
											<div className="font-medium">{h.key_name || h.key_id}</div>
											<div className="text-muted-foreground text-xs">
												{h.provider}
												{h.from_peer ? ` · ${t("adaptiveRouting.holds.fromPeer")}` : ""}
											</div>
										</TableCell>
										<TableCell>{h.model ?? t("adaptiveRouting.holds.everyModel")}</TableCell>
										<TableCell className="max-w-72">
											<div>{reason(h.reason)}</div>
											{h.message && <div className="text-muted-foreground line-clamp-2 text-xs">{h.message}</div>}
										</TableCell>
										<TableCell>{formatDuration(Date.now() - h.since)}</TableCell>
										<TableCell>
											<NextCheck hold={h} />
											<div className="text-muted-foreground text-xs">{t("adaptiveRouting.holds.checks", { count: h.checks })}</div>
										</TableCell>
										<TableCell className="text-right">
											<Button
												size="sm"
												variant="ghost"
												disabled={!canUpdate || isReleasing}
												onClick={() => release({ provider: h.provider, key_id: h.key_id, model: h.model ?? undefined })}
												data-testid={`adaptive-release-${h.key_id}`}
											>
												{t("adaptiveRouting.holds.release")}
											</Button>
										</TableCell>
									</TableRow>
								))}
							</TableBody>
						</Table>
					</div>
				</div>
			</SheetContent>
		</Sheet>
	);
}

/** A clickable figure tile. */
export function FigureTile({
	label,
	value,
	sub,
	onClick,
	active,
	testId,
}: {
	label: string;
	value: string | number;
	sub?: string;
	onClick?: () => void;
	active?: boolean;
	testId?: string;
}) {
	return (
		<button
			type="button"
			onClick={onClick}
			disabled={!onClick}
			className={cn(
				"flex min-w-0 flex-1 flex-col items-start gap-1 rounded-md border p-4 text-left transition-colors",
				onClick && "hover:bg-muted/50 cursor-pointer",
				active && "border-primary",
			)}
			data-testid={testId}
		>
			<span className="text-muted-foreground text-xs">{label}</span>
			<span className="text-2xl font-semibold tabular-nums">{value}</span>
			{sub && <span className="text-muted-foreground text-xs">{sub}</span>}
		</button>
	);
}
