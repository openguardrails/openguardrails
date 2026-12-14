import { Button } from "@/components/ui/button";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { useGetSignalsQuery } from "@/lib/store/apis/signalsApi";
import { allSignalCelVariables } from "@/lib/utils/signals";
import { Link } from "@tanstack/react-router";
import { Trans, useTranslation } from "react-i18next";

// SignalsCelHint lists the `signals.*` variables a rule can read, each one
// click to copy for the CEL editor, and how an unknown answer reads. With no
// signal defined it points at the Signals page instead.
export function SignalsCelHint() {
	const { t } = useTranslation("models", { keyPrefix: "signals.cel" });
	const { data } = useGetSignalsQuery();
	const { copy } = useCopyToClipboard();
	const variables = allSignalCelVariables(data?.signals);
	if (!data) return null;
	return (
		<div className="text-muted-foreground space-y-1.5 text-xs" data-testid="routing-rule-signals-hint">
			{variables.length === 0 ? (
				<p>
					<Trans
						t={t}
						i18nKey="none"
						components={{ link: <Link to="/workspace/signals" className="text-primary underline-offset-2 hover:underline" /> }}
					/>
				</p>
			) : (
				<>
					<p>{t("available")}</p>
					<div className="flex flex-wrap gap-1">
						{variables.map((variable) => (
							<Button
								key={variable.path}
								type="button"
								variant="outline"
								size="sm"
								className="h-6 px-1.5 font-mono text-[11px]"
								title={t("copyVariable")}
								onClick={() => void copy(variable.path)}
							>
								{variable.path}
							</Button>
						))}
					</div>
					<p>{t("unknownHint")}</p>
				</>
			)}
		</div>
	);
}
