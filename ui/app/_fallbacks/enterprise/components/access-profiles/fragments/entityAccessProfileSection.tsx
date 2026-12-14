import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import type { Budget, RateLimit } from "@/lib/types/governance";
import type { AccessProfileEntityKind } from "@enterprise/lib/types/accessProfile";
import {
	useAttachEntityAccessProfileMutation,
	useDetachEntityAccessProfileMutation,
	useGetAccessProfilesQuery,
	useGetEntityAccessProfileQuery,
	useMigrateEntityLimitsMutation,
} from "@enterprise/lib/store/apis/orgApi";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { StaticPicker } from "../../org/entityPicker";
import { ConfirmDialog, Empty, Section, attempt } from "../../org/shared";
import { BudgetBar } from "../../user-groups/userSheet";

interface Props {
	entityType: AccessProfileEntityKind;
	entityId: string;
	entityName: string;
	legacyLimits?: { budgets: unknown[]; rateLimit?: unknown };
	canManage: boolean;
	enabled: boolean;
}

/** The access profile an entity holds: attach, detach, or migrate its own limits into one. */
export function EntityAccessProfileField({ entityType, entityId, entityName, legacyLimits, canManage, enabled }: Props) {
	const { t } = useTranslation("org");
	const { data, error } = useGetEntityAccessProfileQuery({ entityType, entityId }, { skip: !enabled || !entityId });
	const { data: templates } = useGetAccessProfilesQuery(undefined, { skip: !enabled });
	const [attach, { isLoading: attaching }] = useAttachEntityAccessProfileMutation();
	const [detach, { isLoading: detaching }] = useDetachEntityAccessProfileMutation();
	const [migrate, { isLoading: migrating }] = useMigrateEntityLimitsMutation();
	const [confirmDetach, setConfirmDetach] = useState(false);
	const [migrateOpen, setMigrateOpen] = useState(false);
	const [migrateName, setMigrateName] = useState(`${entityName} limits`);
	const [plan, setPlan] = useState<string | null>(null);
	const hasLegacy = !!legacyLimits && (legacyLimits.budgets.length > 0 || !!legacyLimits.rateLimit);
	const status = (error as { status?: number } | undefined)?.status;
	const held = status === 404 ? undefined : data?.access_profile;
	if (!enabled || !entityId) return null;

	return (
		<Section title={t("accessProfiles.entitySection")}>
			{held ? (
				<div className="space-y-2">
					<div className="flex items-center gap-2">
						<span className="font-medium">{held.name}</span>
						{!held.is_active && <Badge variant="secondary">{t("accessProfiles.inactive")}</Badge>}
						{canManage && (
							<Button type="button" variant="ghost" size="sm" className="ml-auto" onClick={() => setConfirmDetach(true)}>
								{t("accessProfiles.detach")}
							</Button>
						)}
					</div>
					<p className="text-muted-foreground text-xs">{t("accessProfiles.entityGovernedHint")}</p>
					{(held.budgets ?? []).map((b) => (
						<BudgetBar key={b.id} label={b.scope} current={b.current_usage} max={b.effective_max_limit ?? b.max_limit} window={b.reset_duration} />
					))}
				</div>
			) : hasLegacy ? (
				<div className="space-y-2">
					<p className="text-muted-foreground text-sm">{t("accessProfiles.legacyHint")}</p>
					{canManage && (
						<Button type="button" size="sm" variant="outline" onClick={() => setMigrateOpen(true)}>
							{t("accessProfiles.migrate")}
						</Button>
					)}
				</div>
			) : (
				<div className="space-y-2">
					<Empty>{t("accessProfiles.noneAttached")}</Empty>
					{canManage && (
						<StaticPicker
							value=""
							disabled={attaching}
							placeholder={t("accessProfiles.attach")}
							options={(templates?.access_profiles ?? []).map((p) => ({ value: p.id, label: p.name }))}
							onChange={(v) => v && attempt(() => attach({ entityType, entityId, accessProfileId: v }).unwrap(), t("accessProfiles.attached"))}
						/>
					)}
				</div>
			)}
			<ConfirmDialog
				open={confirmDetach}
				onOpenChange={setConfirmDetach}
				title={t("accessProfiles.detachTitle")}
				description={t("accessProfiles.detachDescription", { name: entityName })}
				confirmLabel={t("accessProfiles.detach")}
				busy={detaching}
				onConfirm={() => attempt(() => detach({ entityType, entityId, virtualKeys: "preserve" }).unwrap(), t("accessProfiles.detached"))}
			/>
			<ConfirmDialog
				open={migrateOpen}
				onOpenChange={(o) => {
					setMigrateOpen(o);
					if (!o) setPlan(null);
				}}
				title={t("accessProfiles.migrateTitle")}
				description={t("accessProfiles.migrateDescription")}
				confirmLabel={plan ? t("accessProfiles.migrate") : t("accessProfiles.preview")}
				destructive={false}
				busy={migrating}
				onConfirm={async () => {
					if (!plan) {
						await attempt(async () => {
							const r = await migrate({ entityType, entityId, dry_run: true, access_profile_name: migrateName }).unwrap();
							setPlan(JSON.stringify(r.plan, null, 2));
						});
						setMigrateOpen(true);
						return;
					}
					await attempt(() => migrate({ entityType, entityId, access_profile_name: migrateName }).unwrap(), t("accessProfiles.migrated"));
					setPlan(null);
				}}
			>
				<div className="space-y-2">
					<Label htmlFor="migrate-name">{t("accessProfiles.fields.name")}</Label>
					<Input id="migrate-name" value={migrateName} onChange={(e) => setMigrateName(e.target.value)} />
					{plan && <pre className="bg-muted max-h-60 overflow-auto rounded p-2 text-xs">{plan}</pre>}
				</div>
			</ConfirmDialog>
		</Section>
	);
}

/** Live usage of an entity's profile (shown where its own limits would be). */
export function EntityUsage(props: Props & { onRemoveLegacyLimits?: () => Promise<void> }) {
	return <EntityAccessProfileField {...props} />;
}

export interface EntityProfileLimitsView {
	name: string;
	calendarAligned: boolean;
	budgets: Budget[];
	rateLimit?: RateLimit;
}

/**
 * Profiles held by entities of a kind, keyed by entity id, so list rows can show the profile's
 * limits instead of the entity's own. Built from the profile templates' holder lists.
 */
export function useEntityProfileLimits(entityType: AccessProfileEntityKind, enabled: boolean): Record<string, EntityProfileLimitsView> {
	const { data } = useGetAccessProfilesQuery(undefined, { skip: !enabled });
	return useMemo(() => {
		const out: Record<string, EntityProfileLimitsView> = {};
		for (const p of data?.access_profiles ?? []) {
			for (const e of p.entities ?? []) {
				if (e.entity_type !== entityType) continue;
				out[e.entity_id] = {
					name: p.name,
					calendarAligned: !!p.calendar_aligned,
					budgets: (p.budgets ?? []).map((b, i) => ({
						id: b.id || `${p.id}-${i}`,
						max_limit: b.max_limit,
						reset_duration: b.reset_duration,
						reset_config: b.reset_config,
						current_usage: 0,
						last_reset: "",
					})),
				};
			}
		}
		return out;
	}, [data, entityType]);
}
