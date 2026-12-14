import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { getErrorMessage, useGetCoreConfigQuery, useUpdateCoreConfigMutation } from "@/lib/store";
import { useClearResponsesStoreMutation, useGetResponsesStoreQuery } from "@/lib/store/apis/responsesStoreApi";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
	type RoutingStateError,
	type RoutingStateForm,
	routingStateFromConfig,
	routingStateToConfig,
	sameRoutingState,
	validateRoutingState,
} from "./routingStateSection.utils";

/**
 * Routing state and admission (client_config.responses_store, session_routing,
 * context_admission): the Responses store for local previous_response_id, the
 * session switch margin and context-window admission. All off by default.
 */
export default function RoutingStateSection() {
	const { t } = useTranslation("config");
	const canUpdate = useRbac(RbacResource.Settings, RbacOperation.Update);
	const { data: ogrConfig } = useGetCoreConfigQuery({ fromDB: true });
	const clientConfig = ogrConfig?.client_config;
	const [updateCoreConfig, { isLoading }] = useUpdateCoreConfigMutation();
	const { data: storeStatus } = useGetResponsesStoreQuery();
	const [clearStore, { isLoading: isClearing }] = useClearResponsesStoreMutation();

	const server = useMemo(() => routingStateFromConfig(clientConfig), [clientConfig]);
	const [form, setForm] = useState<RoutingStateForm>(server);
	const [error, setError] = useState<RoutingStateError | null>(null);
	useEffect(() => setForm(server), [server]);
	const dirty = !sameRoutingState(form, server);

	const set = <K extends keyof RoutingStateForm>(k: K, v: RoutingStateForm[K]) => {
		setForm((f) => ({ ...f, [k]: v }));
		setError(null);
	};
	const num = (k: keyof RoutingStateForm) => (e: React.ChangeEvent<HTMLInputElement>) =>
		set(k, e.target.value === "" ? Number.NaN : Number(e.target.value));
	const errorFor = (field: keyof RoutingStateForm) =>
		error?.field === field ? <p className="text-destructive text-sm">{t(`modelSettings.routingState.${error.key}`)}</p> : null;

	const save = async () => {
		const invalid = validateRoutingState(form);
		if (invalid) {
			setError(invalid);
			return;
		}
		try {
			await updateCoreConfig({
				...ogrConfig!,
				client_config: { ...clientConfig!, ...routingStateToConfig(form) },
			}).unwrap();
			toast.success(t("modelSettings.toastSaved"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};

	const clear = async () => {
		try {
			const r = await clearStore().unwrap();
			toast.success(t("modelSettings.routingState.cleared", { count: r.deleted }));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};

	const toggle = (id: string, label: string, help: string, k: "responsesEnabled" | "sessionEnabled" | "admissionEnabled") => (
		<div className="flex items-start justify-between gap-4">
			<div className="space-y-0.5">
				<Label htmlFor={id}>{label}</Label>
				<p className="text-muted-foreground text-sm">{help}</p>
			</div>
			<Switch id={id} data-testid={id} checked={form[k]} disabled={!canUpdate} onCheckedChange={(v) => set(k, v)} />
		</div>
	);
	const field = (id: string, label: string, k: keyof RoutingStateForm, step: string) => (
		<div className="space-y-1">
			<Label htmlFor={id} className="text-xs">
				{label}
			</Label>
			<Input
				id={id}
				data-testid={id}
				type="number"
				step={step}
				className="w-32"
				value={Number.isNaN(form[k] as number) ? "" : (form[k] as number)}
				disabled={!canUpdate}
				onChange={num(k)}
			/>
			{errorFor(k)}
		</div>
	);

	return (
		<div className="space-y-4" data-testid="routing-state-settings">
			<div className="space-y-0.5">
				<h3 className="text-sm font-medium">{t("modelSettings.routingState.title")}</h3>
				<p className="text-muted-foreground text-sm">{t("modelSettings.routingState.description")}</p>
			</div>

			<div className="space-y-3 rounded-sm border p-4">
				{toggle(
					"responses-store-enabled",
					t("modelSettings.routingState.responsesStore"),
					t("modelSettings.routingState.responsesStoreHelp"),
					"responsesEnabled",
				)}
				{form.responsesEnabled && field("responses-store-ttl-days", t("modelSettings.routingState.ttlDays"), "responsesTtlDays", "1")}
				{storeStatus && (
					<div className="flex items-center justify-between gap-4">
						<p className="text-muted-foreground text-sm" data-testid="responses-store-status">
							{t("modelSettings.routingState.storeStatus", { stored: storeStatus.stored, expired: storeStatus.expired })}
						</p>
						<Button
							type="button"
							variant="outline"
							size="sm"
							disabled={!canUpdate || isClearing || storeStatus.stored + storeStatus.expired === 0}
							onClick={clear}
							data-testid="responses-store-clear"
						>
							{t("modelSettings.routingState.clear")}
						</Button>
					</div>
				)}
			</div>

			<div className="space-y-3 rounded-sm border p-4">
				{toggle(
					"session-routing-enabled",
					t("modelSettings.routingState.sessionRouting"),
					t("modelSettings.routingState.sessionRoutingHelp"),
					"sessionEnabled",
				)}
				{form.sessionEnabled && (
					<div className="flex flex-wrap gap-4">
						{field("session-switch-margin", t("modelSettings.routingState.switchMargin"), "switchMargin", "0.01")}
						{field("session-stay-bias", t("modelSettings.routingState.stayBias"), "stayBias", "0.01")}
						{field("session-idle-timeout", t("modelSettings.routingState.idleTimeout"), "idleTimeoutSeconds", "1")}
					</div>
				)}
			</div>

			<div className="space-y-3 rounded-sm border p-4">
				{toggle(
					"context-admission-enabled",
					t("modelSettings.routingState.contextAdmission"),
					t("modelSettings.routingState.contextAdmissionHelp"),
					"admissionEnabled",
				)}
				{form.admissionEnabled && field("context-admission-margin", t("modelSettings.routingState.margin"), "admissionMargin", "0.01")}
			</div>

			<div className="flex justify-end">
				<Button type="button" onClick={save} disabled={!dirty || isLoading || !canUpdate} data-testid="routing-state-save-btn">
					{isLoading ? t("saving") : t("saveChanges")}
				</Button>
			</div>
		</div>
	);
}
