import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useCreateApiKeyMutation, useDeleteApiKeyMutation, useGetApiKeysQuery, useGetMeQuery } from "@enterprise/lib/store/apis/orgApi";
import { Copy, KeyRound, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { UserPicker } from "../org/entityPicker";
import { ConfirmDialog, Section, attempt, formatDate } from "../org/shared";

/** Personal API keys (`ogr-ak-…`): each acts as its user, with that user's role. */
export function PersonalApiKeys() {
	const { t } = useTranslation("org");
	const canCreate = useRbac(RbacResource.APIKeys, RbacOperation.Create);
	const canDelete = useRbac(RbacResource.APIKeys, RbacOperation.Delete);
	const { data: me } = useGetMeQuery();
	const isLocalAdmin = !!me?.user?.is_local_admin;
	const { data } = useGetApiKeysQuery();
	const [create, { isLoading }] = useCreateApiKeyMutation();
	const [remove] = useDeleteApiKeyMutation();
	const [name, setName] = useState("");
	const [expires, setExpires] = useState("");
	const [userId, setUserId] = useState("");
	const [created, setCreated] = useState<string | null>(null);
	const [deleting, setDeleting] = useState<string | null>(null);
	const { copy } = useCopyToClipboard();

	const submit = () =>
		attempt(async () => {
			const r = await create({
				name: name || "API key",
				...(isLocalAdmin ? { user_id: userId } : {}),
				...(expires ? { expires_at: new Date(expires).toISOString() } : {}),
			}).unwrap();
			setCreated(r.api_key.value ?? null);
			setName("");
			setExpires("");
		});

	return (
		<Section title={t("apiKeys.title")}>
			<div className="space-y-4">
				<p className="text-muted-foreground text-sm">{t("apiKeys.description")}</p>
				{canCreate && (
					<div className="grid grid-cols-1 items-end gap-3 md:grid-cols-4">
						<div className="space-y-1">
							<Label htmlFor="ak-name">{t("apiKeys.name")}</Label>
							<Input id="ak-name" value={name} placeholder="ci" onChange={(e) => setName(e.target.value)} />
						</div>
						<div className="space-y-1">
							<Label htmlFor="ak-expires">{t("apiKeys.expires")}</Label>
							<Input id="ak-expires" type="date" value={expires} onChange={(e) => setExpires(e.target.value)} />
						</div>
						{isLocalAdmin && (
							<div className="space-y-1">
								<Label>{t("apiKeys.actsAs")}</Label>
								<UserPicker value={userId} onChange={setUserId} />
							</div>
						)}
						<Button onClick={submit} disabled={isLoading || (isLocalAdmin && !userId)} data-testid="api-key-create-btn">
							<KeyRound className="h-4 w-4" />
							{t("apiKeys.create")}
						</Button>
					</div>
				)}
				{created && (
					<div className="bg-muted space-y-1 rounded p-3">
						<p className="text-xs">{t("apiKeys.once")}</p>
						<div className="flex gap-2">
							<code className="flex-1 font-mono text-xs break-all" data-testid="api-key-value">
								{created}
							</code>
							<Button variant="ghost" size="icon" aria-label={t("actions.copy")} onClick={() => copy(created)}>
								<Copy className="h-4 w-4" />
							</Button>
						</div>
					</div>
				)}
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("apiKeys.name")}</TableHead>
							<TableHead>{t("apiKeys.prefix")}</TableHead>
							<TableHead>{t("apiKeys.user")}</TableHead>
							<TableHead>{t("apiKeys.expires")}</TableHead>
							<TableHead>{t("apiKeys.created")}</TableHead>
							<TableHead className="w-10" />
						</TableRow>
					</TableHeader>
					<TableBody>
						{(data?.api_keys ?? []).length === 0 && (
							<TableRow>
								<TableCell colSpan={6} className="text-muted-foreground py-6 text-center">
									{t("apiKeys.empty")}
								</TableCell>
							</TableRow>
						)}
						{(data?.api_keys ?? []).map((k) => (
							<TableRow key={k.id}>
								<TableCell>{k.name}</TableCell>
								<TableCell className="font-mono text-xs">{k.prefix}…</TableCell>
								<TableCell className="text-sm">{k.user_email ?? k.user_id}</TableCell>
								<TableCell className="text-xs">{k.expires_at ? formatDate(k.expires_at) : t("apiKeys.never")}</TableCell>
								<TableCell className="text-xs">{formatDate(k.created_at)}</TableCell>
								<TableCell>
									<Button variant="ghost" size="icon" disabled={!canDelete} aria-label={t("actions.delete")} onClick={() => setDeleting(k.id)}>
										<Trash2 className="h-4 w-4" />
									</Button>
								</TableCell>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
			<ConfirmDialog
				open={!!deleting}
				onOpenChange={(o) => !o && setDeleting(null)}
				title={t("apiKeys.deleteTitle")}
				description={t("apiKeys.deleteDescription")}
				confirmLabel={t("actions.delete")}
				onConfirm={() => deleting && attempt(() => remove(deleting).unwrap(), t("apiKeys.deleted"))}
			/>
		</Section>
	);
}
