import type { UserAccessProfile } from "@enterprise/lib/types/accessProfile";
import { useTranslation } from "react-i18next";

interface ManagedVirtualKeyActionsProps {
	managingProfile?: UserAccessProfile;
}

/** In the key sheet of a profile-managed key: only its name and description can change here. */
export default function ManagedVirtualKeyActions({ managingProfile }: ManagedVirtualKeyActionsProps) {
	const { t } = useTranslation("org");
	return (
		<p className="text-muted-foreground text-xs" data-testid="vk-managed-actions">
			{t("managedKey.lockedHint", { name: managingProfile?.name ?? t("managedKey.aProfile") })}
		</p>
	);
}
