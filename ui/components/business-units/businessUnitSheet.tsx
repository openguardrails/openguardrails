import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import MultiBudgetLines, { type BudgetLineEntry } from "@/components/ui/multibudgets";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Switch } from "@/components/ui/switch";
import { useGetCustomersQuery } from "@/lib/store";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useAddBusinessUnitUserMutation,
	useCreateBusinessUnitMutation,
	useDeleteBusinessUnitMutation,
	useGetBusinessUnitQuery,
	useGetBusinessUnitUsersQuery,
	useRemoveBusinessUnitUserMutation,
	useUpdateBusinessUnitMutation,
} from "@/lib/store/apis/organizationApi";
import { Trash2 } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { EntityAccessProfileField } from "@enterprise/components/access-profiles/fragments/entityAccessProfileSection";
import { StaticPicker, UserPicker } from "@enterprise/components/org/entityPicker";
import { cleanRateLimit, RateLimitEditor, type RateLimitDraft } from "@enterprise/components/org/limitsEditor";
import { ChipList, ConfirmDialog, Section, attempt } from "@enterprise/components/org/shared";

export default function BusinessUnitSheet({ id, onClose, onCreated }: { id: string; onClose: () => void; onCreated: (id: string) => void }) {
	const { t } = useTranslation("org");
	const isNew = id === "new";
	const canUpdate = useRbac(RbacResource.BusinessUnits, isNew ? RbacOperation.Create : RbacOperation.Update);
	const canDelete = useRbac(RbacResource.BusinessUnits, RbacOperation.Delete);
	const canProfiles = useRbac(RbacResource.AccessProfiles, RbacOperation.Update);
	const { data } = useGetBusinessUnitQuery(id, { skip: isNew });
	const bu = data?.business_unit;
	const { data: customers } = useGetCustomersQuery({ limit: 500 });
	const [name, setName] = useState("");
	const [customerIds, setCustomerIds] = useState<string[]>([]);
	const [budgets, setBudgets] = useState<BudgetLineEntry[]>([]);
	const [rateLimit, setRateLimit] = useState<RateLimitDraft | null>(null);
	const [calendar, setCalendar] = useState(false);
	const [confirmDelete, setConfirmDelete] = useState(false);
	const [create, { isLoading: creating }] = useCreateBusinessUnitMutation();
	const [update, { isLoading: updating }] = useUpdateBusinessUnitMutation();
	const [remove, { isLoading: deleting }] = useDeleteBusinessUnitMutation();

	useEffect(() => {
		if (!bu) return;
		setName(bu.name);
		setCustomerIds(bu.customer_ids ?? []);
		setBudgets((bu.budgets ?? []).map((b) => ({ id: b.id, max_limit: b.max_limit, reset_duration: b.reset_duration, reset_config: b.reset_config })));
		setRateLimit(bu.rate_limit ?? null);
		setCalendar(!!bu.calendar_aligned);
	}, [bu]);

	const customerName = (cid: string) => customers?.customers.find((c) => c.id === cid)?.name ?? cid;
	const governed = !!bu?.access_profile;

	const save = async () => {
		const limits = governed
			? {}
			: { budgets: budgets.filter((b) => b.max_limit != null).map((b) => ({ ...b })), rate_limit: cleanRateLimit(rateLimit), calendar_aligned: calendar };
		if (isNew) {
			let newId = "";
			const ok = await attempt(async () => {
				const r = await create({ name, customer_ids: customerIds, ...limits }).unwrap();
				newId = r.business_unit.id;
			}, t("businessUnits.created"));
			if (ok) onCreated(newId);
		} else {
			await attempt(() => update({ id, data: { customer_ids: customerIds, ...limits } }).unwrap(), t("businessUnits.saved"));
		}
	};

	return (
		<Sheet open onOpenChange={(o) => !o && onClose()}>
			<SheetContent className="max-w-[760px] overflow-y-auto p-0 pt-4">
				<SheetHeader className="flex flex-col items-start px-0 py-4" headerClassName="mb-0 px-4 md:px-8 sticky -top-4 bg-card z-10">
					<div className="flex w-full items-center gap-2">
						<SheetTitle className="truncate text-lg">{isNew ? t("businessUnits.add") : bu?.name}</SheetTitle>
						{!isNew && (
							<Button variant="ghost" size="sm" className="ml-auto" disabled={!canDelete} onClick={() => setConfirmDelete(true)} aria-label={t("actions.delete")}>
								<Trash2 className="h-4 w-4" />
							</Button>
						)}
					</div>
					<SheetDescription>{t("businessUnits.sheetDescription")}</SheetDescription>
				</SheetHeader>
				<div className="space-y-6 px-4 pb-8 md:px-8">
					<Section title={t("businessUnits.sections.details")}>
						<div className="space-y-4">
							<div className="space-y-1">
								<Label htmlFor="bu-name">{t("businessUnits.columns.name")}</Label>
								<Input id="bu-name" value={name} disabled={!isNew} onChange={(e) => setName(e.target.value)} data-testid="business-unit-name-input" />
							</div>
							<div className="space-y-1">
								<Label>{t("businessUnits.columns.customers")}</Label>
								<ChipList
									disabled={!canUpdate}
									items={customerIds.map((c) => ({ id: c, label: customerName(c) }))}
									onRemove={(c) => setCustomerIds(customerIds.filter((x) => x !== c))}
									emptyText={t("businessUnits.noCustomers")}
									adder={
										canUpdate && (
											<StaticPicker
												value=""
												exclude={customerIds}
												placeholder={t("businessUnits.addCustomer")}
												options={(customers?.customers ?? []).map((c) => ({ value: c.id, label: c.name }))}
												onChange={(v) => v && setCustomerIds([...customerIds, v])}
											/>
										)
									}
								/>
							</div>
						</div>
					</Section>
					{!governed && (
						<Section title={t("businessUnits.sections.limits")}>
							<div className="space-y-4">
								<MultiBudgetLines lines={budgets} onChange={setBudgets} />
								<RateLimitEditor idPrefix="bu" value={rateLimit} onChange={setRateLimit} />
								<div className="flex items-center gap-2">
									<Switch id="bu-calendar" checked={calendar} onCheckedChange={setCalendar} />
									<Label htmlFor="bu-calendar">{t("limits.calendarAligned")}</Label>
								</div>
							</div>
						</Section>
					)}
					<div className="flex justify-end">
						<Button onClick={save} disabled={!canUpdate || !name || creating || updating} data-testid="business-unit-save-btn">
							{isNew ? t("actions.create") : t("actions.save")}
						</Button>
					</div>
					{!isNew && bu && (
						<>
							<EntityAccessProfileField
								entityType="business_unit"
								entityId={bu.id}
								entityName={bu.name}
								legacyLimits={{ budgets: bu.budgets ?? [], rateLimit: bu.rate_limit }}
								canManage={canProfiles}
								enabled
							/>
							<MembersSection buId={bu.id} canManage={canUpdate} />
						</>
					)}
				</div>
				<ConfirmDialog
					open={confirmDelete}
					onOpenChange={setConfirmDelete}
					title={t("businessUnits.deleteTitle")}
					description={t("businessUnits.deleteDescription", { name: bu?.name ?? "" })}
					confirmLabel={t("actions.delete")}
					busy={deleting}
					onConfirm={async () => {
						if (await attempt(() => remove(id).unwrap(), t("businessUnits.deleted"))) onClose();
					}}
				/>
			</SheetContent>
		</Sheet>
	);
}

function MembersSection({ buId, canManage }: { buId: string; canManage: boolean }) {
	const { t } = useTranslation("org");
	const { data } = useGetBusinessUnitUsersQuery(buId);
	const [add] = useAddBusinessUnitUserMutation();
	const [remove] = useRemoveBusinessUnitUserMutation();
	const members = data?.users ?? [];
	return (
		<Section title={t("businessUnits.columns.users")}>
			<ChipList
				disabled={!canManage}
				items={members.map((m) => ({ id: m.user_id, label: m.user_name || m.user_email, source: m.source }))}
				emptyText={t("businessUnits.noUsers")}
				onRemove={(uid) => attempt(() => remove({ buId, userId: uid }).unwrap())}
				adder={
					canManage && (
						<UserPicker
							value=""
							exclude={members.map((m) => m.user_id)}
							placeholder={t("businessUnits.addUser")}
							onChange={(v) => v && attempt(() => add({ buId, userId: v }).unwrap())}
						/>
					)
				}
			/>
		</Section>
	);
}
