import { Button } from "@/components/ui/button";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib/contexts/rbacContext";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import UserSheet from "./userSheet";

interface ViewUserDetailsButtonProps {
	userId?: string;
	label?: string;
}

export default function ViewUserDetailsButton({ userId, label }: ViewUserDetailsButtonProps) {
	const { t } = useTranslation("org");
	const canView = useRbac(RbacResource.Users, RbacOperation.View);
	const [open, setOpen] = useState(false);
	if (!userId || !canView) return null;
	return (
		<>
			<Button type="button" variant="link" size="sm" className="h-auto p-0" onClick={() => setOpen(true)}>
				{label ?? t("users.viewDetails")}
			</Button>
			{open && <UserSheet userId={userId} onClose={() => setOpen(false)} />}
		</>
	);
}
