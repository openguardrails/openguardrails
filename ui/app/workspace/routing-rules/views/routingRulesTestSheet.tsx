import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useTestRoutingRulesMutation } from "@/lib/store/apis/projectionsApi";
import type { RoutingRulesTestResult } from "@/lib/types/routingActions";
import { formatTraceValue, headerPreviewRows, systemPromptsOf, verdictBadgeVariant } from "@/lib/utils/routingActions";
import { FlaskConical, LoaderCircle } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";

interface RoutingRulesTestSheetProps {
	open: boolean;
	onOpenChange: (open: boolean) => void;
}

// RoutingRulesTestSheet evaluates the saved routing rules for a sample request
// without sending it: each rule's verdict, the projections the rules read,
// and the request the upstream call would get after the rules' actions.
export function RoutingRulesTestSheet({ open, onOpenChange }: RoutingRulesTestSheetProps) {
	const { t } = useTranslation("models", { keyPrefix: "rulesTest" });
	const [model, setModel] = useState("");
	const [text, setText] = useState("");
	const [virtualKey, setVirtualKey] = useState("");
	const [result, setResult] = useState<RoutingRulesTestResult | null>(null);
	const [error, setError] = useState<string | null>(null);
	const [testRules, { isLoading }] = useTestRoutingRulesMutation();

	const run = async () => {
		setError(null);
		setResult(null);
		if (!model.trim() || !text.trim()) {
			setError(t("inputRequired"));
			return;
		}
		try {
			setResult(await testRules({ model: model.trim(), text, ...(virtualKey.trim() ? { virtual_key: virtualKey.trim() } : {}) }).unwrap());
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	return (
		<Sheet open={open} onOpenChange={onOpenChange}>
			<SheetContent className="flex w-full min-w-1/2 flex-col gap-4 overflow-x-hidden p-0 pt-4" data-testid="rules-test-sheet">
				<SheetHeader className="flex flex-col items-start py-4" headerClassName="mb-0 sticky -top-4 bg-card z-10 px-4 md:px-8">
					<SheetTitle>{t("title")}</SheetTitle>
					<SheetDescription>{t("description")}</SheetDescription>
				</SheetHeader>

				<form
					className="flex flex-col gap-4 px-4 pb-6 md:px-8"
					onSubmit={(event) => {
						event.preventDefault();
						void run();
					}}
				>
					<div className="grid gap-4 md:grid-cols-2">
						<div className="space-y-1.5">
							<Label htmlFor="rules-test-model">{t("model")}</Label>
							<Input
								id="rules-test-model"
								className="font-mono"
								value={model}
								onChange={(event) => setModel(event.target.value)}
								placeholder="auto" // i18n-ignore (model name)
								data-testid="rules-test-model"
							/>
						</div>
						<div className="space-y-1.5">
							<Label htmlFor="rules-test-vk">{t("virtualKey")}</Label>
							<Input
								id="rules-test-vk"
								className="font-mono"
								value={virtualKey}
								onChange={(event) => setVirtualKey(event.target.value)}
								placeholder="sk-ogr-…" // i18n-ignore (key prefix)
								autoComplete="off"
								data-testid="rules-test-vk"
							/>
						</div>
					</div>
					<div className="space-y-1.5">
						<Label htmlFor="rules-test-text">{t("text")}</Label>
						<Textarea
							id="rules-test-text"
							value={text}
							onChange={(event) => setText(event.target.value)}
							placeholder={t("textPlaceholder")}
							rows={4}
							data-testid="rules-test-text"
						/>
					</div>
					<div className="flex justify-end">
						<Button type="submit" size="sm" disabled={isLoading} data-testid="rules-test-run">
							{isLoading ? <LoaderCircle className="size-4 animate-spin" /> : <FlaskConical className="size-4" />}
							{t("run")}
						</Button>
					</div>
					{error && (
						<p className="text-destructive text-sm" role="alert" data-testid="rules-test-error">
							{error}
						</p>
					)}
				</form>

				{result && <RulesTestResult result={result} />}
			</SheetContent>
		</Sheet>
	);
}

function Section({ title, children, testId }: { title: string; children: React.ReactNode; testId?: string }) {
	return (
		<div className="space-y-2" data-testid={testId}>
			<p className="text-sm font-medium">{title}</p>
			{children}
		</div>
	);
}

export function RulesTestResult({ result }: { result: RoutingRulesTestResult }) {
	const { t } = useTranslation("models", { keyPrefix: "rulesTest" });
	const { t: tm } = useTranslation("models");
	const decision = result.decision ?? {};
	const request = result.request;
	const steps = decision.rules ?? [];
	const projectionTrace = decision.projection_trace ?? [];
	const projections = result.projections ?? decision.projections ?? {};
	const prompts = systemPromptsOf(request);
	const headers = headerPreviewRows(request?.headers);
	const params = request?.params && Object.keys(request.params).length > 0 ? request.params : null;
	const actions = request?.actions ?? decision.actions ?? [];

	return (
		<div className="flex flex-col gap-5 border-t px-4 pt-4 pb-8 md:px-8" data-testid="rules-test-result">
			<div className="grid gap-3 sm:grid-cols-3">
				<div className="rounded-sm border p-3">
					<p className="text-muted-foreground text-xs">{t("resultModel")}</p>
					<p className="font-mono text-sm break-all" data-testid="rules-test-result-model">
						{result.model}
					</p>
				</div>
				<div className="rounded-sm border p-3">
					<p className="text-muted-foreground text-xs">{t("matchedRule")}</p>
					<p className="font-mono text-sm break-all" data-testid="rules-test-result-rule">
						{decision.rejected ?? result.rule_name ?? decision.matched ?? t("noMatch")}
					</p>
				</div>
				<div className="rounded-sm border p-3">
					<p className="text-muted-foreground text-xs">{t("fallbacks")}</p>
					<p className="font-mono text-sm break-all">{(result.fallbacks ?? []).join(", ") || "—"}</p>
				</div>
			</div>

			{request?.refused && (
				<div
					className="border-destructive/50 bg-destructive/10 rounded-sm border p-3 text-sm"
					role="status"
					data-testid="rules-test-refused"
				>
					<p className="font-medium">{t("refused", { status: request.refused.status })}</p>
					<p className="mt-1">{request.refused.message}</p>
				</div>
			)}
			{request?.fast_response !== undefined && (
				<div
					className="rounded-sm border border-amber-500/50 bg-amber-500/10 p-3 text-sm"
					role="status"
					data-testid="rules-test-fast-response"
				>
					<p className="font-medium">{t("fastResponse")}</p>
					<p className="mt-1 whitespace-pre-wrap">{request.fast_response}</p>
				</div>
			)}

			<Section title={t("traceTitle")} testId="rules-test-trace">
				{steps.length === 0 ? (
					<p className="text-muted-foreground text-sm">{t("noRules")}</p>
				) : (
					<div className="overflow-hidden rounded-sm border">
						<Table>
							<TableHeader>
								<TableRow>
									<TableHead>{t("columns.rule")}</TableHead>
									<TableHead className="w-28">{t("columns.verdict")}</TableHead>
									<TableHead>{t("columns.reason")}</TableHead>
								</TableRow>
							</TableHeader>
							<TableBody>
								{steps.map((step, index) => (
									<TableRow key={`${step.rule_id}-${index}`} data-testid={`rules-test-step-${step.rule}`}>
										<TableCell className="font-mono text-sm">
											{step.rule}
											{decision.matched === step.rule && (
												<Badge variant="success" className="ml-2">
													{t("selected")}
												</Badge>
											)}
											{decision.rejected === step.rule && (
												<Badge variant="destructive" className="ml-2">
													{t("rejected")}
												</Badge>
											)}
										</TableCell>
										<TableCell>
											<Badge variant={verdictBadgeVariant(step.verdict)}>{t(`verdicts.${step.verdict}`)}</Badge>
										</TableCell>
										<TableCell className="text-xs">
											{step.reason && <span className="font-mono break-all">{step.reason}</span>}
											{step.on_unknown && (
												<span className="text-muted-foreground block">
													{t("onUnknownApplied", { policy: tm(`ruleActions.onUnknownOptions.${step.on_unknown}`) })}
												</span>
											)}
										</TableCell>
									</TableRow>
								))}
							</TableBody>
						</Table>
					</div>
				)}
			</Section>

			{(projectionTrace.length > 0 || Object.keys(projections).length > 0) && (
				<Section title={t("projectionsTitle")} testId="rules-test-projections">
					{projectionTrace.length > 0 ? (
						<div className="overflow-hidden rounded-sm border">
							<Table>
								<TableHeader>
									<TableRow>
										<TableHead>{t("columns.projection")}</TableHead>
										<TableHead>{t("columns.value")}</TableHead>
										<TableHead>{t("columns.bands")}</TableHead>
										<TableHead>{t("columns.reason")}</TableHead>
									</TableRow>
								</TableHeader>
								<TableBody>
									{projectionTrace.map((entry) => (
										<TableRow key={entry.name}>
											<TableCell className="font-mono text-sm">{entry.name}</TableCell>
											<TableCell className="font-mono text-xs">{formatTraceValue(entry.value)}</TableCell>
											<TableCell className="font-mono text-xs">{(entry.bands ?? []).join(", ") || "—"}</TableCell>
											<TableCell className="text-xs">{entry.reason ?? ""}</TableCell>
										</TableRow>
									))}
								</TableBody>
							</Table>
						</div>
					) : (
						<pre className="bg-muted overflow-x-auto rounded-sm p-3 text-xs">{JSON.stringify(projections, null, 2)}</pre>
					)}
				</Section>
			)}

			<Section title={t("requestTitle")} testId="rules-test-request">
				<div className="space-y-3 rounded-sm border p-3">
					<div>
						<p className="text-muted-foreground text-xs">{t("actionsApplied")}</p>
						<p className="text-sm">{actions.length ? actions.map((type) => tm(`ruleActions.types.${type}`)).join(", ") : "—"}</p>
					</div>
					<div>
						<p className="text-muted-foreground text-xs">{t("systemPrompt")}</p>
						{prompts.length === 0 ? (
							<p className="text-sm">—</p>
						) : (
							prompts.map((prompt, index) => (
								<pre
									key={index}
									className="bg-muted mt-1 rounded-sm p-2 text-xs whitespace-pre-wrap"
									data-testid="rules-test-system-prompt"
								>
									{prompt}
								</pre>
							))
						)}
					</div>
					<div>
						<p className="text-muted-foreground text-xs">{t("headers")}</p>
						{headers.length === 0 ? (
							<p className="text-sm">—</p>
						) : (
							<ul className="mt-1 space-y-0.5 font-mono text-xs" data-testid="rules-test-headers">
								{headers.map((row, index) => (
									<li key={index}>
										<Badge variant="outline" className="mr-2 font-sans">
											{t(`headerOps.${row.op}`)}
										</Badge>
										{row.name}
										{row.value !== undefined && `: ${row.value}`}
									</li>
								))}
							</ul>
						)}
					</div>
					{params && (
						<div>
							<p className="text-muted-foreground text-xs">{t("params")}</p>
							<pre className="bg-muted mt-1 overflow-x-auto rounded-sm p-2 text-xs">{JSON.stringify(params, null, 2)}</pre>
						</div>
					)}
				</div>
			</Section>

			{result.signals && Object.keys(result.signals).length > 0 && (
				<Section title={t("signalsTitle")} testId="rules-test-signals">
					<pre className="bg-muted overflow-x-auto rounded-sm p-3 text-xs">{JSON.stringify(result.signals, null, 2)}</pre>
				</Section>
			)}
		</div>
	);
}
