import FullPageLoader from "@/components/fullPageLoader";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Sheet, SheetContent, SheetHeader, SheetTitle, SheetDescription } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import {
	getErrorMessage,
	useGetPermissionPoliciesQuery,
	useSavePermissionPolicyMutation,
	useRenamePermissionPolicyMutation,
	useDeletePermissionPolicyMutation,
} from "@/lib/store";
import { detectOf, type GuardrailPolicy, PERMISSION_POINTS } from "@/lib/types/guardrailPolicies";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { KeyRound, Pencil, Plus, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDelete, EmptyState, LoadError, PageHeader } from "../../guardrails/views/shared";
import { ScopeBadges, ScopeFields } from "../../guardrails/views/scopeFields";
import { APPLY_POINT_KEY } from "../../guardrails/views/policySheet";
import { AgentActionFields } from "./permissionFields";

export function permissionDraft(): GuardrailPolicy {
	return { name: "", enabled: true, apply_to: ["tool_call"], detect: { type: "permissions", deny: [], ask: [], allow: [], ngila: true } };
}

function PermissionEditor({ policy, names, onClose }: { policy: GuardrailPolicy; names: string[]; onClose: () => void }) {
	const { t } = useTranslation("guardrails");
	const [draft, setDraft] = useState(policy);
	const [error, setError] = useState("");
	const [save, saving] = useSavePermissionPolicyMutation();
	const [rename, renaming] = useRenamePermissionPolicyMutation();
	const busy = saving.isLoading || renaming.isLoading;
	async function submit() {
		const name = draft.name.trim();
		if (!name) return setError(t("policyEditor.errors.name"));
		if (name !== policy.name && names.includes(name)) return setError(t("policyEditor.errors.nameTaken"));
		if (!draft.apply_to?.length) return setError(t("policyEditor.errors.applyTo"));
		const next = { ...draft, name, detect: { type: "permissions", ...detectOf(draft).config } };
		try {
			if (policy.name && policy.name !== name) await rename({ originalName: policy.name, policy: next }).unwrap();
			else await save(next).unwrap();
			toast.success(t("policies.saved"));
			onClose();
		} catch (e) {
			setError(getErrorMessage(e));
		}
	}
	return (
		<Sheet open onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="flex w-full flex-col gap-0 overflow-x-hidden p-0 pt-4 sm:max-w-[40rem]" data-testid="permission-editor">
				<SheetHeader className="w-full flex-col items-start gap-1 p-0 py-4" headerClassName="mb-0 bg-card sticky -top-4 z-10 px-4 md:px-8">
					<SheetTitle>{policy.name || t("policies.add")}</SheetTitle>
					<SheetDescription>{t("builtins.agentAction.details")}</SheetDescription>
				</SheetHeader>
				<div className="flex flex-1 flex-col gap-5 px-4 pb-8 md:px-8">
					<div className="flex items-end gap-3">
						<label className="flex flex-1 flex-col gap-2 text-sm">
							{t("common.name")}
							<Input value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
						</label>
						<Label className="mb-2 flex gap-2">
							{t("common.enabled")}
							<Switch checked={draft.enabled ?? true} onCheckedChange={(enabled) => setDraft({ ...draft, enabled })} />
						</Label>
					</div>
					<label className="flex flex-col gap-2 text-sm">
						{t("common.description")}
						<Input value={draft.description ?? ""} onChange={(e) => setDraft({ ...draft, description: e.target.value || undefined })} />
					</label>
					<ScopeFields idPrefix="permissions" scope={draft.scope} onChange={(scope) => setDraft({ ...draft, scope })} />
					<AgentActionFields draft={draft} setDraft={setDraft} />
					<details className="rounded-md border p-3 text-sm">
						<summary className="cursor-pointer font-medium">{t("policyEditor.advanced")}</summary>
						<div className="mt-3 grid gap-3">
							<label>
								{t("policyEditor.when")}
								<Input
									className="font-mono"
									value={draft.when ?? ""}
									onChange={(e) => setDraft({ ...draft, when: e.target.value || undefined })}
								/>
							</label>
							<label>
								{t("policyEditor.timeoutMs")}
								<Input
									type="number"
									min={1}
									value={draft.timeout_ms ?? ""}
									onChange={(e) => setDraft({ ...draft, timeout_ms: e.target.value ? Number(e.target.value) : undefined })}
								/>
							</label>
							{draft.sampling_rate !== undefined && (
								<label>
									{t("policyEditor.samplingRate")}
									<Input
										type="number"
										min={0}
										max={100}
										value={draft.sampling_rate}
										onChange={(e) => setDraft({ ...draft, sampling_rate: Number(e.target.value) })}
									/>
								</label>
							)}
						</div>
					</details>
				</div>
				<div className="bg-card sticky bottom-0 flex items-center justify-end gap-2 border-t px-4 py-4 md:px-8">
					{error && (
						<p role="alert" className="text-destructive mr-auto text-sm">
							{error}
						</p>
					)}
					<Button variant="outline" onClick={onClose}>
						{t("common.cancel")}
					</Button>
					<Button disabled={busy} onClick={submit}>
						{busy ? t("common.saving") : t("common.save")}
					</Button>
				</div>
			</SheetContent>
		</Sheet>
	);
}

export default function PermissionPolicies() {
	const { t } = useTranslation("guardrails");
	const canEdit = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Delete);
	const query = useGetPermissionPoliciesQuery();
	const [save, { isLoading }] = useSavePermissionPolicyMutation();
	const [remove] = useDeletePermissionPolicyMutation();
	const [editing, edit] = useState<GuardrailPolicy>();
	const [deleting, askDelete] = useState<GuardrailPolicy>();
	const policies = query.data ?? [];
	const add = canEdit && (
		<Button onClick={() => edit(permissionDraft())} data-testid="permission-add">
			<Plus className="size-4" />
			{t("policies.add")}
		</Button>
	);
	async function toggle(policy: GuardrailPolicy, enabled: boolean) {
		try {
			await save({ ...policy, enabled }).unwrap();
			toast.success(t("policies.toggled"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	}
	async function confirmDelete() {
		if (!deleting) return;
		try {
			await remove(deleting.name).unwrap();
			toast.success(t("policies.deleted"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		} finally {
			askDelete(undefined);
		}
	}
	if (query.isLoading) return <FullPageLoader />;
	return (
		<div className="flex flex-col gap-5" data-testid="permission-policies">
			<PageHeader title={t("permissions.title")} description={t("permissions.description")} actions={add} />
			{query.isError ? (
				<LoadError error={query.error} onRetry={query.refetch} />
			) : !policies.length ? (
				<EmptyState icon={<KeyRound className="size-10" />} title={t("policies.empty")} hint={t("builtins.agentAction.summary")} />
			) : null}
			{policies.map((policy) => {
				const { config } = detectOf(policy);
				const count = (key: string) => (Array.isArray(config[key]) ? config[key].length : 0);
				return (
					<section className="flex flex-col gap-4 rounded-lg border p-5" key={policy.name} data-testid={`permission-policy-${policy.name}`}>
						<div className="flex items-start gap-4">
							<div className="min-w-0 flex-1 space-y-1.5">
								<div className="flex flex-wrap items-center gap-2">
									<h3 className="text-base font-semibold break-all">{policy.name}</h3>
									{PERMISSION_POINTS.filter((point) => policy.apply_to?.includes(point)).map((point) => (
										<Badge variant="secondary" key={point}>
											{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
										</Badge>
									))}
								</div>
								{policy.description && <p className="text-muted-foreground text-sm">{policy.description}</p>}
								<ScopeBadges scope={policy.scope} />
								{policy.when && <code className="block truncate text-xs">{policy.when}</code>}
							</div>
							<div className="flex items-center gap-1">
								<Switch
									checked={policy.enabled ?? true}
									onCheckedChange={(enabled) => toggle(policy, enabled)}
									disabled={!canEdit || isLoading}
									aria-label={t("common.enabled")}
								/>
								<Button variant="ghost" size="icon" aria-label={t("common.edit")} disabled={!canEdit} onClick={() => edit(policy)}>
									<Pencil className="size-4" />
								</Button>
								<Button variant="ghost" size="icon" aria-label={t("common.delete")} disabled={!canDelete} onClick={() => askDelete(policy)}>
									<Trash2 className="size-4" />
								</Button>
							</div>
						</div>
						<div className="flex flex-wrap items-center gap-3 border-t pt-3 text-sm">
							{(["deny", "ask", "allow"] as const).map((list) => (
								<span key={list} className="flex items-center gap-2">
									{t(`policyEditor.lists.${list}`)}
									<Badge variant="outline">{count(list) + (list === "deny" ? count("hard_block") + count("soft_block") : 0)}</Badge>
								</span>
							))}
							<span className="text-muted-foreground ml-auto text-xs">
								{config.ngila !== false
									? t("review.classifier")
									: Number(config.approval_timeout_ms) === 0
										? t("policyEditor.lists.deny")
										: t("review.human")}
							</span>
						</div>
					</section>
				);
			})}
			{editing && <PermissionEditor policy={editing} names={policies.map((p) => p.name)} onClose={() => edit(undefined)} />}
			<ConfirmDelete
				open={!!deleting}
				onOpenChange={(o) => !o && askDelete(undefined)}
				title={t("policies.deleteTitle")}
				body={t("policies.deleteBody", { name: deleting?.name ?? "" })}
				onConfirm={confirmDelete}
			/>
		</div>
	);
}
