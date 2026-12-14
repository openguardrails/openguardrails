import FullPageLoader from "@/components/fullPageLoader";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import {
	getErrorMessage,
	useDeleteGuardrailPolicyMutation,
	useGetGuardrailPoliciesQuery,
	useSaveGuardrailPolicyMutation,
} from "@/lib/store";
import { detectOf, type GuardrailPolicy, ngilaDetectorsOf, POLICY_TEMPLATES } from "@/lib/types/guardrailPolicies";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Pencil, Plus, ShieldCheck, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

import { ScopeBadges } from "./scopeFields";
import { NewPolicyPicker, TEMPLATE_KEY, type TemplateEditing, TemplateSheet, templateOf } from "./templatePolicies";
import { ACTION_KEY, APPLY_POINT_KEY, actionChoice, DETECTOR_KEY, PolicySheet } from "./policySheet";
import { ConfirmDelete, EmptyState, LoadError, PageHeader } from "./shared";

const ACTION_VARIANT = {
	hard_block: "destructive",
	soft_block: "warning",
	redact: "secondary",
	detect_only: "outline",
	detector: "outline",
} as const;

function policyOrder(policy: GuardrailPolicy): number {
	const template = templateOf(policy);
	return template ? POLICY_TEMPLATES.indexOf(template) : POLICY_TEMPLATES.length;
}

export default function PoliciesView() {
	const { t } = useTranslation("guardrails");
	const canEdit = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Update);
	const policiesQuery = useGetGuardrailPoliciesQuery();
	const [savePolicy] = useSaveGuardrailPolicyMutation();
	const [deletePolicy] = useDeleteGuardrailPolicyMutation();
	const [editing, setEditing] = useState<GuardrailPolicy | null>(null);
	const [sheetOpen, setSheetOpen] = useState(false);
	const [deleting, setDeleting] = useState<GuardrailPolicy | null>(null);
	const [picking, setPicking] = useState(false);
	const [templateEditing, setTemplateEditing] = useState<TemplateEditing | null>(null);
	const policies = [...(policiesQuery.data ?? [])].sort((a, b) => policyOrder(a) - policyOrder(b));
	const names = policies.map((p) => p.name);

	// A policy from a template opens the template's editor; the rest the custom one.
	const openEditor = (policy: GuardrailPolicy | null) => {
		const template = policy ? templateOf(policy) : null;
		if (policy && template) {
			setTemplateEditing({ template, policy, isNew: false });
			return;
		}
		setEditing(policy);
		setSheetOpen(true);
	};

	const toggle = async (policy: GuardrailPolicy, enabled: boolean) => {
		try {
			await savePolicy({ ...policy, enabled }).unwrap();
			toast.success(t("policies.toggled"));
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const confirmDelete = async () => {
		if (!deleting) return;
		try {
			await deletePolicy(deleting.name).unwrap();
			toast.success(t("policies.deleted"));
		} catch (err) {
			toast.error(getErrorMessage(err));
		} finally {
			setDeleting(null);
		}
	};

	if (policiesQuery.isLoading) return <FullPageLoader />;

	const addButton = (variant?: "outline") =>
		canEdit && (
			<Button variant={variant} onClick={() => setPicking(true)} data-testid="guardrail-policy-add">
				<Plus className="size-4" />
				{t("policies.add")}
			</Button>
		);

	return (
		<div className="flex flex-col gap-4" data-testid="guardrail-policies-view">
			<PageHeader title={t("policies.title")} description={t("policies.description")} />

			{policiesQuery.isError && <LoadError error={policiesQuery.error} onRetry={policiesQuery.refetch} />}

			{policies.length > 0 && <div className="flex justify-end">{addButton()}</div>}

			{!policiesQuery.isError && policies.length === 0 ? (
				<EmptyState
					icon={<ShieldCheck className="size-12" strokeWidth={1} />}
					title={t("policies.empty")}
					hint={t("policies.emptyHint")}
					action={addButton("outline")}
				/>
			) : (
				policies.length > 0 && (
					<div className="rounded-md border">
						<Table>
							<TableHeader>
								<TableRow>
									<TableHead>{t("common.name")}</TableHead>
									<TableHead>{t("policies.columns.applyTo")}</TableHead>
									<TableHead>{t("policies.columns.detect")}</TableHead>
									<TableHead>{t("policies.columns.action")}</TableHead>
									<TableHead>{t("common.enabled")}</TableHead>
									<TableHead className="text-right">{t("common.actions")}</TableHead>
								</TableRow>
							</TableHeader>
							<TableBody>
								{policies.map((policy) => {
									const { kind } = detectOf(policy);
									const template = templateOf(policy);
									const asked = ngilaDetectorsOf(policy);
									const action = actionChoice(policy.action);
									return (
										<TableRow key={policy.name} data-testid={`guardrail-policy-row-${policy.name}`}>
											<TableCell className="max-w-[320px]">
												<div className="flex flex-col">
													<span className="flex items-center gap-2">
														<span className="truncate font-medium">{policy.name}</span>
														<Badge variant="secondary" className="shrink-0 text-xs font-normal">
															{template ? t(`builtins.${TEMPLATE_KEY[template]}.name`) : t("templates.custom.name")}
														</Badge>
													</span>
													{policy.description && <span className="text-muted-foreground truncate text-xs">{policy.description}</span>}
													{policy.rule && <span className="text-muted-foreground truncate text-xs italic">{policy.rule}</span>}
													<ScopeBadges scope={policy.scope} />
													{policy.when && <code className="text-muted-foreground truncate font-mono text-xs">{policy.when}</code>}
												</div>
											</TableCell>
											<TableCell className="max-w-[260px]">
												<div className="flex flex-wrap gap-1">
													{(policy.apply_to ?? ["input"]).map((point) => (
														<Badge key={point} variant="outline">
															{t(`applyPoints.${APPLY_POINT_KEY[point]}`)}
														</Badge>
													))}
												</div>
											</TableCell>
											<TableCell className="max-w-[260px]">
												<div className="flex flex-wrap items-center gap-1">
													<Badge variant={kind === "ngila" ? "default" : "secondary"}>{t(`detectorShort.${DETECTOR_KEY[kind]}`)}</Badge>
													{asked.map((d) => (
														<span key={d} className="text-muted-foreground font-mono text-xs">
															{d}
														</span>
													))}
												</div>
											</TableCell>
											<TableCell>
												<Badge variant={ACTION_VARIANT[action]}>{t(`actionShort.${ACTION_KEY[action]}`)}</Badge>
												{policy.redact?.restore && <span className="text-muted-foreground ml-2 text-xs">{t("policies.restores")}</span>}
											</TableCell>
											<TableCell>
												<Switch
													checked={policy.enabled ?? true}
													disabled={!canEdit}
													onCheckedChange={(v) => toggle(policy, v)}
													aria-label={t("common.enabled")}
												/>
											</TableCell>
											<TableCell className="text-right">
												<div className="flex justify-end gap-1">
													<Button
														variant="ghost"
														size="icon"
														aria-label={t("common.edit")}
														onClick={() => openEditor(policy)}
														disabled={!canEdit}
													>
														<Pencil className="size-4" />
													</Button>
													<Button
														variant="ghost"
														size="icon"
														aria-label={t("common.delete")}
														onClick={() => setDeleting(policy)}
														disabled={!canEdit}
													>
														<Trash2 className="size-4" />
													</Button>
												</div>
											</TableCell>
										</TableRow>
									);
								})}
							</TableBody>
						</Table>
					</div>
				)
			)}

			<PolicySheet open={sheetOpen} onOpenChange={setSheetOpen} policy={editing} names={names} />
			<NewPolicyPicker
				open={picking}
				onOpenChange={setPicking}
				names={names}
				onTemplate={setTemplateEditing}
				onCustom={() => openEditor(null)}
			/>
			<TemplateSheet editing={templateEditing} names={names} onClose={() => setTemplateEditing(null)} />
			<ConfirmDelete
				open={!!deleting}
				onOpenChange={(o) => !o && setDeleting(null)}
				title={t("policies.deleteTitle")}
				body={t("policies.deleteBody", { name: deleting?.name ?? "" })}
				onConfirm={confirmDelete}
			/>
		</div>
	);
}
