import { APPLY_POINT_KEY } from "./policySheet";
import { RbacResource, RbacOperation, useRbac } from "@enterprise/lib";
import FullPageLoader from "@/components/fullPageLoader";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import {
	getErrorMessage,
	useExportGuardrailFindingsMutation,
	useGetGuardrailFindingsQuery,
	useGetPermissionPoliciesQuery,
	useReviewGuardrailFindingsMutation,
	useSavePermissionPolicyMutation,
} from "@/lib/store";
import type {
	FindingDecision,
	FindingFilter,
	FindingLocalResult,
	FindingNgilaResult,
	FindingReviewRequest,
	FindingSpan,
	FindingVerdict,
	GuardrailFinding,
	HandledBy,
} from "@/lib/types/guardrailFindings";
import { AGENT_ACTION_LISTS, type AgentActionList } from "@/lib/types/guardrailPolicies";
import { cn } from "@/lib/utils";
import { Link } from "@tanstack/react-router";
import { formatDistanceToNow } from "date-fns";
import { Check, Download, ShieldCheck, Wrench } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { applyFix, decidedByBuiltin, isAgentAction, isMistake, type ListFix, suggestFix } from "./findingsFix";
import { EmptyState, LoadError, PageHeader } from "./shared";

const REVIEWED = ["unreviewed", "reviewed", "all"] as const;
type ReviewedFilter = (typeof REVIEWED)[number];
const DECISIONS = ["all", "blocked", "redact", "allow"] as const;
type DecisionFilter = (typeof DECISIONS)[number];
const PERIODS = ["24h", "7d", "30d", "all"] as const;
type Period = (typeof PERIODS)[number];
const PERIOD_MS: Record<Period, number | undefined> = {
	"24h": 86_400_000,
	"7d": 7 * 86_400_000,
	"30d": 30 * 86_400_000,
	all: undefined,
};
const PAGE = 50;
const pointKey = (point: string) => APPLY_POINT_KEY[point as keyof typeof APPLY_POINT_KEY] ?? point;
const HANDLED: ("all" | HandledBy)[] = ["all", "user_block", "user_allow", "user_ask", "builtin", "ngila"];
type HandledFilter = (typeof HANDLED)[number];
const VERDICTS: FindingVerdict[] = ["correct", "false_positive", "false_negative"];

/** Keyboard verdicts: key → side and verdict. */
export const VERDICT_KEYS: Record<string, { side: "local" | "ngila"; verdict: FindingVerdict }> = {
	"1": { side: "local", verdict: "correct" },
	"2": { side: "local", verdict: "false_positive" },
	"3": { side: "local", verdict: "false_negative" },
	"4": { side: "ngila", verdict: "correct" },
	"5": { side: "ngila", verdict: "false_positive" },
	"6": { side: "ngila", verdict: "false_negative" },
};

const DECISION_VARIANT: Record<FindingDecision | "ask", "destructive" | "warning" | "secondary" | "outline"> = {
	hard_block: "destructive",
	soft_block: "warning",
	redact: "secondary",
	ask: "outline",
	allow: "outline",
};

/** The API filter for the view's choices. Exported for tests. */
export function filterOf(
	reviewed: ReviewedFilter,
	decision: DecisionFilter,
	from: number | undefined,
	q: string,
	handled: HandledFilter = "all",
): FindingFilter {
	const f: FindingFilter = {};
	if (handled !== "all") f.handled_by = handled;
	if (reviewed !== "all") f.reviewed = reviewed === "reviewed";
	if (decision === "blocked") f.decision = "soft_block,hard_block";
	else if (decision !== "all") f.decision = decision;
	if (from !== undefined) f.from = from;
	if (q.trim()) f.q = q.trim();
	return f;
}

/** Splits `content` into plain and highlighted parts. Span offsets are UTF-8 bytes. Exported for tests. */
export function highlight(content: string, spans: FindingSpan[]): { text: string; label?: string }[] {
	if (spans.length === 0) return [{ text: content }];
	const bytes = new TextEncoder().encode(content);
	const dec = new TextDecoder();
	const out: { text: string; label?: string }[] = [];
	let at = 0;
	for (const s of [...spans].sort((a, b) => a.start - b.start)) {
		if (s.start < at || s.end > bytes.length || s.start >= s.end) continue;
		if (s.start > at) out.push({ text: dec.decode(bytes.slice(at, s.start)) });
		out.push({ text: dec.decode(bytes.slice(s.start, s.end)), label: s.label });
		at = s.end;
	}
	if (at < bytes.length) out.push({ text: dec.decode(bytes.slice(at)) });
	return out;
}

/** One line on what the local detectors said. Exported for tests. */
export function localSummary(local: FindingLocalResult[]): string {
	const cats = local.flatMap((l) => (l.detections.length ? l.detections.map((d) => d.category) : [l.provider]));
	return [...new Set(cats)].join(", ");
}

/** One line on what Ngila said, or `undefined` when it was not asked. Exported for tests. */
export function ngilaSummary(ngila: FindingNgilaResult[]): { status: FindingNgilaResult["status"]; text: string } | undefined {
	if (ngila.length === 0) return undefined;
	const first = ngila.find((n) => n.escalation) ?? ngila[0];
	const cats = [...new Set(ngila.flatMap((n) => n.categories))];
	return { status: first.status, text: cats.length ? cats.join(", ") : first.decision };
}

function relative(ms: number) {
	return formatDistanceToNow(new Date(ms), { addSuffix: true });
}

function VerdictButtons({
	value,
	onChange,
	disabled,
	testid,
}: {
	value: FindingVerdict | null;
	onChange: (v: FindingVerdict | null) => void;
	disabled?: boolean;
	testid: string;
}) {
	const { t } = useTranslation("guardrails");
	return (
		<div className="flex flex-wrap gap-1">
			{VERDICTS.map((v) => (
				<Button
					key={v}
					size="sm"
					variant={value === v ? (v === "correct" ? "default" : "destructive") : "outline"}
					disabled={disabled}
					onClick={() => onChange(value === v ? null : v)}
					data-testid={`${testid}-${v}`}
				>
					{v === "correct" && <Check className="size-3.5" />}
					{t(`findings.review.${v}`)}
				</Button>
			))}
		</div>
	);
}

function VerdictMark({ value }: { value: FindingVerdict | null }) {
	const { t } = useTranslation("guardrails");
	if (value === "correct") return <Check className="size-3.5 text-green-600" />;
	if (value) return <span className="text-destructive font-semibold">{t(`findings.review.short.${value}`)}</span>;
	return <span className="text-muted-foreground">·</span>;
}

function Panel({ title, children, actions }: { title: string; children: ReactNode; actions?: ReactNode }) {
	return (
		<section className="flex min-w-0 flex-col gap-3 rounded-md border p-4">
			<div className="flex flex-wrap items-center justify-between gap-2">
				<h3 className="text-sm font-semibold">{title}</h3>
				{actions}
			</div>
			{children}
		</section>
	);
}

function FindingSheet({
	finding,
	onOpenChange,
	review,
	busy,
	onFix,
	canFix,
}: {
	finding: GuardrailFinding | undefined;
	onOpenChange: (open: boolean) => void;
	review: (r: Omit<FindingReviewRequest, "ids">, ids?: number[]) => void;
	busy: boolean;
	onFix: (f: GuardrailFinding) => void;
	canFix: boolean;
}) {
	const { t } = useTranslation("guardrails");
	const [note, setNote] = useState("");
	useEffect(() => setNote(finding?.review.note ?? ""), [finding?.id, finding?.review.note]);
	const parts = useMemo(() => (finding ? highlight(finding.content, finding.spans) : []), [finding]);
	if (!finding) return null;
	const ids = [finding.id];
	const builtin = decidedByBuiltin(finding);
	return (
		<Sheet open onOpenChange={onOpenChange}>
			<SheetContent className="flex w-full flex-col gap-0 overflow-y-auto p-0 sm:max-w-6xl" data-testid="guardrail-finding-sheet">
				<SheetHeader className="border-b p-6">
					<SheetTitle className="flex flex-wrap items-center gap-2">
						<Badge variant={DECISION_VARIANT[finding.decision]}>{t(`findings.decisions.${finding.decision}`)}</Badge>
						<span>{finding.policies.join(", ") || "—"}</span>
					</SheetTitle>
					<SheetDescription className="flex flex-wrap gap-x-3 gap-y-1">
						<span title={new Date(finding.created_at).toISOString()}>{relative(finding.created_at)}</span>
						<span>{finding.surface}</span>
						{finding.agent && <span>{finding.agent}</span>}
						<span>{t(`applyPoints.${pointKey(finding.point)}`, { defaultValue: finding.point })}</span>
						{finding.tool_name && <span className="font-mono">{finding.tool_name}</span>}
						{finding.session && <span className="font-mono">{finding.session}</span>}
						{finding.log_id && (
							<Link to="/workspace/logs" search={{ selected_log: finding.log_id } as never} className="underline">
								{t("findings.openLog")}
							</Link>
						)}
					</SheetDescription>
					<HandledChips handled={finding.handled_by} />
					{Object.entries(finding.human_reviews ?? {}).map(([policy, status]) => (
						<p className="text-sm" key={policy}>
							{policy} · {t("review.human")} ·{" "}
							{t(status.endsWith("_approved") ? "review.approved" : status.endsWith("_timeout") ? "review.expired" : "review.denied")}
						</p>
					))}
					{finding.reason && <p className="text-sm">{finding.reason}</p>}
				</SheetHeader>
				<div className="grid gap-4 p-6 lg:grid-cols-3">
					<Panel title={t("findings.panels.original")}>
						{finding.routine && <p className="text-muted-foreground text-sm">{t("permissions.routine")}</p>}
						{finding.truncated && <p className="text-muted-foreground text-xs">{t("findings.truncated")}</p>}
						{finding.tool_calls.length > 0 && (
							<pre className="bg-muted max-h-48 overflow-auto rounded p-2 text-xs whitespace-pre-wrap">
								{finding.tool_calls.map((c) => `${c.name} ${JSON.stringify(c.input, null, 2)}`).join("\n")}
							</pre>
						)}
						{finding.content && (
							<pre
								className="max-h-[50vh] overflow-auto rounded border p-2 text-xs break-words whitespace-pre-wrap"
								data-testid="guardrail-finding-content"
							>
								{parts.map((p, i) =>
									p.label ? (
										<mark key={i} title={p.label} className="rounded bg-yellow-200 px-0.5 dark:bg-yellow-800">
											{p.text}
										</mark>
									) : (
										<span key={i}>{p.text}</span>
									),
								)}
							</pre>
						)}
					</Panel>
					<Panel
						title={t("findings.panels.local")}
						actions={
							<VerdictButtons
								value={finding.review.local}
								disabled={busy || finding.local.length === 0}
								onChange={(v) => review({ local: v }, ids)}
								testid="finding-local"
							/>
						}
					>
						{finding.local.length === 0 && <p className="text-muted-foreground text-sm">{t("findings.noLocal")}</p>}
						{finding.local.map((l, i) => (
							<div key={i} className="flex flex-col gap-1 text-sm">
								<div className="flex flex-wrap items-center gap-2">
									<Badge variant={DECISION_VARIANT[l.decision]}>{t(`findings.decisions.${l.decision}`)}</Badge>
									<span className="font-medium">{l.policy}</span>
									<span className="text-muted-foreground text-xs">{l.provider}</span>
								</div>
								<div className="flex flex-wrap gap-1">
									{l.detections.map((d, j) => (
										<Badge key={j} variant="outline" className="font-mono" title={d.description}>
											{d.category}
										</Badge>
									))}
								</div>
								{l.reason && <p className="text-muted-foreground text-xs">{l.reason}</p>}
								{l.error && <p className="text-destructive text-xs">{l.error}</p>}
							</div>
						))}
						{(isMistake(finding.review.local) || finding.decision === "allow") && (
							<div className="flex flex-col gap-2 border-t pt-3">
								<p className="text-muted-foreground text-xs">{builtin ? t("findings.fix.builtinHint") : t("findings.fix.userHint")}</p>
								<div className="flex flex-wrap gap-2">
									{canFix && finding.tool_calls.length > 0 && (
										<Button size="sm" variant="outline" onClick={() => onFix(finding)} data-testid="finding-fix">
											<Wrench className="size-3.5" />
											{t("findings.fix.open")}
										</Button>
									)}
								</div>
							</div>
						)}
					</Panel>
					<Panel
						title={t("findings.panels.ngila")}
						actions={
							<VerdictButtons
								value={finding.review.ngila}
								disabled={busy || !finding.handled_by.includes("ngila")}
								onChange={(v) => review({ ngila: v }, ids)}
								testid="finding-ngila"
							/>
						}
					>
						{finding.ngila.length === 0 && <p className="text-muted-foreground text-sm">{t("findings.ngilaNotAsked")}</p>}
						{finding.ngila.map((n, i) => (
							<div key={i} className="flex flex-col gap-1 text-sm">
								<div className="flex flex-wrap items-center gap-2">
									<Badge variant={n.status === "judged" ? DECISION_VARIANT[n.decision] : "outline"}>
										{n.status === "judged" ? t(`findings.decisions.${n.decision}`) : t(`findings.ngilaStatus.${n.status}`)}
									</Badge>
									<span className="font-medium">{n.policy}</span>
									{n.escalation && <span className="text-muted-foreground text-xs">{t("findings.escalation")}</span>}
								</div>
								<div className="flex flex-wrap gap-1">
									{n.categories.map((c) => (
										<Badge key={c} variant="outline" className="font-mono">
											{c}
										</Badge>
									))}
								</div>
								{n.reason && <p className="text-muted-foreground text-xs">{n.reason}</p>}
								{n.error && <p className="text-destructive text-xs">{n.error}</p>}
							</div>
						))}
					</Panel>
				</div>
				<div className="flex flex-col gap-2 border-t p-6">
					<label htmlFor="finding-note" className="text-sm font-medium">
						{t("findings.review.note")}
					</label>
					<Textarea id="finding-note" disabled={busy} rows={2} value={note} onChange={(e) => setNote(e.target.value)} />
					<div className="flex justify-between gap-2">
						<p className="text-muted-foreground text-xs">{t("findings.keysHint")}</p>
						<Button
							size="sm"
							variant="outline"
							disabled={busy || note === (finding.review.note ?? "")}
							onClick={() => review({ note: note.trim() ? note : null }, ids)}
						>
							{t("findings.review.saveNote")}
						</Button>
					</div>
				</div>
			</SheetContent>
		</Sheet>
	);
}

function HandledChips({ handled }: { handled: HandledBy[] }) {
	const { t } = useTranslation("guardrails");
	if (!handled?.length) return null;
	return (
		<div className="flex flex-wrap gap-1">
			{handled.map((h) => (
				<Badge key={h} variant={h === "ngila" ? "secondary" : "outline"} className="text-[11px]">
					{t(`findings.handledBy.${h}`)}
				</Badge>
			))}
		</div>
	);
}

/** Change the user's own agent-action lists from a finding. */
function FixDialog({ finding, onClose }: { finding: GuardrailFinding | undefined; onClose: () => void }) {
	const { t } = useTranslation("guardrails");
	const policiesQuery = useGetPermissionPoliciesQuery();
	const [save, saveState] = useSavePermissionPolicyMutation();
	const policies = useMemo(() => (policiesQuery.data ?? []).filter(isAgentAction), [policiesQuery.data]);
	const [fix, setFix] = useState<ListFix | undefined>();
	const [removeException, setRemoveException] = useState(true);
	useEffect(() => {
		if (!finding) return;
		setFix(suggestFix(finding, policiesQuery.data ?? []));
		setRemoveException(true);
	}, [finding, policiesQuery.data]);
	if (!finding) return null;
	const submit = async () => {
		if (!fix) return;
		const policy = policies.find((p) => p.name === fix.policy);
		if (!policy) return;
		try {
			await save(applyFix(policy, { ...fix, removeException: removeException ? fix.removeException : undefined })).unwrap();
			toast.success(t("findings.fix.saved", { policy: policy.name }));
			onClose();
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};
	return (
		<Dialog open onOpenChange={(o) => !o && onClose()}>
			<DialogContent className="sm:max-w-xl" data-testid="finding-fix-dialog">
				<DialogHeader>
					<DialogTitle>{t("findings.fix.title")}</DialogTitle>
					<DialogDescription>{t("findings.fix.description")}</DialogDescription>
				</DialogHeader>
				{!fix ? (
					<p className="text-muted-foreground text-sm">{t("findings.fix.noPolicy")}</p>
				) : (
					<div className="flex flex-col gap-4">
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="flex flex-col gap-2">
								<Label>{t("findings.fix.policy")}</Label>
								<Select value={fix.policy} onValueChange={(v) => setFix({ ...fix, policy: v })}>
									<SelectTrigger>
										<SelectValue />
									</SelectTrigger>
									<SelectContent>
										{policies.map((p) => (
											<SelectItem key={p.name} value={p.name}>
												{p.name}
											</SelectItem>
										))}
									</SelectContent>
								</Select>
							</div>
							<div className="flex flex-col gap-2">
								<Label>{t("findings.fix.list")}</Label>
								<Select value={fix.list} onValueChange={(v) => setFix({ ...fix, list: v as AgentActionList })}>
									<SelectTrigger data-testid="finding-fix-list">
										<SelectValue />
									</SelectTrigger>
									<SelectContent>
										{AGENT_ACTION_LISTS.map((l) => (
											<SelectItem key={l} value={l}>
												{t(`policyEditor.lists.${l}`)}
											</SelectItem>
										))}
									</SelectContent>
								</Select>
							</div>
						</div>
						<div className="flex flex-col gap-2">
							<Label htmlFor="finding-fix-pattern">{t("findings.fix.pattern")}</Label>
							<Input
								id="finding-fix-pattern"
								className="font-mono text-sm"
								spellCheck={false}
								value={fix.pattern}
								onChange={(e) => setFix({ ...fix, pattern: e.target.value })}
								data-testid="finding-fix-pattern"
							/>
							<p className="text-muted-foreground text-xs">{t(`policyEditor.listHelp.${fix.list}`)}</p>
						</div>
						{fix.removeException && (
							<label className="flex items-start gap-2 text-sm">
								<Checkbox checked={removeException} onCheckedChange={(v) => setRemoveException(v === true)} />
								<span>
									{t("findings.fix.removeException")} <code className="font-mono">{fix.removeException}</code>
									<span className="text-muted-foreground block text-xs">{t("findings.fix.removeExceptionHint")}</span>
								</span>
							</label>
						)}
					</div>
				)}
				<DialogFooter>
					<Button variant="outline" onClick={onClose}>
						{t("findings.cancel")}
					</Button>
					<Button
						disabled={!fix || saveState.isLoading || (!fix.pattern.trim() && !(fix.removeException && removeException))}
						onClick={submit}
						data-testid="finding-fix-save"
					>
						{t("findings.fix.save")}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}

function isTyping(el: EventTarget | null) {
	if (!(el instanceof HTMLElement)) return false;
	return el.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName) || el.getAttribute("role") === "combobox";
}

export default function FindingsView({ permissions = false }: { permissions?: boolean }) {
	const { t } = useTranslation("guardrails");
	const [reviewed, setReviewed] = useState<ReviewedFilter>(permissions ? "all" : "unreviewed");
	const [decision, setDecision] = useState<DecisionFilter>("all");
	const [handled, setHandled] = useState<HandledFilter>("all");
	const [fixing, setFixing] = useState<GuardrailFinding | undefined>();
	const policiesQuery = useGetPermissionPoliciesQuery(undefined, { skip: !permissions });
	const canUpdate = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Update);
	const canFix = permissions && canUpdate && (policiesQuery.data ?? []).some(isAgentAction);
	const [period, setPeriod] = useState<Period>("7d");
	const [q, setQ] = useState("");
	const [offset, setOffset] = useState(0);
	const [selected, setSelected] = useState<Set<number>>(new Set());
	const [active, setActive] = useState(0);
	const [openId, setOpenId] = useState<number | undefined>();

	// Fixed per choice of period, so the query does not change on every render.
	const from = useMemo(() => {
		const ms = PERIOD_MS[period];
		return ms === undefined ? undefined : Date.now() - ms;
	}, [period]);
	const filter = useMemo(() => filterOf(reviewed, decision, from, q, handled), [reviewed, decision, from, q, handled]);
	const query = useGetGuardrailFindingsQuery({ permissions, ...filter, limit: PAGE, offset }, { pollingInterval: 15000 });
	const [reviewFindings, reviewState] = useReviewGuardrailFindingsMutation();
	const [exportFindings, exportState] = useExportGuardrailFindingsMutation();
	const findings = useMemo(() => query.data?.findings ?? [], [query.data]);
	const count = query.data?.count ?? 0;
	const open = findings.find((f) => f.id === openId);

	const resetPage = () => {
		setOffset(0);
		setSelected(new Set());
		setActive(0);
	};

	const review = useCallback(
		async (r: Omit<FindingReviewRequest, "ids">, ids?: number[]) => {
			const target = ids ?? [...selected];
			if (!canUpdate || target.length === 0) return;
			try {
				const res = await reviewFindings({ permissions, ids: target, ...r }).unwrap();
				toast.success(t("findings.review.done", { count: res.updated }));
				if (!ids) setSelected(new Set());
			} catch (err) {
				toast.error(getErrorMessage(err));
			}
		},
		[reviewFindings, selected, t, permissions, canUpdate],
	);

	const download = async () => {
		try {
			const text = await exportFindings({ ...filter, permissions }).unwrap();
			const url = URL.createObjectURL(new Blob([text], { type: "application/x-ndjson" }));
			const a = document.createElement("a");
			a.href = url;
			a.download = permissions ? "permission-decisions.jsonl" : "guardrail-findings.jsonl";
			a.click();
			URL.revokeObjectURL(url);
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	// j/k move, x selects, Enter opens, 1–6 give verdicts (to the selection, or the row under the cursor).
	useEffect(() => {
		const onKey = (e: KeyboardEvent) => {
			if (e.metaKey || e.ctrlKey || e.altKey || isTyping(e.target) || findings.length === 0 || fixing) return;
			const cur = findings[Math.min(active, findings.length - 1)];
			if (e.key === "j" || e.key === "k") {
				const next = Math.max(0, Math.min(findings.length - 1, active + (e.key === "j" ? 1 : -1)));
				setActive(next);
				if (openId !== undefined) setOpenId(findings[next].id);
			} else if (canUpdate && e.key === "x" && cur) {
				setSelected((s) => {
					const n = new Set(s);
					if (n.has(cur.id)) n.delete(cur.id);
					else n.add(cur.id);
					return n;
				});
			} else if (e.key === "Enter" && cur && openId === undefined) {
				setOpenId(cur.id);
			} else if (canUpdate && VERDICT_KEYS[e.key] && cur) {
				const { side, verdict } = VERDICT_KEYS[e.key];
				const batch = selected.size > 0 && openId === undefined;
				void review({ [side]: verdict }, batch ? undefined : [cur.id]);
			} else {
				return;
			}
			e.preventDefault();
		};
		window.addEventListener("keydown", onKey);
		return () => window.removeEventListener("keydown", onKey);
	}, [findings, active, openId, selected, review, fixing, canUpdate]);

	if (query.isLoading) return <FullPageLoader />;

	const pageIds = findings.map((f) => f.id);
	const allSelected = pageIds.length > 0 && pageIds.every((id) => selected.has(id));
	const someSelected = pageIds.some((id) => selected.has(id));

	return (
		<div className="flex flex-col gap-4" data-testid="guardrail-findings-view">
			<PageHeader
				title={t(permissions ? "permissions.decisions" : "findings.title")}
				description={t(permissions ? "permissions.decisionsHelp" : "findings.description")}
				actions={
					<Button variant="outline" size="sm" onClick={download} disabled={exportState.isLoading} data-testid="guardrail-findings-export">
						<Download className="size-4" />
						{t("findings.export")}
					</Button>
				}
			/>

			<div className="flex flex-wrap items-center gap-2">
				<Select
					value={reviewed}
					onValueChange={(v) => {
						setReviewed(v as ReviewedFilter);
						resetPage();
					}}
				>
					<SelectTrigger className="w-40" data-testid="guardrail-findings-reviewed">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						{REVIEWED.map((o) => (
							<SelectItem key={o} value={o}>
								{t(`findings.reviewedFilter.${o}`)}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
				<Select
					value={decision}
					onValueChange={(v) => {
						setDecision(v as DecisionFilter);
						resetPage();
					}}
				>
					<SelectTrigger className="w-40" data-testid="guardrail-findings-decision">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						{DECISIONS.map((o) => (
							<SelectItem key={o} value={o}>
								{t(`findings.decisionFilter.${o}`)}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
				<Select
					value={period}
					onValueChange={(v) => {
						setPeriod(v as Period);
						resetPage();
					}}
				>
					<SelectTrigger className="w-36" data-testid="guardrail-findings-period">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						{PERIODS.map((p) => (
							<SelectItem key={p} value={p}>
								{t(`findings.periods.${p}`)}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
				<Select
					value={handled}
					onValueChange={(v) => {
						setHandled(v as HandledFilter);
						resetPage();
					}}
				>
					<SelectTrigger className="w-48" data-testid="guardrail-findings-handled">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						{HANDLED.map((h) => (
							<SelectItem key={h} value={h}>
								{t(`findings.handledFilter.${h}`)}
							</SelectItem>
						))}
					</SelectContent>
				</Select>
				<Input
					className="w-56"
					placeholder={t("findings.search")}
					value={q}
					onChange={(e) => {
						setQ(e.target.value);
						resetPage();
					}}
					data-testid="guardrail-findings-search"
				/>
				<span className="text-muted-foreground ml-auto text-xs">{t("findings.keysHint")}</span>
			</div>

			{selected.size > 0 && (
				<div className="bg-muted/50 flex flex-wrap items-center gap-2 rounded-md border px-3 py-2" data-testid="guardrail-findings-batch">
					<span className="text-sm font-medium">{t("findings.selected", { count: selected.size })}</span>
					{(["local", "ngila"] as const).map((side) =>
						VERDICTS.map((v) => (
							<Button
								key={`${side}-${v}`}
								size="sm"
								variant="outline"
								disabled={!canUpdate || reviewState.isLoading}
								onClick={() => review({ [side]: v })}
								data-testid={`guardrail-findings-batch-${side}-${v}`}
							>
								{t(`findings.batch.${side}`, { verdict: t(`findings.review.${v}`) })}
							</Button>
						)),
					)}
					<Button
						size="sm"
						variant="ghost"
						disabled={!canUpdate || reviewState.isLoading}
						onClick={() => review({ local: null, ngila: null, note: null })}
					>
						{t("findings.batch.clear")}
					</Button>
					<Button size="sm" variant="ghost" className="ml-auto" onClick={() => setSelected(new Set())}>
						{t("findings.batch.deselect")}
					</Button>
				</div>
			)}

			{query.isError && <LoadError error={query.error} onRetry={query.refetch} />}

			{!query.isError && findings.length === 0 ? (
				<EmptyState
					icon={<ShieldCheck className="size-12" strokeWidth={1} />}
					title={t("findings.empty")}
					hint={t(permissions ? "permissions.decisionsHelp" : "findings.emptyHint")}
				/>
			) : (
				findings.length > 0 && (
					<div className="rounded-md border">
						<Table>
							<TableHeader>
								<TableRow>
									<TableHead className="w-8">
										<Checkbox
											disabled={!canUpdate}
											checked={allSelected ? true : someSelected ? "indeterminate" : false}
											onCheckedChange={(v) =>
												setSelected((s) => {
													const n = new Set(s);
													for (const id of pageIds) {
														if (v === true) n.add(id);
														else n.delete(id);
													}
													return n;
												})
											}
											aria-label={t("findings.selectAll")}
											data-testid="guardrail-findings-select-all"
										/>
									</TableHead>
									<TableHead>{t("findings.columns.time")}</TableHead>
									<TableHead>{t("findings.columns.surface")}</TableHead>
									<TableHead>{t("findings.columns.policy")}</TableHead>
									<TableHead>{t("findings.columns.decision")}</TableHead>
									<TableHead>{t("findings.columns.local")}</TableHead>
									<TableHead>{t("findings.columns.ngila")}</TableHead>
									<TableHead>{t("findings.columns.review")}</TableHead>
								</TableRow>
							</TableHeader>
							<TableBody>
								{findings.map((f, i) => {
									const ngila = ngilaSummary(f.ngila);
									return (
										<TableRow
											key={f.id}
											data-testid={`guardrail-finding-${f.id}`}
											data-state={selected.has(f.id) ? "selected" : undefined}
											className={cn("cursor-pointer", i === active && "ring-primary/40 ring-2 ring-inset")}
											onClick={() => {
												setActive(i);
												setOpenId(f.id);
											}}
										>
											<TableCell onClick={(e) => e.stopPropagation()}>
												<Checkbox
													disabled={!canUpdate}
													checked={selected.has(f.id)}
													onCheckedChange={(v) =>
														setSelected((s) => {
															const n = new Set(s);
															if (v === true) n.add(f.id);
															else n.delete(f.id);
															return n;
														})
													}
													aria-label={t("findings.selectRow")}
												/>
											</TableCell>
											<TableCell className="whitespace-nowrap" title={new Date(f.created_at).toISOString()}>
												{relative(f.created_at)}
											</TableCell>
											<TableCell className="whitespace-nowrap">
												<div>{f.surface}</div>
												<div className="text-muted-foreground text-xs">
													{permissions && f.tool_name ? f.tool_name + " · " : null}
													{(!permissions && f.tool_name) ||
														t(`applyPoints.${pointKey(f.point)}`, {
															defaultValue: f.point,
														})}
												</div>
											</TableCell>
											<TableCell className="max-w-[200px]">
												<div className="truncate font-medium">{f.policies.join(", ") || "—"}</div>
												<HandledChips handled={f.handled_by} />
											</TableCell>
											<TableCell>
												<Badge variant={DECISION_VARIANT[f.decision]}>{t(`findings.decisions.${f.decision}`)}</Badge>
											</TableCell>
											<TableCell className="max-w-[220px] truncate font-mono text-xs" title={localSummary(f.local)}>
												{localSummary(f.local) || "—"}
											</TableCell>
											<TableCell className="max-w-[220px] text-xs">
												{ngila ? (
													<span className="flex items-center gap-1 truncate">
														{ngila.status !== "judged" && <Badge variant="outline">{t(`findings.ngilaStatus.${ngila.status}`)}</Badge>}
														<span className="truncate font-mono">{ngila.status === "judged" ? ngila.text : ""}</span>
													</span>
												) : (
													<span className="text-muted-foreground">{t("findings.notAsked")}</span>
												)}
											</TableCell>
											<TableCell>
												<span className="flex items-center gap-2 text-xs" title={f.review.note ?? undefined}>
													<span className="flex items-center gap-0.5">
														{t("findings.localShort")} <VerdictMark value={f.review.local} />
													</span>
													<span className="flex items-center gap-0.5">
														{t("findings.ngilaShort")} <VerdictMark value={f.review.ngila} />
													</span>
												</span>
											</TableCell>
										</TableRow>
									);
								})}
							</TableBody>
						</Table>
					</div>
				)
			)}

			{(offset > 0 || offset + findings.length < count) && (
				<div className="flex items-center justify-end gap-2">
					<span className="text-muted-foreground text-xs">
						{t("findings.range", { from: offset + 1, to: offset + findings.length, count })}
					</span>
					<Button
						variant="outline"
						size="sm"
						disabled={offset === 0}
						onClick={() => {
							setOffset(Math.max(0, offset - PAGE));
							setActive(0);
						}}
					>
						{t("findings.previous")}
					</Button>
					<Button
						variant="outline"
						size="sm"
						disabled={offset + findings.length >= count}
						onClick={() => {
							setOffset(offset + PAGE);
							setActive(0);
						}}
					>
						{t("findings.next")}
					</Button>
				</div>
			)}

			<FindingSheet
				finding={open}
				onOpenChange={(o) => !o && setOpenId(undefined)}
				review={(r, ids) => void review(r, ids)}
				busy={!canUpdate || reviewState.isLoading}
				onFix={setFixing}
				canFix={canFix}
			/>
			{permissions && <FixDialog finding={fixing} onClose={() => setFixing(undefined)} />}
		</div>
	);
}
