import { Siren } from "lucide-react";
import UnavailableView from "../views/unavailableView";

type AlertingPlaceholderViewProps = {
	title: string;
	testIdPrefix: string;
};

export default function AlertingPlaceholderView({ title, testIdPrefix }: AlertingPlaceholderViewProps) {
	return (
		<div className="h-full w-full">
			<UnavailableView
				className="mx-auto min-h-[80vh]"
				icon={<Siren className="h-[5.5rem] w-[5.5rem]" strokeWidth={1} />}
				title={title}
				testIdPrefix={testIdPrefix}
			/>
		</div>
	);
}
