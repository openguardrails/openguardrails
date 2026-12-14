import { LanguageSwitcher } from "@/components/language-switcher";
import { NgilaKeyStep } from "@/components/ngila/ngilaKeyStep";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { useBranding } from "@/lib/hooks/useBranding";
import { getErrorMessage } from "@/lib/store";
import { useSetupMutation, type DeploymentMode } from "@/lib/store/apis/sessionApi";
import { cn } from "@/lib/utils";
import { DEFAULT_POST_LOGIN_PATH } from "@/lib/utils/loginGoto";
import { MIN_PASSWORD_KINDS, MIN_PASSWORD_LENGTH, passwordKinds } from "@/lib/utils/validation";
import { getRouteApi, useNavigate } from "@tanstack/react-router";
import { Building2, Check, Eye, EyeOff, Laptop } from "lucide-react";
import { useTheme } from "next-themes";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

const route = getRouteApi("/setup");

type Step = "mode" | "admin" | "ngila";

// SetupView is the first run: is this a builder's own machine (no login,
// relaxed defaults, enterprise features hidden) or an enterprise deployment
// (the first admin password now, auth on everything)? Either way it ends on
// the Ngila key, which can wait.
export default function SetupView() {
	const { t } = useTranslation("login", { keyPrefix: "setup" });
	const search = route.useSearch();
	const navigate = useNavigate();
	const { resolvedTheme } = useTheme();
	const [mounted, setMounted] = useState(false);
	useEffect(() => setMounted(true), []);
	const { logoSrc, logoAlt } = useBranding(mounted && resolvedTheme === "dark");
	const [step, setStep] = useState<Step>(search.step === "ngila" ? "ngila" : search.mode === "enterprise" ? "admin" : "mode");
	const [choice, setChoice] = useState<DeploymentMode | null>(search.mode === "enterprise" ? "enterprise" : null);
	const [setup, { isLoading }] = useSetupMutation();
	const [error, setError] = useState("");
	const [username, setUsername] = useState("admin");
	const [password, setPassword] = useState("");
	const [confirm, setConfirm] = useState("");
	const [showPassword, setShowPassword] = useState(false);

	const finish = () => navigate({ href: DEFAULT_POST_LOGIN_PATH });

	const continueWithChoice = async () => {
		setError("");
		if (choice === "enterprise") {
			setStep("admin");
			return;
		}
		try {
			await setup({ mode: "builder" }).unwrap();
			setStep("ngila");
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	const createAdmin = async (e: React.FormEvent<HTMLFormElement>) => {
		e.preventDefault();
		setError("");
		if ([...password].length < MIN_PASSWORD_LENGTH) {
			setError(t("admin.tooShort", { count: MIN_PASSWORD_LENGTH }));
			return;
		}
		if (passwordKinds(password) < MIN_PASSWORD_KINDS) {
			setError(t("admin.tooSimple"));
			return;
		}
		if (password !== confirm) {
			setError(t("admin.mismatch"));
			return;
		}
		try {
			await setup({ mode: "enterprise", username: username.trim(), password }).unwrap();
			setStep("ngila");
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	const modes: { mode: DeploymentMode; icon: typeof Laptop; title: string; body: string; points: string[] }[] = [
		{
			mode: "builder",
			icon: Laptop,
			title: t("builder.title"),
			body: t("builder.body"),
			points: [t("builder.noLogin"), t("builder.openInference"), t("builder.essentials")],
		},
		{
			mode: "enterprise",
			icon: Building2,
			title: t("enterprise.title"),
			body: t("enterprise.body"),
			points: [t("enterprise.adminPassword"), t("enterprise.inferenceAuth"), t("enterprise.allFeatures")],
		},
	];

	return (
		<div className="relative flex min-h-screen items-center justify-center p-4">
			<div className="absolute top-4 right-4">
				<LanguageSwitcher />
			</div>
			<div className={cn("w-full", step === "mode" ? "max-w-2xl" : "max-w-md")}>
				<div className="border-border bg-card w-full space-y-6 rounded-sm border p-8">
					<div className="flex items-center justify-center">
						<img src={logoSrc} alt={logoAlt} width={160} height={26} className="max-h-[40px] w-auto max-w-[220px] object-contain" />
					</div>

					{error && <div className="bg-destructive/10 text-destructive rounded-sm p-3 text-sm">{error}</div>}

					{step === "mode" && (
						<div className="space-y-6" data-testid="setup-mode-step">
							<div className="space-y-2 text-center">
								<h1 className="text-foreground text-lg font-semibold">{t("welcome")}</h1>
								<p className="text-muted-foreground text-sm">{t("chooseMode")}</p>
							</div>
							<div className="grid gap-3 sm:grid-cols-2" role="radiogroup" aria-label={t("chooseMode")}>
								{modes.map(({ mode, icon: Icon, title, body, points }) => (
									<button
										key={mode}
										type="button"
										role="radio"
										aria-checked={choice === mode}
										data-testid={`setup-mode-${mode}`}
										onClick={() => setChoice(mode)}
										className={cn(
											"hover:border-primary/60 flex flex-col gap-3 rounded-sm border p-4 text-left transition-colors",
											choice === mode && "border-primary ring-primary ring-1",
										)}
									>
										<div className="flex items-center gap-2">
											<Icon className="size-5" aria-hidden="true" />
											<span className="text-sm font-semibold">{title}</span>
										</div>
										<p className="text-muted-foreground text-sm">{body}</p>
										<ul className="space-y-1.5">
											{points.map((p) => (
												<li key={p} className="flex items-start gap-2 text-xs">
													<Check className="text-primary mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
													{p}
												</li>
											))}
										</ul>
									</button>
								))}
							</div>
							<p className="text-muted-foreground text-center text-xs">{t("changeLater")}</p>
							<Button
								type="button"
								className="h-9 w-full text-sm"
								disabled={!choice || isLoading}
								isLoading={isLoading}
								onClick={continueWithChoice}
								data-testid="setup-mode-continue"
							>
								{t("continue")}
							</Button>
						</div>
					)}

					{step === "admin" && (
						<form onSubmit={createAdmin} className="space-y-5" data-testid="setup-admin-step">
							<div className="space-y-2 text-center">
								<h1 className="text-foreground text-lg font-semibold">{t("admin.title")}</h1>
								<p className="text-muted-foreground text-sm">{t("admin.body")}</p>
							</div>
							<div className="space-y-2">
								<Label htmlFor="setup-username" className="text-sm font-medium">
									{t("admin.username")}
								</Label>
								<Input
									id="setup-username"
									value={username}
									onChange={(e) => setUsername(e.target.value)}
									required
									autoComplete="username"
									className="text-sm"
								/>
							</div>
							<div className="space-y-2">
								<Label htmlFor="setup-password" className="text-sm font-medium">
									{t("admin.password")}
								</Label>
								<div className="relative">
									<Input
										id="setup-password"
										type={showPassword ? "text" : "password"}
										value={password}
										onChange={(e) => setPassword(e.target.value)}
										required
										autoComplete="new-password"
										placeholder={t("admin.passwordHint", { count: MIN_PASSWORD_LENGTH })}
										className="pr-10 text-sm"
										data-testid="setup-admin-password"
									/>
									<button
										type="button"
										onClick={() => setShowPassword(!showPassword)}
										className="text-muted-foreground hover:text-foreground absolute top-1/2 right-3 -translate-y-1/2 transition-colors"
										aria-label={showPassword ? t("admin.hidePassword") : t("admin.showPassword")}
									>
										{showPassword ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
									</button>
								</div>
							</div>
							<div className="space-y-2">
								<Label htmlFor="setup-confirm" className="text-sm font-medium">
									{t("admin.confirm")}
								</Label>
								<Input
									id="setup-confirm"
									type={showPassword ? "text" : "password"}
									value={confirm}
									onChange={(e) => setConfirm(e.target.value)}
									required
									autoComplete="new-password"
									className="text-sm"
									data-testid="setup-admin-confirm"
								/>
							</div>
							<div className="flex gap-2">
								{!search.mode && (
									<Button type="button" variant="ghost" className="h-9 flex-1 text-sm" onClick={() => setStep("mode")}>
										{t("back")}
									</Button>
								)}
								<Button
									type="submit"
									className="h-9 flex-1 text-sm"
									disabled={isLoading}
									isLoading={isLoading}
									data-testid="setup-admin-submit"
								>
									{t("admin.submit")}
								</Button>
							</div>
						</form>
					)}

					{step === "ngila" && <NgilaKeyStep onDone={finish} onSkip={finish} />}
				</div>
			</div>
		</div>
	);
}
