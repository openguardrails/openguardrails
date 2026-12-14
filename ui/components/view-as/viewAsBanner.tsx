import { Button } from "@/components/ui/button";
import { useGetMeQuery } from "@enterprise/lib/store/apis/orgApi";
import { getViewAsUserId, stopViewAs } from "@/lib/store/utils/viewAs";
import { Eye } from "lucide-react";
import { useTranslation } from "react-i18next";

/** Shown across the top of a tab viewing the dashboard as another user. */
export default function ViewAsBanner() {
	const { t } = useTranslation("org");
	const viewing = !!getViewAsUserId();
	const { data } = useGetMeQuery(undefined, { skip: !viewing });
	if (!viewing) return null;
	const who = data?.user ? data.user.name || data.user.email : getViewAsUserId();
	return (
		<div className="flex items-center gap-3 border-b border-amber-300 bg-amber-50 px-4 py-2 text-sm text-amber-900 dark:border-amber-800 dark:bg-amber-950/40 dark:text-amber-200" data-testid="view-as-banner">
			<Eye className="h-4 w-4" />
			<span>{t("viewAs.banner", { name: who })}</span>
			<Button size="sm" variant="outline" className="ml-auto h-7" onClick={stopViewAs} data-testid="view-as-exit-btn">
				{t("viewAs.exit")}
			</Button>
		</div>
	);
}
