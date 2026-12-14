import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { getProviderLabel } from "@/lib/constants/logs";
import { useGetSignalsQuery } from "@/lib/store/apis/signalsApi";
import { NGILA_SIGNUP_URL } from "@/lib/types/signals";
import { cn } from "@/lib/utils";
import { splitModelRef, systemOneNotice } from "@/lib/utils/signals";
import { Link } from "@tanstack/react-router";
import { ExternalLink, KeyRound } from "lucide-react";
import { useTranslation } from "react-i18next";

// SystemOneOnboardingCard is the one card the Signals, Guardrails and Model
// Routers pages show while the System-1 model's provider has no key: signals,
// system-one guardrails and decision routers all ask that model, and fail
// open until it can answer. It reads the readiness the signals list reports,
// and shows nothing while that is unknown (loading, or no permission to read it).
export function SystemOneOnboardingCard({ className }: { className?: string }) {
	const { t } = useTranslation("models", { keyPrefix: "signals.onboarding" });
	const { data } = useGetSignalsQuery();
	const status = data?.system_one;
	const notice = systemOneNotice(status);
	if (!status || !notice) return null;
	const provider = status.provider || splitModelRef(status.default_model).provider;

	return (
		<Alert
			variant={notice === "ngila" ? "info" : "warning"}
			className={cn("gap-y-1.5", className)}
			data-testid="system-one-onboarding-card"
		>
			<KeyRound />
			<AlertTitle>{notice === "ngila" ? t("ngilaTitle") : t("otherTitle", { provider })}</AlertTitle>
			<AlertDescription className="space-y-3">
				<p>
					{notice === "ngila" ? t("ngilaBody", { model: status.default_model }) : t("otherBody", { model: status.default_model, provider })}
				</p>
				<div className="flex flex-wrap gap-2">
					{notice === "ngila" && (
						<Button asChild size="sm" data-testid="system-one-onboarding-signup">
							<a href={status.signup_url || NGILA_SIGNUP_URL} target="_blank" rel="noopener noreferrer">
								<ExternalLink className="size-3.5" />
								{t("getKey")}
							</a>
						</Button>
					)}
					<Button asChild size="sm" variant="outline" data-testid="system-one-onboarding-providers">
						{notice === "ngila" ? (
							<Link to="/setup" search={{ step: "ngila" }}>
								{t("addKey", { provider: getProviderLabel("ngila") })}
							</Link>
						) : (
							<Link to="/workspace/providers" search={{ provider }}>
								{t("addKey", { provider })}
							</Link>
						)}
					</Button>
				</div>
			</AlertDescription>
		</Alert>
	);
}
