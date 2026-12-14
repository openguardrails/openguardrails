import { useGetCustomersQuery } from "@/lib/store";
import type { Team } from "@/lib/types/governance";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import {
	useAddTeamCustomerMutation,
	useAddTeamMemberMutation,
	useGetTeamMembersQuery,
	useRemoveTeamCustomerMutation,
	useRemoveTeamMemberMutation,
} from "@enterprise/lib/store/apis/orgApi";
import { useTranslation } from "react-i18next";
import { EntityAccessProfileField } from "../access-profiles/fragments/entityAccessProfileSection";
import { StaticPicker, UserPicker } from "../org/entityPicker";
import { ChipList, Section, attempt } from "../org/shared";

/** Members, customers and access profile of an existing team (shown in the team sheet). */
export default function TeamOrgSections({ team }: { team: Team }) {
	const { t } = useTranslation("org");
	const canUpdate = useRbac(RbacResource.Teams, RbacOperation.Update);
	const canProfiles = useRbac(RbacResource.AccessProfiles, RbacOperation.Update);
	const { data: members } = useGetTeamMembersQuery(team.id);
	const { data: customers } = useGetCustomersQuery({ limit: 500 });
	const [addMember] = useAddTeamMemberMutation();
	const [removeMember] = useRemoveTeamMemberMutation();
	const [addCustomer] = useAddTeamCustomerMutation();
	const [removeCustomer] = useRemoveTeamCustomerMutation();
	const customerIds = team.customer_ids ?? (team.customer_id ? [team.customer_id] : []);
	const name = (id: string) => customers?.customers.find((c) => c.id === id)?.name ?? id;
	const list = members?.members ?? [];
	return (
		<div className="space-y-6">
			<Section title={t("teams.members")}>
				<ChipList
					disabled={!canUpdate}
					items={list.map((m) => ({ id: m.user_id, label: m.user_name || m.user_email, source: m.source }))}
					emptyText={t("teams.noMembers")}
					onRemove={(uid) => attempt(() => removeMember({ teamId: team.id, userId: uid }).unwrap())}
					adder={
						canUpdate && (
							<UserPicker
								value=""
								exclude={list.map((m) => m.user_id)}
								placeholder={t("teams.addMember")}
								onChange={(v) => v && attempt(() => addMember({ teamId: team.id, userId: v }).unwrap())}
							/>
						)
					}
				/>
			</Section>
			<Section title={t("teams.customers")}>
				<ChipList
					disabled={!canUpdate}
					items={customerIds.map((c) => ({ id: c, label: name(c) }))}
					emptyText={t("teams.noCustomers")}
					onRemove={(c) => attempt(() => removeCustomer({ teamId: team.id, customerId: c }).unwrap())}
					adder={
						canUpdate && (
							<StaticPicker
								value=""
								exclude={customerIds}
								placeholder={t("teams.addCustomer")}
								options={(customers?.customers ?? []).map((c) => ({ value: c.id, label: c.name }))}
								onChange={(v) => v && attempt(() => addCustomer({ teamId: team.id, customerId: v }).unwrap())}
							/>
						)
					}
				/>
			</Section>
			<EntityAccessProfileField
				entityType="team"
				entityId={team.id}
				entityName={team.name}
				legacyLimits={{ budgets: team.budgets ?? [], rateLimit: team.rate_limit }}
				canManage={canProfiles}
				enabled
			/>
		</div>
	);
}
