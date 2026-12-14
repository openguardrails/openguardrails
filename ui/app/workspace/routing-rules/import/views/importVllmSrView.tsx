import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useImportVllmSrMutation } from "@/lib/store/apis/projectionsApi";
import type { VllmSrImportRequest, VllmSrImportResponse } from "@/lib/types/routingActions";
import { ROUTING_RULE_SCOPES } from "@/lib/types/routingRules";
import { lossBadgeVariant, type ModelMapRow, modelMapFromRows, sortLosses } from "@/lib/utils/routingActions";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Link } from "@tanstack/react-router";
import { ArrowLeft, FileUp, FlaskConical, LoaderCircle, Plus, Trash2, Upload } from "lucide-react";
import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

const SCOPE_KEYS = {
	global: "routing.scopeGlobal",
	team: "routing.scopeTeam",
	customer: "routing.scopeCustomer",
	virtual_key: "routing.scopeVirtualKey",
} as const;

// ImportVllmSrView imports a vLLM Semantic Router config.yaml as signals,
// projections, routing rules and model routers (a decision's selection
// algorithm). A dry run shows the plan and what does not
// import; Apply writes it, replacing an earlier import under the same name.
export function ImportVllmSrView() {
	const { t } = useTranslation("models", { keyPrefix: "vllmImport" });
	const { t: tm } = useTranslation("models");
	const canCreate = useRbac(RbacResource.RoutingRules, RbacOperation.Create);
	const [config, setConfig] = useState("");
	const [name, setName] = useState("default");
	const [scope, setScope] = useState("global");
	const [scopeId, setScopeId] = useState("");
	const [priorityBase, setPriorityBase] = useState("");
	const [modelRows, setModelRows] = useState<ModelMapRow[]>([{ from: "", to: "" }]);
	const [result, setResult] = useState<VllmSrImportResponse | null>(null);
	// The request the shown plan came from; Apply sends exactly it.
	const [planned, setPlanned] = useState<VllmSrImportRequest | null>(null);
	const [error, setError] = useState<string | null>(null);
	const [runImport, { isLoading }] = useImportVllmSrMutation();
	const fileInput = useRef<HTMLInputElement>(null);

	const request = (): VllmSrImportRequest => {
		const body: VllmSrImportRequest = { config, name: name.trim() || "default", scope };
		if (scope !== "global" && scopeId.trim()) body.scope_id = scopeId.trim();
		const base = Number(priorityBase);
		if (priorityBase.trim() && Number.isInteger(base)) body.priority_base = base;
		const modelMap = modelMapFromRows(modelRows);
		if (modelMap) body.model_map = modelMap;
		return body;
	};

	const run = async (dryRun: boolean) => {
		setError(null);
		const body = dryRun ? request() : planned;
		if (!body) return;
		if (!body.config.trim()) {
			setError(t("configRequired"));
			return;
		}
		try {
			const response = await runImport({ ...body, dry_run: dryRun }).unwrap();
			setResult(response);
			if (dryRun) setPlanned(body);
			else {
				setPlanned(null);
				toast.success(t("applied", { rules: response.plan.rules.length }), { position: "top-right" });
			}
		} catch (err) {
			setResult(null);
			setPlanned(null);
			setError(getErrorMessage(err));
		}
	};

	const loadFile = async (file: File | undefined) => {
		if (!file) return;
		setConfig(await file.text());
		setPlanned(null);
	};

	const setRow = (index: number, changes: Partial<ModelMapRow>) =>
		setModelRows((rows) => rows.map((row, i) => (i === index ? { ...row, ...changes } : row)));

	const plan = result?.plan;
	const losses = result ? sortLosses(result.report.losses ?? []) : [];
	// Editing any input after a dry run means Apply would no longer match the plan shown.
	const edited = (fn: () => void) => {
		fn();
		setPlanned(null);
	};

	return (
		<div className="flex min-h-0 flex-col gap-4 overflow-y-auto" data-testid="vllm-import-view">
			<div className="flex items-center gap-2">
				<Button variant="ghost" size="sm" asChild className="gap-1">
					<Link to="/workspace/routing-rules">
						<ArrowLeft className="size-4" />
						{t("back")}
					</Link>
				</Button>
			</div>
			<PageTitle title={t("title")}>{t("subtitle")}</PageTitle>

			<div className="grid gap-4 lg:grid-cols-2">
				<div className="space-y-4">
					<div className="space-y-1.5">
						<div className="flex items-center justify-between">
							<Label htmlFor="vllm-import-config">{t("config")}</Label>
							<Button type="button" variant="outline" size="sm" onClick={() => fileInput.current?.click()} data-testid="vllm-import-upload">
								<FileUp className="size-3.5" />
								{t("upload")}
							</Button>
							<input
								ref={fileInput}
								type="file"
								accept=".yaml,.yml,text/yaml"
								className="hidden"
								onChange={(event) => {
									void loadFile(event.target.files?.[0]);
									event.target.value = "";
								}}
								data-testid="vllm-import-file"
							/>
						</div>
						<Textarea
							id="vllm-import-config"
							className="min-h-72 font-mono text-xs"
							value={config}
							onChange={(event) => edited(() => setConfig(event.target.value))}
							placeholder={t("configPlaceholder")}
							spellCheck={false}
							data-testid="vllm-import-config"
						/>
						<p className="text-muted-foreground text-xs">{t("configHelp")}</p>
					</div>
				</div>

				<div className="space-y-4">
					<div className="grid gap-4 md:grid-cols-2">
						<div className="space-y-1.5">
							<Label htmlFor="vllm-import-name">{t("name")}</Label>
							<Input
								id="vllm-import-name"
								className="font-mono"
								value={name}
								onChange={(event) => edited(() => setName(event.target.value))}
								data-testid="vllm-import-name"
							/>
							<p className="text-muted-foreground text-xs">{t("nameHelp")}</p>
						</div>
						<div className="space-y-1.5">
							<Label htmlFor="vllm-import-priority">{t("priorityBase")}</Label>
							<Input
								id="vllm-import-priority"
								type="text"
								inputMode="numeric"
								value={priorityBase}
								onChange={(event) => edited(() => setPriorityBase(event.target.value))}
								placeholder="1000" // i18n-ignore (number)
								data-testid="vllm-import-priority"
							/>
							<p className="text-muted-foreground text-xs">{t("priorityBaseHelp")}</p>
						</div>
						<div className="space-y-1.5">
							<Label htmlFor="vllm-import-scope">{tm("routing.scope")}</Label>
							<Select value={scope} onValueChange={(value) => edited(() => setScope(value))}>
								<SelectTrigger id="vllm-import-scope" className="w-full" data-testid="vllm-import-scope">
									<SelectValue />
								</SelectTrigger>
								<SelectContent>
									{ROUTING_RULE_SCOPES.map((option) => (
										<SelectItem key={option.value} value={option.value}>
											{option.value in SCOPE_KEYS ? tm(SCOPE_KEYS[option.value as keyof typeof SCOPE_KEYS]) : option.label}
										</SelectItem>
									))}
								</SelectContent>
							</Select>
						</div>
						{scope !== "global" && (
							<div className="space-y-1.5">
								<Label htmlFor="vllm-import-scope-id">{t("scopeId")}</Label>
								<Input
									id="vllm-import-scope-id"
									className="font-mono"
									value={scopeId}
									onChange={(event) => edited(() => setScopeId(event.target.value))}
									data-testid="vllm-import-scope-id"
								/>
							</div>
						)}
					</div>

					<div className="space-y-2">
						<div className="flex items-center justify-between">
							<div>
								<Label>{t("modelMap")}</Label>
								<p className="text-muted-foreground text-xs">{t("modelMapHelp")}</p>
							</div>
							<Button
								type="button"
								variant="outline"
								size="sm"
								onClick={() => edited(() => setModelRows((rows) => [...rows, { from: "", to: "" }]))}
								data-testid="vllm-import-model-add"
							>
								<Plus className="size-3.5" />
								{t("addModel")}
							</Button>
						</div>
						{modelRows.map((row, index) => (
							<div key={index} className="flex items-center gap-2">
								<Input
									className="font-mono"
									aria-label={t("modelFrom")}
									placeholder={t("modelFrom")}
									value={row.from}
									onChange={(event) => edited(() => setRow(index, { from: event.target.value }))}
									data-testid={`vllm-import-model-from-${index}`}
								/>
								<span className="text-muted-foreground">→</span>
								<Input
									className="font-mono"
									aria-label={t("modelTo")}
									placeholder="openai/gpt-4o" // i18n-ignore (model example)
									value={row.to}
									onChange={(event) => edited(() => setRow(index, { to: event.target.value }))}
									data-testid={`vllm-import-model-to-${index}`}
								/>
								<Button
									type="button"
									variant="ghost"
									size="icon"
									className="size-8 shrink-0"
									aria-label={t("removeModel")}
									onClick={() => edited(() => setModelRows((rows) => rows.filter((_, i) => i !== index)))}
								>
									<Trash2 className="size-4" />
								</Button>
							</div>
						))}
					</div>

					<div className="flex flex-wrap items-center justify-end gap-2">
						<Button type="button" variant="outline" onClick={() => void run(true)} disabled={isLoading} data-testid="vllm-import-dry-run">
							{isLoading ? <LoaderCircle className="size-4 animate-spin" /> : <FlaskConical className="size-4" />}
							{t("dryRun")}
						</Button>
						<Button
							type="button"
							onClick={() => void run(false)}
							disabled={isLoading || !canCreate || !planned || result?.applied === true}
							title={planned ? undefined : t("applyNeedsDryRun")}
							data-testid="vllm-import-apply"
						>
							<Upload className="size-4" />
							{t("apply")}
						</Button>
					</div>
					{error && (
						<p className="text-destructive text-sm" role="alert" data-testid="vllm-import-error">
							{error}
						</p>
					)}
				</div>
			</div>

			{result && plan && (
				<div className="space-y-4" data-testid="vllm-import-result">
					<div className="flex flex-wrap items-center gap-2 text-sm">
						<Badge variant={result.applied ? "success" : "secondary"}>{result.applied ? t("statusApplied") : t("statusDryRun")}</Badge>
						<span className="text-muted-foreground font-mono text-xs">{plan.origin}</span>
					</div>
					<div className="grid gap-3 sm:grid-cols-4 lg:grid-cols-7" data-testid="vllm-import-counts">
						{(
							[
								["signals", plan.signals.length],
								["projections", plan.projections.length],
								["rules", plan.rules.length],
								["routers", plan.routers?.length ?? 0],
								[
									"removed",
									(plan.remove?.signals?.length ?? 0) +
										(plan.remove?.projections?.length ?? 0) +
										(plan.remove?.rules?.length ?? 0) +
										(plan.remove?.routers?.length ?? 0),
								],
								["errors", result.report.errors ?? 0],
								["warnings", result.report.warnings ?? 0],
							] as const
						).map(([key, count]) => (
							<div key={key} className="rounded-sm border p-3">
								<p className="text-muted-foreground text-xs">{t(`counts.${key}`)}</p>
								<p className="text-lg font-semibold tabular-nums" data-testid={`vllm-import-count-${key}`}>
									{count}
								</p>
							</div>
						))}
					</div>

					<div className="space-y-2">
						<Label>{t("lossesTitle")}</Label>
						{losses.length === 0 ? (
							<p className="text-muted-foreground text-sm">{t("noLosses")}</p>
						) : (
							<div className="overflow-hidden rounded-sm border">
								<Table data-testid="vllm-import-losses">
									<TableHeader>
										<TableRow>
											<TableHead className="w-24">{t("lossColumns.severity")}</TableHead>
											<TableHead>{t("lossColumns.path")}</TableHead>
											<TableHead>{t("lossColumns.reason")}</TableHead>
										</TableRow>
									</TableHeader>
									<TableBody>
										{losses.map((loss, index) => (
											<TableRow key={index}>
												<TableCell>
													<Badge variant={lossBadgeVariant(loss.severity)}>{t(`severity.${loss.severity}`)}</Badge>
												</TableCell>
												<TableCell className="font-mono text-xs break-all">
													{loss.path}
													{loss.item ? <span className="text-muted-foreground"> · {loss.item}</span> : null}
												</TableCell>
												<TableCell className="text-sm">{loss.reason}</TableCell>
											</TableRow>
										))}
									</TableBody>
								</Table>
							</div>
						)}
					</div>

					<div className="space-y-2">
						<Label>{t("rulesTitle")}</Label>
						<div className="overflow-hidden rounded-sm border">
							<Table data-testid="vllm-import-rules">
								<TableHeader>
									<TableRow>
										<TableHead className="w-20">{t("ruleColumns.priority")}</TableHead>
										<TableHead>{t("ruleColumns.name")}</TableHead>
										<TableHead>{t("ruleColumns.target")}</TableHead>
										<TableHead>{t("ruleColumns.actions")}</TableHead>
										<TableHead>{t("ruleColumns.condition")}</TableHead>
									</TableRow>
								</TableHeader>
								<TableBody>
									{plan.rules.map((rule) => (
										<TableRow key={rule.name}>
											<TableCell className="tabular-nums">{rule.priority ?? ""}</TableCell>
											<TableCell>
												<div className="flex items-center gap-2">
													<span className="font-mono text-sm">{rule.name}</span>
													{rule.enabled === false && <Badge variant="warning">{t("disabled")}</Badge>}
												</div>
											</TableCell>
											<TableCell className="font-mono text-xs">
												{(rule.targets ?? []).map((target) => [target.provider, target.model].filter(Boolean).join("/")).join(", ") || "—"}
											</TableCell>
											<TableCell className="text-xs">
												{(rule.actions ?? []).map((action) => tm(`ruleActions.types.${action.type}`)).join(", ") || "—"}
											</TableCell>
											<TableCell className="max-w-[28rem] font-mono text-xs break-all">{rule.cel_expression || "—"}</TableCell>
										</TableRow>
									))}
								</TableBody>
							</Table>
						</div>
					</div>

					{(plan.routers?.length ?? 0) > 0 && (
						<div className="space-y-2">
							<Label>{t("routersTitle")}</Label>
							<div className="overflow-hidden rounded-sm border">
								<Table data-testid="vllm-import-routers">
									<TableHeader>
										<TableRow>
											<TableHead>{t("routerColumns.name")}</TableHead>
											<TableHead className="w-32">{t("routerColumns.classifier")}</TableHead>
											<TableHead>{t("routerColumns.candidates")}</TableHead>
										</TableRow>
									</TableHeader>
									<TableBody>
										{(plan.routers ?? []).map((router) => (
											<TableRow key={router.id}>
												<TableCell>
													<div className="flex items-center gap-2">
														<span className="font-mono text-sm">{router.name}</span>
														{router.routing?.enabled === false && <Badge variant="warning">{t("disabled")}</Badge>}
													</div>
												</TableCell>
												<TableCell className="font-mono text-xs">{router.classifier}</TableCell>
												<TableCell className="font-mono text-xs">
													{(router.targets ?? []).map((target) => [target.provider, target.model].filter(Boolean).join("/")).join(", ") ||
														"—"}
												</TableCell>
											</TableRow>
										))}
									</TableBody>
								</Table>
							</div>
						</div>
					)}
				</div>
			)}
		</div>
	);
}
