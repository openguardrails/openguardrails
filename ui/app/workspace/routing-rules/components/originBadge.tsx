import { Badge } from "@/components/ui/badge";
import { parseOrigin } from "@/lib/utils/routingActions";
import { useTranslation } from "react-i18next";

// OriginBadge marks an imported signal, projection or rule. Editing it is
// allowed; importing again under the same name replaces it.
export function OriginBadge({ origin }: { origin?: string }) {
	const { t } = useTranslation("models", { keyPrefix: "ruleActions" });
	const parsed = parseOrigin(origin);
	if (!parsed || !origin) return null;
	return (
		<Badge variant="outline" className="font-normal" title={t("originTitle", { origin })} data-testid="origin-badge">
			{parsed.source === "vllm-sr" ? t("originVllmSr") : parsed.source}
		</Badge>
	);
}

// OriginNote is the read-only line a sheet shows for an imported object.
export function OriginNote({ origin }: { origin?: string }) {
	const { t } = useTranslation("models", { keyPrefix: "ruleActions" });
	const parsed = parseOrigin(origin);
	if (!parsed || !origin) return null;
	const label =
		parsed.source === "vllm-sr" && parsed.name
			? t("originImported", { name: parsed.name, hash: parsed.hash ?? "" })
			: t("originOther", { origin });
	return (
		<div className="text-muted-foreground bg-muted/50 rounded-sm border px-3 py-2 text-xs" data-testid="origin-note">
			<p className="font-mono">{label}</p>
			<p className="mt-0.5">{t("originHelp")}</p>
		</div>
	);
}
