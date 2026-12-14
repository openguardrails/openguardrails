import { Badge } from "@/components/ui/badge";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { getLocale } from "@/lib/i18n";
import { getErrorMessage, useDeleteEdgeTokenMutation, useGetEdgeTokensQuery } from "@/lib/store";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ActionsHead, DeleteMenuCell, NoMatchRow } from "./shared";

export function TokensCard({ canEdit }: { canEdit: boolean }) {
	const { t } = useTranslation("config");
	const tokens = useGetEdgeTokensQuery().data?.enrollment_tokens ?? [];
	const [remove] = useDeleteEdgeTokenMutation();
	const onDelete = async (id: string) => {
		try {
			await remove(id).unwrap();
			toast.success(t("edge.tokens.deleted"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	return (
		<div className="space-y-3 rounded-sm border p-4">
			<div className="space-y-0.5">
				<p className="text-sm font-medium">{t("edge.tokens.title")}</p>
				<p className="text-muted-foreground text-sm">{t("edge.tokens.description")}</p>
			</div>
			<div className="overflow-auto rounded-sm border" data-testid="edge-tokens-table">
				<Table>
					<TableHeader>
						<TableRow>
							<TableHead>{t("edge.tokens.name")}</TableHead>
							<TableHead>{t("edge.tokens.uses")}</TableHead>
							<TableHead>{t("edge.tokens.virtualKey")}</TableHead>
							<TableHead>{t("edge.tokens.expires")}</TableHead>
							<ActionsHead />
						</TableRow>
					</TableHeader>
					<TableBody>
						{tokens.length === 0 && <NoMatchRow colSpan={5} empty={t("edge.tokens.empty")} />}
						{tokens.map((k) => (
							<TableRow key={k.id} className="group" data-testid={`edge-token-row-${k.id}`}>
								<TableCell className="max-w-[240px] truncate font-medium">{k.name}</TableCell>
								<TableCell>{`${k.uses} / ${k.max_uses}`}</TableCell>
								<TableCell>
									<Badge variant={k.virtual_key_set ? "secondary" : "outline"}>
										{k.virtual_key_set ? t("edge.tokens.set") : t("edge.tokens.notSet")}
									</Badge>
								</TableCell>
								<TableCell>{new Date(k.expires_at).toLocaleString(getLocale())}</TableCell>
								<DeleteMenuCell
									label={t("edge.tokens.delete")}
									disabled={!canEdit}
									onSelect={() => onDelete(k.id)}
									testId={`edge-token-delete-${k.id}`}
								/>
							</TableRow>
						))}
					</TableBody>
				</Table>
			</div>
		</div>
	);
}
