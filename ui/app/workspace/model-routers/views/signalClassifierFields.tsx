import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { useGetSignalsQuery } from "@/lib/store/apis/signalsApi";
import { Link } from "@tanstack/react-router";
import { Controller } from "react-hook-form";
import { Trans, useTranslation } from "react-i18next";
import type { RouterConfigForm } from "./useRouterConfigForm";

// SignalClassifierFields picks the choice signal a "signal" router reads. Its
// models are then set per choice key on the Models tab; the question itself
// is edited on the Signals page, where any routing rule can read it too.
export function SignalClassifierFields({ config }: { config: RouterConfigForm }) {
	const { t } = useTranslation("models", { keyPrefix: "routing.modelRouters.signalClassifier" });
	const { data, isLoading } = useGetSignalsQuery();
	const choiceSignals = (data?.signals ?? []).filter((signal) => signal.question.type === "choice");
	const selected = choiceSignals.find((signal) => signal.name === config.live.signal);
	const error = config.errors.signal?.message;

	return (
		<div className="bg-card space-y-3 rounded-sm border p-4" data-testid="model-router-signal-classifier">
			<div className="space-y-0.5">
				<Label htmlFor="model-router-signal">{t("label")}</Label>
				<p className="text-muted-foreground text-sm">{t("help")}</p>
			</div>
			<Controller
				control={config.form.control}
				name="signal"
				render={({ field }) => (
					<Select value={field.value || undefined} onValueChange={field.onChange} disabled={!config.canUpdate || isLoading}>
						<SelectTrigger id="model-router-signal" className="w-full md:w-96" data-testid="model-router-signal-select">
							<SelectValue placeholder={t("placeholder")} />
						</SelectTrigger>
						<SelectContent>
							{choiceSignals.map((signal) => (
								<SelectItem key={signal.name} value={signal.name}>
									<span className="font-mono">{signal.name}</span>
								</SelectItem>
							))}
							{/* A saved signal that is gone or no longer a choice stays shown, so the field never blanks. */}
							{field.value && !selected && (
								<SelectItem value={field.value}>
									<span className="font-mono">{field.value}</span>
								</SelectItem>
							)}
						</SelectContent>
					</Select>
				)}
			/>
			{error && <p className="text-destructive text-sm">{error}</p>}
			{selected && (
				<p className="text-muted-foreground text-xs" data-testid="model-router-signal-keys">
					{t("keys", { keys: (selected.question.choices ?? []).map((choice) => choice.key).join(", ") })}
				</p>
			)}
			{config.live.signal && !selected && !isLoading && <p className="text-destructive text-xs">{t("notChoice")}</p>}
			<p className="text-muted-foreground text-xs">
				<Trans
					t={t}
					i18nKey={choiceSignals.length === 0 ? "none" : "manage"}
					components={{ link: <Link to="/workspace/signals" className="text-primary underline-offset-2 hover:underline" /> }}
				/>
			</p>
		</div>
	);
}
