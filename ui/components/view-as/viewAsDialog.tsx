import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useViewAsMutation } from "@/lib/store/apis/organizationApi";
import { getViewAsUserId, openViewAsTab } from "@/lib/store/utils/viewAs";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { UserPicker } from "@enterprise/components/org/entityPicker";
import { attempt } from "@enterprise/components/org/shared";

/** View-as needs Users:ViewAs, a signed-in session, and not already viewing as someone. */
export const useCanViewAs = () => {
	const allowed = useRbac(RbacResource.Users, RbacOperation.ViewAs);
	const { data } = useIsAuthEnabledQuery();
	return allowed && !!data?.is_auth_enabled && !!data?.has_valid_token && !getViewAsUserId();
};

export default function ViewAsDialog({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
	const { t } = useTranslation("org");
	const { t: tCommon } = useTranslation("common");
	const [userId, setUserId] = useState("");
	const [start, { isLoading }] = useViewAsMutation();
	return (
		<Dialog open={open} onOpenChange={onOpenChange}>
			<DialogContent className="max-w-md">
				<DialogHeader>
					<DialogTitle>{t("viewAs.title")}</DialogTitle>
					<DialogDescription>{t("viewAs.description")}</DialogDescription>
				</DialogHeader>
				<UserPicker value={userId} onChange={setUserId} placeholder={t("pickers.selectUser")} />
				<DialogFooter>
					<Button variant="outline" onClick={() => onOpenChange(false)}>
						{tCommon("cancel")}
					</Button>
					<Button
						disabled={!userId || isLoading}
						data-testid="view-as-start-btn"
						onClick={async () => {
							if (await attempt(() => start(userId).unwrap())) {
								openViewAsTab(userId);
								onOpenChange(false);
								setUserId("");
							}
						}}
					>
						{t("viewAs.start")}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
