import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";
import { usePropagateAccessProfileMutation } from "@enterprise/lib/store/apis/orgApi";
import type { AccessProfile, PropagateResponse } from "@enterprise/lib/types/accessProfile";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { attempt } from "../org/shared";

const FIELDS = ["provider_configs", "budgets", "rate_limit", "mcp_configs", "virtual_mcps", "relay_grants"] as const;

/** Push template changes to every copy (users and entities), with a dry run first. */
export default function PropagateDialog({ profile, onClose }: { profile: AccessProfile; onClose: () => void }) {
	const { t } = useTranslation("org");
	const { t: tCommon } = useTranslation("common");
	const [fields, setFields] = useState<string[]>(["provider_configs"]);
	const [resetUsage, setResetUsage] = useState(false);
	const [preview, setPreview] = useState<PropagateResponse | null>(null);
	const [result, setResult] = useState<PropagateResponse | null>(null);
	const [propagate, { isLoading }] = usePropagateAccessProfileMutation();
	const toggle = (f: string, on: boolean) => {
		setPreview(null);
		setFields(on ? [...fields, f] : fields.filter((x) => x !== f));
	};
	const run = (dry: boolean) =>
		attempt(async () => {
			const r = await propagate({ id: profile.id, data: { fields, dry_run: dry, reset_usage: resetUsage } }).unwrap();
			if (dry) setPreview(r);
			else setResult(r);
		});

	return (
		<Dialog open onOpenChange={(o) => !o && onClose()}>
			<DialogContent className="max-w-lg">
				<DialogHeader>
					<DialogTitle>{t("propagate.title", { name: profile.name })}</DialogTitle>
					<DialogDescription>{t("propagate.description")}</DialogDescription>
				</DialogHeader>
				{result ? (
					<p className="text-sm">{t("propagate.done", { users: result.affected_users, entities: result.affected_entities })}</p>
				) : (
					<div className="space-y-3">
						{FIELDS.map((f) => (
							<div key={f} className="flex items-center gap-2">
								<Checkbox id={`prop-${f}`} checked={fields.includes(f)} onCheckedChange={(v) => toggle(f, v === true)} />
								<Label htmlFor={`prop-${f}`}>{t(`propagate.fields.${f}`)}</Label>
							</div>
						))}
						<div className="flex items-center gap-2 border-t pt-3">
							<Checkbox id="prop-reset" checked={resetUsage} onCheckedChange={(v) => setResetUsage(v === true)} />
							<Label htmlFor="prop-reset">{t("propagate.resetUsage")}</Label>
						</div>
						{preview && (
							<p className="bg-muted rounded p-2 text-sm" data-testid="propagate-preview">
								{t("propagate.preview", { users: preview.affected_users, entities: preview.affected_entities })}
							</p>
						)}
					</div>
				)}
				<DialogFooter>
					<Button variant="outline" onClick={onClose}>
						{result ? t("actions.close") : tCommon("cancel")}
					</Button>
					{!result &&
						(preview ? (
							<Button onClick={() => run(false)} isLoading={isLoading} disabled={isLoading || fields.length === 0}>
								{t("propagate.apply")}
							</Button>
						) : (
							<Button onClick={() => run(true)} isLoading={isLoading} disabled={isLoading || fields.length === 0}>
								{t("propagate.dryRun")}
							</Button>
						))}
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
