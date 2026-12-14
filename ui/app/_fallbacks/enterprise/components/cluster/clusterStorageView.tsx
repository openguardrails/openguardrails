import { Layers } from "lucide-react";
import { useTranslation } from "react-i18next";
import UnavailableView from "../views/unavailableView";

export default function ClusterStorageView() {
	const { t } = useTranslation("shell");
	return (
		<div className="h-full w-full">
			<UnavailableView
				className="mx-auto min-h-[80vh]"
				icon={<Layers className="h-[5.5rem] w-[5.5rem]" strokeWidth={1} />}
				title={t("nav.clusterStorage")}
			/>
		</div>
	);
}