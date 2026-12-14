import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { useBranding } from "@/lib/hooks/useBranding";
import { useGetCustomersQuery, useGetTeamsQuery } from "@/lib/store";
import { useGetUsersQuery } from "@enterprise/lib/store/apis/orgApi";
import { useGetBusinessUnitsQuery } from "@/lib/store/apis/organizationApi";
import type { Team } from "@/lib/types/governance";
import type { User } from "@enterprise/lib/types/user";
import { Building, Building2, ChevronDown, ChevronRight, User as UserIcon, WalletCards } from "lucide-react";
import { useTheme } from "next-themes";
import { type ReactNode, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";

function Node({ icon, label, meta, children, defaultOpen = true }: { icon: ReactNode; label: string; meta?: ReactNode; children?: ReactNode; defaultOpen?: boolean }) {
	const [open, setOpen] = useState(defaultOpen);
	const hasChildren = !!children && (!Array.isArray(children) || children.length > 0);
	return (
		<li>
			<button type="button" className="hover:bg-accent flex w-full items-center gap-2 rounded px-2 py-1 text-left text-sm" onClick={() => setOpen(!open)}>
				{hasChildren ? open ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" /> : <span className="w-3" />}
				{icon}
				<span className="font-medium">{label}</span>
				{meta}
			</button>
			{hasChildren && open && <ul className="ml-5 border-l pl-2">{children}</ul>}
		</li>
	);
}

/** The organization read top down: customers, their business units and teams, and the people in each. */
export function OrgChartView() {
	const { t } = useTranslation("org");
	const { resolvedTheme } = useTheme();
	const { iconSrc } = useBranding(resolvedTheme === "dark");
	const { data: customers } = useGetCustomersQuery({ limit: 500 });
	const { data: teams } = useGetTeamsQuery({ limit: 500 });
	const { data: bus } = useGetBusinessUnitsQuery({ limit: 500 });
	const { data: users } = useGetUsersQuery({ limit: 500 });

	const tree = useMemo(() => {
		const allUsers = users?.users ?? [];
		const inTeam = (id: string) => allUsers.filter((u) => u.teams?.some((m) => m.id === id));
		const inBu = (id: string) => allUsers.filter((u) => u.business_units?.some((m) => m.id === id));
		const teamCustomers = (tm: { customer_id?: string; customer_ids?: string[] }) => tm.customer_ids ?? (tm.customer_id ? [tm.customer_id] : []);
		const allTeams: Team[] = teams?.teams ?? [];
		const allBus = bus?.business_units ?? [];
		return {
			customers: (customers?.customers ?? []).map((c) => ({
				customer: c,
				bus: allBus.filter((b) => b.customer_ids.includes(c.id)),
				teams: allTeams.filter((tm) => teamCustomers(tm).includes(c.id)),
			})),
			looseBus: allBus.filter((b) => b.customer_ids.length === 0),
			looseTeams: allTeams.filter((tm) => teamCustomers(tm).length === 0),
			inTeam,
			inBu,
			unassigned: allUsers.filter((u) => !u.teams?.length && !u.business_units?.length),
		};
	}, [customers, teams, bus, users]);

	const people = (list: User[]) =>
		list.map((u) => (
			<Node
				key={u.id}
				icon={<UserIcon className="h-4 w-4" />}
				label={u.name || u.email}
				meta={u.role && <Badge variant="outline" className="text-[10px]">{u.role.name}</Badge>}
			/>
		));

	return (
		<div className="flex w-full grow flex-col">
			<PageTitle title={t("orgChart.title")}>{t("orgChart.description")}</PageTitle>
			<div className="rounded-sm border p-4">
				<ul>
					<Node icon={<img src={iconSrc} alt="" className="h-4 w-4" />} label={t("orgChart.organization")}>
						{tree.customers.map(({ customer, bus: cbus, teams: cteams }) => (
							<Node key={customer.id} icon={<WalletCards className="h-4 w-4" />} label={customer.name} meta={<Badge variant="secondary" className="text-[10px]">{t("kinds.customer")}</Badge>}>
								{cbus.map((b) => (
									<Node key={b.id} icon={<Building2 className="h-4 w-4" />} label={b.name} defaultOpen={false}>
										{people(tree.inBu(b.id))}
									</Node>
								))}
								{cteams.map((tm) => (
									<Node key={tm.id} icon={<Building className="h-4 w-4" />} label={tm.name} defaultOpen={false}>
										{people(tree.inTeam(tm.id))}
									</Node>
								))}
							</Node>
						))}
						{tree.looseBus.map((b) => (
							<Node key={b.id} icon={<Building2 className="h-4 w-4" />} label={b.name} defaultOpen={false}>
								{people(tree.inBu(b.id))}
							</Node>
						))}
						{tree.looseTeams.map((tm) => (
							<Node key={tm.id} icon={<Building className="h-4 w-4" />} label={tm.name} defaultOpen={false}>
								{people(tree.inTeam(tm.id))}
							</Node>
						))}
						{tree.unassigned.length > 0 && (
							<Node icon={<UserIcon className="h-4 w-4" />} label={t("orgChart.unassigned")} defaultOpen={false}>
								{people(tree.unassigned)}
							</Node>
						)}
					</Node>
				</ul>
			</div>
		</div>
	);
}
