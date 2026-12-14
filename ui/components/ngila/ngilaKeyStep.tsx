import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { getErrorMessage } from "@/lib/store";
import { useGetNgilaKeyQuery, useSetNgilaKeyMutation } from "@/lib/store/apis/ngilaApi";
import { withBasePath } from "@/lib/utils/basePath";
import { Check, ExternalLink } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";

const NGILA_CONSOLE_URL = "https://console.ngila.ai";

// NgilaKeyStep connects the built-in Ngila provider: Ngila-Judge answers the
// gateway's routing and guardrails, and only its key may be missing. The user
// signs up at the Ngila console with Google, pastes the key, or skips: until
// a key is there, Ngila-backed checks fail open.
export function NgilaKeyStep({ onDone, onSkip }: { onDone: () => void; onSkip: () => void }) {
	const { t } = useTranslation("login", { keyPrefix: "setup.ngila" });
	const { data: status } = useGetNgilaKeyQuery();
	const [setKey, { isLoading }] = useSetNgilaKeyMutation();
	const [value, setValue] = useState("");
	const [error, setError] = useState("");
	const consoleUrl = status?.console_url || NGILA_CONSOLE_URL;

	const save = async (e: React.FormEvent<HTMLFormElement>) => {
		e.preventDefault();
		setError("");
		try {
			await setKey({ value: value.trim() }).unwrap();
			onDone();
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	return (
		<div className="space-y-5" data-testid="setup-ngila-step">
			<div className="flex items-start gap-3">
				<img src={withBasePath("/images/ngila.svg")} alt="" className="size-9 shrink-0 dark:hidden" aria-hidden="true" />
				<img src={withBasePath("/images/ngila-dark.svg")} alt="" className="hidden size-9 shrink-0 dark:block" aria-hidden="true" />
				<div className="space-y-1">
					<h2 className="text-foreground text-base font-semibold">{t("title")}</h2>
					<p className="text-muted-foreground text-sm">{t("body")}</p>
				</div>
			</div>

			{status?.ready ? (
				<div className="flex items-center gap-2 rounded-sm border px-3 py-2 text-sm" data-testid="setup-ngila-ready">
					<Check className="size-4 text-green-600" aria-hidden="true" />
					{status.key_source === "env" ? t("readyFromEnv") : t("ready")}
				</div>
			) : (
				<ol className="text-muted-foreground list-decimal space-y-1 pl-5 text-sm">
					<li>{t("stepSignUp")}</li>
					<li>{t("stepCreateKey")}</li>
					<li>{t("stepPaste")}</li>
				</ol>
			)}

			<Button asChild variant="outline" className="h-9 w-full text-sm" data-testid="setup-ngila-signup">
				<a href={`${consoleUrl}/keys`} target="_blank" rel="noopener noreferrer">
					<ExternalLink className="size-4" />
					{t("getKey")}
				</a>
			</Button>

			<form onSubmit={save} className="space-y-3">
				{error && <div className="bg-destructive/10 text-destructive rounded-sm p-3 text-sm">{error}</div>}
				<div className="space-y-2">
					<Label htmlFor="ngila-key" className="text-sm font-medium">
						{t("keyLabel")}
					</Label>
					<Input
						id="ngila-key"
						type="password"
						autoComplete="off"
						placeholder={t("keyPlaceholder")}
						value={value}
						onChange={(e) => setValue(e.target.value)}
						className="text-sm"
						data-testid="setup-ngila-key-input"
					/>
				</div>
				<div className="flex gap-2">
					<Button
						type="button"
						variant="ghost"
						className="h-9 flex-1 text-sm"
						onClick={onSkip}
						data-testid="setup-ngila-skip"
					>
						{status?.ready ? t("continue") : t("skip")}
					</Button>
					<Button
						type="submit"
						className="h-9 flex-1 text-sm"
						disabled={!value.trim() || isLoading}
						isLoading={isLoading}
						data-testid="setup-ngila-save"
					>
						{t("save")}
					</Button>
				</div>
				{!status?.ready && <p className="text-muted-foreground text-xs">{t("skipHint")}</p>}
			</form>
		</div>
	);
}
