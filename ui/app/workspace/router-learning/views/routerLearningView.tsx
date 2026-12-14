import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import {
	AlertDialog,
	AlertDialogCancel,
	AlertDialogContent,
	AlertDialogDescription,
	AlertDialogFooter,
	AlertDialogHeader,
	AlertDialogTitle,
} from "@/components/ui/alertDialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { getErrorMessage } from "@/lib/store";
import {
	useGetRoutingLearningQuery,
	useResetRoutingLearningMutation,
	useUpdateRoutingLearningMutation,
} from "@/lib/store/apis/routingLearningApi";
import { LEARNING_MODES, type LearningSubject } from "@/lib/types/routingLearning";
import { showLoadError } from "@/lib/utils/loadError";
import { DEFAULT_MIN_SAMPLES, formatCount, formatMean, isLearningMode, sortArms } from "@/lib/utils/routingLearning";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Link } from "@tanstack/react-router";
import { LoaderCircle, RotateCcw } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

// RouterLearningView is Routing → Router learning: routing rules and model routers that
// learn from outcomes which of their candidate routes serves best. Each subject shows its
// mode, how many outcomes it has, and every candidate's counts and posterior mean.
export function RouterLearningView() {
	const { t } = useTranslation("models", { keyPrefix: "routerLearning" });
	const { t: tc } = useTranslation("common");
	const { data, isLoading, error, refetch } = useGetRoutingLearningQuery();
	const [resetLearning, { isLoading: isResetting }] = useResetRoutingLearningMutation();
	const [resetting, setResetting] = useState<LearningSubject | null>(null);

	const subjects = data?.subjects ?? [];

	const confirmReset = async () => {
		if (!resetting) return;
		try {
			await resetLearning(resetting.subject).unwrap();
			toast.success(t("resetDone", { name: resetting.name || resetting.id }), { position: "top-right" });
			setResetting(null);
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	if (showLoadError(error, data)) {
		return <LoadErrorView entity="router learning" error={error} onRetry={() => void refetch()} testId="router-learning-load-error" />;
	}

	return (
		<div className="flex min-h-0 flex-col gap-4 overflow-y-auto" data-testid="router-learning-view">
			<PageTitle title={t("title")}>{t("subtitle")}</PageTitle>
			<p className="text-muted-foreground text-sm">{t("description")}</p>

			{isLoading && (
				<div className="text-muted-foreground flex justify-center py-8">
					<LoaderCircle className="size-4 animate-spin" />
				</div>
			)}

			{!isLoading && subjects.length === 0 && (
				<div className="rounded-sm border border-dashed px-6 py-10 text-center" data-testid="router-learning-empty">
					<p className="text-sm font-medium">{t("emptyTitle")}</p>
					<p className="text-muted-foreground mx-auto mt-1 max-w-xl text-sm">{t("emptyDescription")}</p>
					<p className="text-muted-foreground mx-auto mt-3 max-w-xl text-sm">{t("emptyOutcomes")}</p>
				</div>
			)}

			{subjects.map((subject) => (
				<SubjectCard key={subject.subject} subject={subject} onReset={() => setResetting(subject)} />
			))}

			<AlertDialog open={resetting !== null} onOpenChange={(open) => !open && !isResetting && setResetting(null)}>
				<AlertDialogContent>
					<AlertDialogHeader>
						<AlertDialogTitle>{t("resetTitle", { name: resetting?.name || resetting?.id || "" })}</AlertDialogTitle>
						<AlertDialogDescription>{t("resetDescription")}</AlertDialogDescription>
					</AlertDialogHeader>
					<AlertDialogFooter>
						<AlertDialogCancel disabled={isResetting}>{tc("cancel")}</AlertDialogCancel>
						<Button
							variant="destructive"
							onClick={() => void confirmReset()}
							disabled={isResetting}
							data-testid="router-learning-reset-confirm"
						>
							{isResetting && <LoaderCircle className="size-4 animate-spin" />}
							{t("reset")}
						</Button>
					</AlertDialogFooter>
				</AlertDialogContent>
			</AlertDialog>
		</div>
	);
}

function SubjectCard({ subject, onReset }: { subject: LearningSubject; onReset: () => void }) {
	const { t } = useTranslation("models", { keyPrefix: "routerLearning" });
	const isRule = subject.kind === "rule";
	// A rule's learning block is part of the rule, a router's part of the router.
	const canUpdateRule = useRbac(RbacResource.RoutingRules, RbacOperation.Update);
	const canUpdateRouter = useRbac(RbacResource.Routers, RbacOperation.Update);
	const canUpdate = isRule ? canUpdateRule : canUpdateRouter;
	const [updateLearning, { isLoading: isUpdating }] = useUpdateRoutingLearningMutation();
	const minSamples = subject.learning.min_samples ?? DEFAULT_MIN_SAMPLES;
	const arms = sortArms(subject.arms);
	const testId = subject.subject.replace(/[^a-zA-Z0-9_-]/g, "-");

	const changeMode = async (mode: string) => {
		if (!isLearningMode(mode) || mode === subject.learning.mode) return;
		try {
			await updateLearning({ subject: subject.subject, data: { mode } }).unwrap();
			toast.success(t("modeChanged", { name: subject.name || subject.id, mode: t(`modes.${mode}`) }), { position: "top-right" });
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	return (
		<section className="rounded-sm border" data-testid={`router-learning-subject-${testId}`}>
			<div className="flex flex-wrap items-center justify-between gap-3 border-b px-4 py-3">
				<div className="flex min-w-0 flex-col gap-1">
					<div className="flex items-center gap-2">
						<Badge variant="secondary">{t(`kinds.${isRule ? "rule" : "router"}`)}</Badge>
						<Link
							to={isRule ? "/workspace/routing-rules" : "/workspace/model-routers"}
							className="truncate text-sm font-medium hover:underline"
						>
							{subject.name || subject.id}
						</Link>
					</div>
					<code className="text-muted-foreground text-xs">{subject.subject}</code>
				</div>
				<div className="flex flex-wrap items-center gap-2">
					<Badge variant={subject.warm ? "success" : "outline"} data-testid={`router-learning-samples-${testId}`}>
						{subject.warm
							? t("warm", { samples: formatCount(subject.samples) })
							: t("warming", { samples: formatCount(subject.samples), min: minSamples })}
					</Badge>
					<Select value={subject.learning.mode} onValueChange={(mode) => void changeMode(mode)} disabled={!canUpdate || isUpdating}>
						<SelectTrigger size="sm" className="w-36" aria-label={t("mode")} data-testid={`router-learning-mode-${testId}`}>
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							{LEARNING_MODES.map((mode) => (
								<SelectItem key={mode} value={mode}>
									{t(`modes.${mode}`)}
								</SelectItem>
							))}
						</SelectContent>
					</Select>
					<Button
						variant="outline"
						size="sm"
						onClick={onReset}
						disabled={!canUpdate || subject.samples === 0}
						data-testid={`router-learning-reset-${testId}`}
					>
						<RotateCcw className="size-3.5" />
						{t("reset")}
					</Button>
				</div>
			</div>
			<p className="text-muted-foreground px-4 pt-3 text-xs">{t(`modeHelp.${subject.learning.mode}`, { min: minSamples })}</p>
			<div className="p-4 pt-2">
				<Table data-testid={`router-learning-arms-${testId}`}>
					<TableHeader>
						<TableRow>
							<TableHead>{t("columns.route")}</TableHead>
							<TableHead className="text-right">{t("columns.successes")}</TableHead>
							<TableHead className="text-right">{t("columns.failures")}</TableHead>
							<TableHead className="text-right">{t("columns.posteriorMean")}</TableHead>
						</TableRow>
					</TableHeader>
					<TableBody>
						{arms.length === 0 && (
							<TableRow>
								<TableCell colSpan={4} className="text-muted-foreground py-6 text-center text-sm">
									{t("noCandidates")}
								</TableCell>
							</TableRow>
						)}
						{arms.map((arm) => (
							<TableRow key={arm.route}>
								<TableCell>
									<span className="font-mono text-sm">{arm.route}</span>
									{arm.candidate === false && (
										<Badge variant="outline" className="ml-2">
											{t("notCandidate")}
										</Badge>
									)}
								</TableCell>
								<TableCell className="text-right tabular-nums">{formatCount(arm.successes)}</TableCell>
								<TableCell className="text-right tabular-nums">{formatCount(arm.failures)}</TableCell>
								<TableCell className="text-right tabular-nums">{formatMean(arm.posterior_mean)}</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
		</section>
	);
}
