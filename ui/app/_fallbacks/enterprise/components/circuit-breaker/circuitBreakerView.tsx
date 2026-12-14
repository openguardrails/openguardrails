import { CircuitBoard } from "lucide-react";
import { useTranslation } from "react-i18next";
import UnavailableView from "../views/unavailableView";

export default function CircuitBreakerView() {
	const { t } = useTranslation("shell");

	return (
		<div className="h-full w-full">
			<UnavailableView
				className="mx-auto min-h-[80vh]"
				icon={<CircuitBoard className="h-[5.5rem] w-[5.5rem]" strokeWidth={1} />}
				title={t("nav.circuitBreaker")}
			/>
		</div>
	);
}