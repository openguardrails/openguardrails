import { Checkbox } from "@/components/ui/checkbox";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import {
	AGENT_ACTION_EXAMPLE,
	permissionLists,
	PERMISSION_POINTS,
	detectOf,
	type GuardrailPolicy,
	type TrustBoundary,
} from "@/lib/types/guardrailPolicies";
import { useTranslation } from "react-i18next";
import { SwitchRow, toggledApply, withDetect } from "../../guardrails/views/templatePolicies";
import { StreamingWarning, APPLY_POINT_KEY } from "../../guardrails/views/policySheet";
import { linesToList, listToLines } from "../../guardrails/views/shared";
import { PermissionSettings } from "./permissionReview";
type FieldsProps = { draft: GuardrailPolicy; setDraft: (policy: GuardrailPolicy) => void };
function Lines({
	id,
	label,
	help,
	value,
	placeholder,
	onChange,
}: {
	id: string;
	label: string;
	help?: string;
	value: unknown;
	placeholder?: string;
	onChange: (v: string[]) => void;
}) {
	// Edited as text and turned into a list on save, so blank lines can be typed.
	return (
		<div className="flex flex-col gap-2">
			<Label htmlFor={id}>{label}</Label>
			<Textarea
				id={id}
				rows={3}
				className="font-mono text-sm"
				spellCheck={false}
				defaultValue={listToLines(value)}
				placeholder={placeholder}
				onChange={(e) => onChange(linesToList(e.target.value))}
			/>
			{help && <p className="text-muted-foreground text-xs">{help}</p>}
		</div>
	);
}

export function AgentActionFields({ draft, setDraft, idPrefix = "builtin-aa" }: FieldsProps & { idPrefix?: string }) {
	const { t } = useTranslation("guardrails");
	const { config } = detectOf(draft);
	const boundary = (config.trust_boundary ?? {}) as TrustBoundary;
	const set = (k: string, v: unknown) => setDraft(withDetect(draft, "agent_action", { ...config, [k]: v }));
	const setBoundary = (k: keyof TrustBoundary, v: string[]) => {
		const next = { ...boundary, [k]: v };
		const empty = Object.values(next).every((l) => !l || l.length === 0);
		set("trust_boundary", empty ? undefined : next);
	};
	return (
		<>
			<section className="flex flex-col gap-4">
				<div>
					<h3 className="text-sm font-semibold">{t("builtins.agentAction.lists")}</h3>
					<p className="text-muted-foreground text-xs">{t("builtins.agentAction.listsHelp")}</p>
				</div>
				<div className="grid gap-3 sm:grid-cols-2">
					{PERMISSION_POINTS.map((point) => (
						<label key={point} className="flex items-center gap-2 rounded-md border p-3 text-sm">
							<Checkbox
								checked={draft.apply_to?.includes(point) ?? false}
								onCheckedChange={(v) => setDraft({ ...draft, apply_to: toggledApply(draft, point, v === true, PERMISSION_POINTS) })}
							/>
							{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
						</label>
					))}
				</div>
				{draft.apply_to?.includes("tool_call") && <StreamingWarning />}
				{permissionLists(config).map((list) => (
					<Lines
						key={list}
						id={`${idPrefix}-${list}`}
						label={t(`policyEditor.lists.${list}`)}
						help={t(`policyEditor.listHelp.${list}`)}
						value={config[list]}
						placeholder={AGENT_ACTION_EXAMPLE[list]}
						onChange={(v) => set(list, v.length ? v : undefined)}
					/>
				))}
				<p className="text-muted-foreground text-xs">{t("policyEditor.listsHelp")}</p>
			</section>
			<section className="flex flex-col gap-4">
				<SwitchRow
					id="builtin-aa-ngila"
					label={t("review.classifier")}
					help={t("policyEditor.listHelp.ask")}
					checked={config.ngila !== false}
					onChange={(v) => set("ngila", v)}
				/>
				<PermissionSettings config={config} set={set} />
			</section>
			<section className="flex flex-col gap-4">
				<div>
					<h3 className="text-sm font-semibold">{t("builtins.agentAction.boundary")}</h3>
					<p className="text-muted-foreground text-xs">{t("builtins.agentAction.boundaryHelp")}</p>
				</div>
				<Lines
					id="builtin-aa-domains"
					label={t("builtins.agentAction.domains")}
					value={boundary.domains}
					placeholder="*.acme.internal"
					onChange={(v) => setBoundary("domains", v)}
				/>
				<Lines
					id="builtin-aa-repos"
					label={t("builtins.agentAction.repos")}
					value={boundary.repos}
					placeholder="github.com/acme/*"
					onChange={(v) => setBoundary("repos", v)}
				/>
				<Lines
					id="builtin-aa-buckets"
					label={t("builtins.agentAction.buckets")}
					value={boundary.buckets}
					placeholder="s3://acme-*"
					onChange={(v) => setBoundary("buckets", v)}
				/>
			</section>
		</>
	);
}
