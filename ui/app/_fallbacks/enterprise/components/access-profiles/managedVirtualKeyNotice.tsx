import { Alert, AlertDescription } from "@/components/ui/alert";
import type { UserAccessProfile } from "@enterprise/lib/types/accessProfile";
import { Link } from "@tanstack/react-router";
import { ShieldCheck } from "lucide-react";
import { useTranslation } from "react-i18next";

interface ManagedVirtualKeyNoticeProps {
	isManagedByProfile: boolean;
	managingProfile?: UserAccessProfile;
	ownerGoverned?: boolean;
}

/** Says where a profile-managed key's providers, budgets and limits come from. */
export default function ManagedVirtualKeyNotice({ isManagedByProfile, managingProfile, ownerGoverned }: ManagedVirtualKeyNoticeProps) {
	const { t } = useTranslation("org");
	if (!isManagedByProfile) return null;
	return (
		<Alert data-testid="vk-managed-notice">
			<ShieldCheck className="h-4 w-4" />
			<AlertDescription>
				{ownerGoverned ? t("managedKey.ownerGoverned") : t("managedKey.userManaged", { name: managingProfile?.name ?? t("managedKey.aProfile") })}{" "}
				<Link to="/workspace/governance/access-profiles" className="text-primary underline">
					{t("managedKey.viewProfiles")}
				</Link>
			</AlertDescription>
		</Alert>
	);
}
