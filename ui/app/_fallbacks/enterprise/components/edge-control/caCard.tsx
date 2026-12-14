import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { getErrorMessage, useGenerateEdgeCAMutation, useGetEdgeCAQuery } from "@/lib/store";
import { EdgeNewCA } from "@/lib/types/edge";
import { Copy, Download } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDialog } from "./confirmDialog";

export function CACard({ canEdit }: { canEdit: boolean }) {
	const { t } = useTranslation("config");
	const { t: tCommon } = useTranslation("common");
	const { data } = useGetEdgeCAQuery();
	const [save, { isLoading }] = useGenerateEdgeCAMutation();
	const { copy } = useCopyToClipboard();
	const [mode, setMode] = useState<"generate" | "import">("generate");
	const [replacing, setReplacing] = useState(false);
	const [confirming, setConfirming] = useState(false);
	const [cert, setCert] = useState("");
	const [key, setKey] = useState("");
	// The private key is only in the answer to generate or import.
	const [created, setCreated] = useState<EdgeNewCA | null>(null);

	const exists = !!data?.exists;
	const importing = mode === "import";
	const submit = async () => {
		try {
			const ca = await save({ rotate: exists, ...(importing ? { cert_pem: cert, private_key_pem: key } : {}) }).unwrap();
			setCreated(importing ? null : ca);
			setCert("");
			setKey("");
			setReplacing(false);
			toast.success(importing ? t("edge.ca.imported") : t("edge.ca.generated"));
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	const download = () => {
		const url = URL.createObjectURL(new Blob([data?.cert_pem ?? ""], { type: "application/x-pem-file" }));
		const a = document.createElement("a");
		a.href = url;
		a.download = "ogr-edge-ca.crt";
		a.click();
		URL.revokeObjectURL(url);
	};

	const area = (id: string, label: string, value: string, placeholder: string, onChange?: (v: string) => void) => (
		<div className="space-y-2">
			<Label htmlFor={id}>{label}</Label>
			<Textarea
				id={id}
				data-testid={id}
				className="h-24 font-mono text-xs"
				spellCheck={false}
				autoComplete="off"
				readOnly={!onChange}
				placeholder={placeholder}
				value={value}
				onChange={(e) => onChange?.(e.target.value)}
			/>
		</div>
	);

	return (
		<div className="space-y-4 rounded-sm border p-4" data-testid="edge-ca-card">
			<div className="space-y-0.5">
				<div className="flex items-center gap-2 text-sm font-medium">
					{t("edge.ca.title")}
					<Badge variant={exists ? "success" : "secondary"}>{exists ? t("edge.ca.active") : t("edge.ca.notConfigured")}</Badge>
				</div>
				<p className="text-muted-foreground text-sm">{t("edge.ca.description")}</p>
			</div>

			{exists && (
				<div className="flex flex-wrap items-center gap-3">
					<div className="min-w-0 flex-1">
						<div className="text-muted-foreground text-xs">{t("edge.ca.fingerprint")}</div>
						<code className="font-mono text-xs break-all" data-testid="edge-ca-fingerprint">
							{data?.fingerprint}
						</code>
					</div>
					<Button variant="outline" onClick={() => copy(data?.cert_pem ?? "")} data-testid="edge-ca-copy">
						<Copy className="h-4 w-4" /> {t("edge.ca.copy")}
					</Button>
					<Button variant="outline" onClick={download} data-testid="edge-ca-download">
						<Download className="h-4 w-4" /> {t("edge.ca.download")}
					</Button>
				</div>
			)}

			{created && (
				<div className="space-y-3 rounded-sm border border-dashed p-3">
					<p className="text-sm">{t("edge.ca.keyOnce")}</p>
					{area("edge-ca-new-key", t("edge.ca.privateKey"), created.private_key_pem, "")}
					<div className="flex justify-end gap-2">
						<Button variant="outline" onClick={() => copy(created.private_key_pem)} data-testid="edge-ca-copy-key">
							<Copy className="h-4 w-4" /> {t("edge.ca.copyKey")}
						</Button>
						<Button onClick={() => setCreated(null)} data-testid="edge-ca-key-done">
							{t("edge.tokens.done")}
						</Button>
					</div>
				</div>
			)}

			{exists && !replacing ? (
				<Button variant="outline" disabled={!canEdit} onClick={() => setReplacing(true)} data-testid="edge-ca-replace">
					{t("edge.ca.replace")}
				</Button>
			) : (
				<>
					<Tabs value={mode} onValueChange={(v) => setMode(v === "import" ? "import" : "generate")}>
						<TabsList className="rounded-sm">
							<TabsTrigger value="generate" data-testid="edge-ca-tab-generate">
								{t("edge.ca.generateTab")}
							</TabsTrigger>
							<TabsTrigger value="import" data-testid="edge-ca-tab-import">
								{t("edge.ca.importTab")}
							</TabsTrigger>
						</TabsList>
					</Tabs>
					{importing && (
						<>
							{area("edge-ca-cert", t("edge.ca.certificate"), cert, "-----BEGIN CERTIFICATE-----", setCert)}
							{area("edge-ca-key", t("edge.ca.privateKey"), key, "-----BEGIN PRIVATE KEY-----", setKey)}
						</>
					)}
					<div className="flex justify-end gap-2">
						{exists && (
							<Button variant="outline" onClick={() => setReplacing(false)} data-testid="edge-ca-cancel">
								{tCommon("cancel")}
							</Button>
						)}
						<Button
							disabled={!canEdit || isLoading || (importing && (cert.trim() === "" || key.trim() === ""))}
							onClick={() => (exists ? setConfirming(true) : submit())}
							data-testid="edge-ca-submit"
						>
							{importing ? t("edge.ca.import") : t("edge.ca.generate")}
						</Button>
					</div>
				</>
			)}
			<ConfirmDialog
				open={confirming}
				title={t("edge.ca.rotateTitle")}
				description={t("edge.ca.rotateDescription")}
				action={t("edge.ca.replace")}
				onClose={() => setConfirming(false)}
				onConfirm={() => {
					setConfirming(false);
					void submit();
				}}
			/>
		</div>
	);
}
