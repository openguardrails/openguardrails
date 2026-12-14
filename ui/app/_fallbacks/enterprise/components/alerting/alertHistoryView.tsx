import { useTranslation } from "react-i18next";
import AlertingPlaceholderView from "./alertingPlaceholderView";

export default function AlertHistoryView() {
	const { t } = useTranslation("shell");

	return <AlertingPlaceholderView title={t("nav.alerting")} testIdPrefix="alert-history" />;
}
