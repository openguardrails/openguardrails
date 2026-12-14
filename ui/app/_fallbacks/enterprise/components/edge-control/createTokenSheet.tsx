import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { getErrorMessage, useCreateEdgeTokenMutation } from "@/lib/store";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

interface Props {
	onClose: () => void;
	/** Called with the command that enrolls a device; the token in it is shown once. */
	onCreated: (command: string) => void;
}

/** Mount per use, so each opening starts from an empty form. */
export function CreateTokenSheet({ onClose, onCreated }: Props) {
	const { t } = useTranslation("config");
	const { t: tCommon } = useTranslation("common");
	const [form, setForm] = useState({ name: "", virtualKey: "", maxUses: "1", hours: "24" });
	const [create, { isLoading }] = useCreateEdgeTokenMutation();

	const maxUses = Number(form.maxUses);
	const hours = Number(form.hours);
	const valid = form.name.trim() !== "" && Number.isInteger(maxUses) && maxUses >= 1 && Number.isInteger(hours) && hours >= 1;

	const submit = async (e: React.FormEvent) => {
		e.preventDefault();
		const vk = form.virtualKey.trim();
		try {
			const res = await create({
				name: form.name.trim(),
				...(vk ? { virtual_key: vk } : {}),
				max_uses: maxUses,
				expires_in_seconds: hours * 3600,
			}).unwrap();
			onCreated(res.token);
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	const text = (key: "name" | "virtualKey", label: string, hint?: string) => (
		<div className="space-y-2">
			<Label htmlFor={`edge-token-${key}`}>{label}</Label>
			<Input
				id={`edge-token-${key}`}
				data-testid={`edge-token-${key}-input`}
				autoComplete="off"
				value={form[key]}
				onChange={(e) => setForm({ ...form, [key]: e.target.value })}
			/>
			{hint && <p className="text-muted-foreground text-xs">{hint}</p>}
		</div>
	);
	const number = (key: "maxUses" | "hours", label: string) => (
		<div className="flex items-center justify-between gap-4 rounded-lg border px-4 py-2">
			<Label htmlFor={`edge-token-${key}`} className="text-sm font-normal">
				{label}
			</Label>
			<Input
				id={`edge-token-${key}`}
				data-testid={`edge-token-${key}-input`}
				type="number"
				min="1"
				className="w-24"
				value={form[key]}
				onChange={(e) => setForm({ ...form, [key]: e.target.value })}
			/>
		</div>
	);

	return (
		<Sheet open onOpenChange={(open) => !open && onClose()}>
			<SheetContent className="flex w-full flex-col overflow-x-hidden px-0" data-testid="edge-token-sheet">
				<SheetHeader className="flex flex-col items-start pt-8" headerClassName="px-4 md:px-6">
					<SheetTitle>{t("edge.tokens.create")}</SheetTitle>
					<SheetDescription>{t("edge.tokens.description")}</SheetDescription>
				</SheetHeader>
				<form onSubmit={submit} className="flex min-h-0 flex-1 flex-col">
					<div className="flex-1 space-y-4 overflow-y-auto px-4 md:px-8">
						{text("name", t("edge.tokens.name"))}
						{text("virtualKey", t("edge.tokens.virtualKey"), t("edge.tokens.virtualKeyHint"))}
						{number("maxUses", t("edge.tokens.maxUses"))}
						{number("hours", t("edge.tokens.hours"))}
					</div>
					<div className="dark:bg-card border-border border-t bg-white px-4 py-4 md:px-8">
						<div className="flex justify-end gap-2">
							<Button type="button" variant="outline" onClick={onClose} disabled={isLoading} data-testid="edge-token-cancel-btn">
								{tCommon("cancel")}
							</Button>
							<Button type="submit" disabled={!valid || isLoading} data-testid="edge-token-submit-btn">
								{tCommon("create")}
							</Button>
						</div>
					</div>
				</form>
			</SheetContent>
		</Sheet>
	);
}
