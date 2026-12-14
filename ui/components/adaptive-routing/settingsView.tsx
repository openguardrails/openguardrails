import PageTitle from "@/components/pageTitle";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { getErrorMessage } from "@/lib/store/apis/baseApi";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useGetAdaptiveRoutingConfigQuery, useUpdateAdaptiveRoutingConfigMutation } from "@/lib/store/apis/adaptiveRoutingApi";
import type { AdaptiveRoutingConfig, RerouteTarget } from "@/lib/types/adaptiveRouting";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { RANGES, validConfig } from "./utils";

type BoolKey = {
	[K in keyof AdaptiveRoutingConfig]: AdaptiveRoutingConfig[K] extends boolean ? K : never;
}[keyof AdaptiveRoutingConfig];

const SELECTION: BoolKey[] = ["direction_selection_enabled", "route_selection_enabled"];
const NAMED: BoolKey[] = ["append_fallbacks_to_pinned", "reroute_failed_directions"];

/** What adaptive routing may change, and how it records history. PUT sends every field. */
export function AdaptiveRoutingSettingsView() {
	const { t } = useTranslation("config");
	const canUpdate = useRbac(RbacResource.AdaptiveRouter, RbacOperation.Update);
	const { data } = useGetAdaptiveRoutingConfigQuery();
	const [save, { isLoading: saving }] = useUpdateAdaptiveRoutingConfigMutation();
	const [draft, setDraft] = useState<AdaptiveRoutingConfig | null>(null);
	useEffect(() => {
		if (data) setDraft(data);
	}, [data]);
	if (!draft) return null;
	const dirty = JSON.stringify(draft) !== JSON.stringify(data);
	const set = <K extends keyof AdaptiveRoutingConfig>(k: K, v: AdaptiveRoutingConfig[K]) => setDraft({ ...draft, [k]: v });
	const toggle = (k: BoolKey, disabled = false) => (
		<div key={k} className="flex items-start justify-between gap-6 py-3">
			<div className="flex flex-col gap-1">
				<Label htmlFor={`ar-${k}`}>{t(`adaptiveRouting.settings.fields.${k}.label`)}</Label>
				<p className="text-muted-foreground text-sm">{t(`adaptiveRouting.settings.fields.${k}.description`)}</p>
			</div>
			<Switch id={`ar-${k}`} checked={draft[k]} disabled={!canUpdate || disabled} onCheckedChange={(v) => set(k, v)} data-testid={`ar-setting-${k}`} />
		</div>
	);
	const number = (k: keyof typeof RANGES) => (
		<div key={k} className="flex items-start justify-between gap-6 py-3">
			<div className="flex flex-col gap-1">
				<Label htmlFor={`ar-${k}`}>{t(`adaptiveRouting.settings.fields.${k}.label`)}</Label>
				<p className="text-muted-foreground text-sm">
					{t(`adaptiveRouting.settings.fields.${k}.description`)}{" "}
					{t("adaptiveRouting.settings.range", { min: RANGES[k][0], max: RANGES[k][1] })}
				</p>
			</div>
			<Input
				id={`ar-${k}`}
				type="number"
				className="w-32"
				min={RANGES[k][0]}
				max={RANGES[k][1]}
				value={Number.isFinite(draft[k]) ? draft[k] : ""}
				disabled={!canUpdate}
				onChange={(e) => set(k, e.target.value === "" ? Number.NaN : Number(e.target.value))}
				data-testid={`ar-setting-${k}`}
			/>
		</div>
	);
	const onSave = async () => {
		try {
			await save(draft).unwrap();
			toast.success(t("adaptiveRouting.settings.saved"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	const namedLocked = !draft.direction_selection_enabled;
	return (
		<div className="mx-auto flex w-full max-w-3xl flex-col gap-6" data-testid="adaptive-settings">
			<PageTitle title={t("adaptiveRouting.settings.title")}>{t("adaptiveRouting.settings.description")}</PageTitle>
			<section className="divide-y rounded-md border px-4">
				<h3 className="py-3 text-sm font-semibold">{t("adaptiveRouting.settings.sections.selection")}</h3>
				{SELECTION.map((k) => toggle(k))}
			</section>
			<section className="divide-y rounded-md border px-4">
				<h3 className="py-3 text-sm font-semibold">{t("adaptiveRouting.settings.sections.named")}</h3>
				{namedLocked && <p className="text-muted-foreground py-3 text-sm">{t("adaptiveRouting.settings.namedNeedsSelection")}</p>}
				{NAMED.map((k) => toggle(k, namedLocked))}
				<div className="flex items-start justify-between gap-6 py-3">
					<div className="flex flex-col gap-1">
						<Label>{t("adaptiveRouting.settings.fields.reroute_target.label")}</Label>
						<p className="text-muted-foreground text-sm">{t("adaptiveRouting.settings.fields.reroute_target.description")}</p>
					</div>
					<Select
						value={draft.reroute_target}
						disabled={!canUpdate || namedLocked || !draft.reroute_failed_directions}
						onValueChange={(v) => set("reroute_target", v as RerouteTarget)}
					>
						<SelectTrigger className="w-56" data-testid="ar-setting-reroute_target">
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							<SelectItem value="pool">{t("adaptiveRouting.settings.rerouteTargets.pool")}</SelectItem>
							<SelectItem value="fallbacks">{t("adaptiveRouting.settings.rerouteTargets.fallbacks")}</SelectItem>
						</SelectContent>
					</Select>
				</div>
				{toggle("prune_failed_fallbacks")}
			</section>
			<section className="divide-y rounded-md border px-4">
				<h3 className="py-3 text-sm font-semibold">{t("adaptiveRouting.settings.sections.history")}</h3>
				{toggle("history_enabled")}
				{number("history_retention_days")}
				{number("snapshot_persist_interval_seconds")}
			</section>
			<div className="flex justify-end gap-2">
				<Button variant="outline" disabled={!dirty || saving} onClick={() => data && setDraft(data)}>
					{t("adaptiveRouting.settings.reset")}
				</Button>
				<Button disabled={!canUpdate || !dirty || saving || !validConfig(draft)} onClick={onSave} data-testid="ar-settings-save">
					{saving ? t("saving") : t("saveChanges")}
				</Button>
			</div>
		</div>
	);
}
