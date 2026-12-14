import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
	AlertDialog,
	AlertDialogAction,
	AlertDialogCancel,
	AlertDialogContent,
	AlertDialogDescription,
	AlertDialogFooter,
	AlertDialogHeader,
	AlertDialogTitle,
} from "@/components/ui/alertDialog";
import { getErrorMessage, useIsAuthEnabledQuery } from "@/lib/store";
import { useSetupMutation } from "@/lib/store/apis/sessionApi";
import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

// DeploymentModeCard shows whether this is a builder's machine or an
// enterprise deployment, and switches: a builder goes through the first-run
// enterprise form (first admin password); an enterprise admin can turn login
// and inference auth off again.
export function DeploymentModeCard() {
	const { t } = useTranslation("config", { keyPrefix: "security.deploymentMode" });
	const navigate = useNavigate();
	const { data } = useIsAuthEnabledQuery();
	const [setup, { isLoading }] = useSetupMutation();
	const [confirmOpen, setConfirmOpen] = useState(false);
	const mode = data?.deployment_mode;
	if (!mode) return null;

	const toBuilder = async () => {
		try {
			await setup({ mode: "builder" }).unwrap();
			toast.success(t("switchedToBuilder"));
			setConfirmOpen(false);
			window.location.reload();
		} catch (err) {
			toast.error(getErrorMessage(err));
		}
	};

	return (
		<div className="space-y-3 rounded-sm border p-4" data-testid="security-deployment-mode">
			<div className="flex items-center justify-between gap-4">
				<div className="space-y-1">
					<div className="flex items-center gap-2">
						<span className="text-sm font-medium">{t("title")}</span>
						<Badge variant="secondary">{mode === "builder" ? t("builder") : t("enterprise")}</Badge>
					</div>
					<p className="text-muted-foreground text-sm">{mode === "builder" ? t("builderBody") : t("enterpriseBody")}</p>
				</div>
				{mode === "builder" ? (
					<Button
						variant="outline"
						size="sm"
						onClick={() => navigate({ to: "/setup", search: { mode: "enterprise" } })}
						data-testid="security-switch-enterprise"
					>
						{t("switchToEnterprise")}
					</Button>
				) : (
					<Button variant="outline" size="sm" onClick={() => setConfirmOpen(true)} data-testid="security-switch-builder">
						{t("switchToBuilder")}
					</Button>
				)}
			</div>
			<AlertDialog open={confirmOpen} onOpenChange={setConfirmOpen}>
				<AlertDialogContent>
					<AlertDialogHeader>
						<AlertDialogTitle>{t("confirmTitle")}</AlertDialogTitle>
						<AlertDialogDescription>{t("confirmBody")}</AlertDialogDescription>
					</AlertDialogHeader>
					<AlertDialogFooter>
						<AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
						<AlertDialogAction
							onClick={(e) => {
								e.preventDefault();
								void toBuilder();
							}}
							disabled={isLoading}
						>
							{t("confirm")}
						</AlertDialogAction>
					</AlertDialogFooter>
				</AlertDialogContent>
			</AlertDialog>
		</div>
	);
}
