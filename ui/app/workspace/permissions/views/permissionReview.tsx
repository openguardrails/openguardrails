import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useGetPermissionApprovalsQuery, useResolvePermissionApprovalMutation } from "@/lib/store/apis/guardrailsApi";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import FullPageLoader from "@/components/fullPageLoader";
import { BadgeCheck } from "lucide-react";
import { linesToList, listToLines, PageHeader, EmptyState, LoadError } from "../../guardrails/views/shared";

export function PermissionApprovals() {
	const { t } = useTranslation("guardrails");
	const { currentData, error, isLoading: loading, isError, refetch } = useGetPermissionApprovalsQuery(undefined, { pollingInterval: 2000 });
	const [respond, { isLoading }] = useResolvePermissionApprovalMutation();
	async function resolve(id: string, approve: boolean) {
		try {
			await respond({ id, approve }).unwrap();
		} catch (error) {
			toast.error(getErrorMessage(error));
		} finally {
			void refetch();
		}
	}
	if (loading) return <FullPageLoader />;
	return (
		<div className="flex flex-col gap-4">
			<PageHeader title={t("permissions.approvals")} description={t("policyEditor.listHelp.ask")} />
			{isError ? (
				<LoadError error={error} onRetry={refetch} />
			) : !currentData?.enabled || !currentData.pending.length ? (
				<EmptyState
					icon={<BadgeCheck className="size-10" />}
					title={t(currentData?.enabled ? "permissions.emptyQueue" : "permissions.disabled")}
					hint={currentData?.enabled ? undefined : t("review.auth")}
				/>
			) : (
				currentData.pending.map(({ id, remaining_ms, request }) => (
					<section key={id} className="flex min-w-0 flex-col gap-3 rounded-lg border p-4 text-sm">
						<h3 className="font-semibold">
							{t("review.pending")} · {request.policy} · {Math.ceil(remaining_ms / 1000)} s
						</h3>
						<div className="text-muted-foreground break-all">
							{[request.target, request.agent, request.session].filter(Boolean).join(" · ")}
						</div>
						<p className="break-words">{request.reason}</p>
						<pre dir="ltr" className="bg-muted max-h-64 overflow-auto rounded p-3 text-xs">
							{JSON.stringify(request.calls, null, 2)}
						</pre>
						<div className="flex justify-end gap-2">
							<Button variant="outline" disabled={isLoading} onClick={() => resolve(id, false)}>
								{t("review.reject")}
							</Button>
							<Button disabled={isLoading} onClick={() => resolve(id, true)}>
								{t("review.once")}
							</Button>
						</div>
					</section>
				))
			)}
		</div>
	);
}

export function PermissionSettings({ config, set }: { config: Record<string, unknown>; set: (key: string, value: unknown) => void }) {
	const { t } = useTranslation("guardrails");
	const classifier = (config.classifier ?? {}) as Record<string, unknown>;
	const update = (key: string, value: unknown) => set("classifier", { ...classifier, [key]: value });
	return (
		<details className="rounded-md border p-3 text-sm">
			<summary className="cursor-pointer font-medium">{t("review.settings")}</summary>
			<div className="mt-4 grid gap-3">
				<label>
					{t("review.profile")}
					<select
						className="bg-background mt-1 block w-full rounded-md border p-2"
						value={String(config.agent_type ?? "")}
						onChange={(e) => set("agent_type", e.target.value || undefined)}
					>
						<option value="">{t("review.auto")}</option>
						{["all", "coding", "personal", "service", "cowork", "workflow"].map((v) => (
							<option key={v} value={v}>
								{v}
							</option>
						))}
					</select>
				</label>
				<label>
					{t("review.timeout")}
					<Input
						type="number"
						min={0}
						max={300000}
						placeholder="30000"
						value={String(config.approval_timeout_ms ?? "")}
						onChange={(e) =>
							set("approval_timeout_ms", e.target.value === "" ? undefined : Math.min(300000, Math.max(0, Math.floor(+e.target.value))))
						}
					/>
				</label>
				<p className="text-muted-foreground text-xs">{t("review.auth")}</p>
				{config.ngila !== false && (
					<>
						<label>
							{t("review.model")}
							<Input
								placeholder="provider/model"
								defaultValue={String(classifier.model ?? "")}
								onChange={(e) => update("model", e.target.value.trim() || undefined)}
							/>
						</label>
						<label>
							{t("review.budget")}
							<Input
								type="number"
								min={0}
								max={65535}
								placeholder="3"
								value={String(classifier.denial_budget ?? "")}
								onChange={(e) =>
									update("denial_budget", e.target.value === "" ? undefined : Math.min(65535, Math.max(0, Math.floor(+e.target.value))))
								}
							/>
						</label>
						<p className="text-muted-foreground text-xs">{t("review.defaults")}</p>
						{(["environment", "hard_deny", "soft_deny", "soft_allow"] as const).map((key) => (
							<label key={key}>
								{t(`review.${key}`)}
								<Textarea
									rows={2}
									placeholder="$defaults"
									defaultValue={listToLines(classifier[key])}
									onChange={(e) => update(key, linesToList(e.target.value))}
								/>
							</label>
						))}
					</>
				)}
			</div>
		</details>
	);
}
