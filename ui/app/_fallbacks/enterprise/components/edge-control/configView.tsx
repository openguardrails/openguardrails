import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import FullPageLoader from "@/components/fullPageLoader";
import { LoadErrorView } from "@/components/loadErrorView";
import PageTitle from "@/components/pageTitle";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage, useGetEdgeSettingsQuery, useUpdateEdgeSettingsMutation } from "@/lib/store";
import { EdgeDomainRule, EdgeFailMode, EdgeSettings } from "@/lib/types/edge";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { CACard } from "./caCard";
import { RoutingModes } from "./routingModes";
import { TokensCard } from "./tokensCard";

const parseDomains = (text: string): EdgeDomainRule[] | null => {
	try {
		const v: unknown = JSON.parse(text);
		return Array.isArray(v) ? (v as EdgeDomainRule[]) : null;
	} catch {
		return null;
	}
};

const toText = (d: EdgeDomainRule[]) => JSON.stringify(d, null, 2);

function SettingsForm({ settings, canEdit, network }: { settings: EdgeSettings; canEdit: boolean; network: boolean }) {
	const { t } = useTranslation("config");
	const [draft, setDraft] = useState(settings);
	const [domains, setDomains] = useState(() => toText(settings.domains));
	const [update, { isLoading }] = useUpdateEdgeSettingsMutation();
	const parsed = parseDomains(domains);
	const pollOk = Number.isInteger(draft.poll_interval_seconds) && draft.poll_interval_seconds >= 5;
	const pinOk = Number.isInteger(draft.pin_failure_ttl_seconds) && draft.pin_failure_ttl_seconds >= 0;
	const hasChanges = domains !== toText(settings.domains) || JSON.stringify(draft) !== JSON.stringify(settings);

	const save = async () => {
		if (!parsed) return;
		try {
			await update({ ...draft, domains: parsed }).unwrap();
			toast.success(t("edge.saved"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};

	const number = (key: "poll_interval_seconds" | "pin_failure_ttl_seconds", label: string, hint: string, ok: boolean) => (
		<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
			<div className="space-y-0.5">
				<Label htmlFor={`edge-${key}`} className="text-sm font-medium">
					{label}
				</Label>
				<p className="text-muted-foreground text-sm">{hint}</p>
			</div>
			<Input
				id={`edge-${key}`}
				data-testid={`edge-${key}`}
				type="number"
				className="w-32 shrink-0"
				aria-invalid={!ok}
				value={Number.isNaN(draft[key]) ? "" : draft[key]}
				disabled={!canEdit}
				onChange={(e) => setDraft({ ...draft, [key]: e.target.valueAsNumber })}
			/>
		</div>
	);

	return (
		<>
			{!network && (
				<>
					{number("poll_interval_seconds", t("edge.settings.poll"), t("edge.settings.pollHint"), pollOk)}
					<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="edge-allow-pending" className="text-sm font-medium">
								{t("edge.settings.allowPending")}
							</Label>
							<p className="text-muted-foreground text-sm">{t("edge.settings.allowPendingHint")}</p>
						</div>
						<Switch
							id="edge-allow-pending"
							data-testid="edge-allow-pending"
							checked={draft.allow_pending}
							disabled={!canEdit}
							onCheckedChange={(allow_pending) => setDraft({ ...draft, allow_pending })}
						/>
					</div>
					<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="edge-mcp-enforcement" className="text-sm font-medium">
								{t("edge.settings.mcpEnforcement")}
							</Label>
							<p className="text-muted-foreground text-sm">{t("edge.settings.mcpEnforcementHint")}</p>
						</div>
						<Switch
							id="edge-mcp-enforcement"
							data-testid="edge-mcp-enforcement"
							checked={draft.mcp_enforcement ?? false}
							disabled={!canEdit}
							onCheckedChange={(mcp_enforcement) => setDraft({ ...draft, mcp_enforcement })}
						/>
					</div>
				</>
			)}
			{network && (
				<>
					<RoutingModes modes={draft.apps} disabled={!canEdit} onChange={(apps) => setDraft({ ...draft, apps })} />
					<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="edge-interception" className="text-sm font-medium">
								{t("edge.settings.interception")}
							</Label>
							<p className="text-muted-foreground text-sm">{t("edge.settings.interceptionHint")}</p>
						</div>
						<Switch
							id="edge-interception"
							data-testid="edge-interception"
							checked={draft.interception}
							disabled={!canEdit}
							onCheckedChange={(interception) => setDraft({ ...draft, interception })}
						/>
					</div>
					<div className="flex items-center justify-between gap-4 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="edge-fail-mode" className="text-sm font-medium">
								{t("edge.settings.failMode")}
							</Label>
							<p className="text-muted-foreground text-sm">{t("edge.settings.failModeHint")}</p>
						</div>
						<Select value={draft.fail_mode} disabled={!canEdit} onValueChange={(v) => setDraft({ ...draft, fail_mode: v as EdgeFailMode })}>
							<SelectTrigger id="edge-fail-mode" className="w-56 shrink-0" data-testid="edge-fail-mode">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								<SelectItem value="open">{t("edge.settings.failOpen")}</SelectItem>
								<SelectItem value="closed">{t("edge.settings.failClosed")}</SelectItem>
							</SelectContent>
						</Select>
					</div>
					{number("pin_failure_ttl_seconds", t("edge.settings.pin"), t("edge.settings.pinHint"), pinOk)}
					<div className="space-y-2 rounded-sm border p-4">
						<div className="space-y-0.5">
							<Label htmlFor="edge-domains" className="text-sm font-medium">
								{t("edge.settings.domains")}
							</Label>
							<p className="text-muted-foreground text-sm">{t("edge.settings.domainsHint")}</p>
						</div>
						<Textarea
							id="edge-domains"
							data-testid="edge-domains"
							className="h-80 font-mono text-xs"
							spellCheck={false}
							aria-invalid={!parsed}
							value={domains}
							disabled={!canEdit}
							onChange={(e) => setDomains(e.target.value)}
						/>
						{!parsed && <p className="text-destructive text-sm">{t("edge.settings.domainsInvalid")}</p>}
					</div>
				</>
			)}
			<div className="bg-card sticky bottom-0 flex justify-end py-2">
				<Button
					onClick={save}
					disabled={!hasChanges || !canEdit || isLoading || !parsed || !pollOk || !pinOk}
					data-testid="edge-settings-save-btn"
				>
					{isLoading ? t("saving") : t("saveChanges")}
				</Button>
			</div>
		</>
	);
}

export default function ConfigView({ network = false }: { network?: boolean }) {
	const { t: nav } = useTranslation("shell");
	const { t } = useTranslation("config");
	const authenticated = !!useIsAuthEnabledQuery().data?.is_auth_enabled;
	const canEdit = useRbac(RbacResource.EdgeConfig, RbacOperation.Update) && authenticated;
	const canRemove = useRbac(RbacResource.EdgeConfig, RbacOperation.Delete) && authenticated;
	const { data, isLoading, error, refetch } = useGetEdgeSettingsQuery();

	if (isLoading) return <FullPageLoader />;
	if (!data) return <LoadErrorView entity={t("edge.settings.title")} error={error} onRetry={refetch} />;
	return (
		<div className="mx-auto w-full max-w-4xl space-y-4">
			<PageTitle title={network ? nav("titles.edgeNetwork") : t("edge.settings.title")}>
				{network ? nav("edgeNetworkHint") : t("edge.settings.description")}
			</PageTitle>
			{network ? <CACard canEdit={canEdit} /> : <TokensCard canEdit={canRemove} />}
			<SettingsForm network={network} key={JSON.stringify(data)} settings={data} canEdit={canEdit} />
		</div>
	);
}
