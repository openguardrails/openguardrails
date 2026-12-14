import { Dog } from "lucide-react";
import UnavailableView from "../../views/unavailableView";

interface EnableToggleProps {
	enabled: boolean;
	onToggle: () => void;
	disabled?: boolean;
}

interface DatadogConnectorViewProps {
	onDelete?: () => void;
	isDeleting?: boolean;
	enableToggle?: EnableToggleProps;
}

export default function DatadogConnectorView(_props: DatadogConnectorViewProps) {
	return (
		<div className="space-y-6">
			{/* Content - not available yet; no delete/save buttons */}
			<div className="space-y-4">
				<div className="flex w-full flex-col items-center justify-center py-8">
					<UnavailableView
						align="middle"
						className="mx-auto w-full max-w-lg"
						icon={<Dog className="h-[5.5rem] w-[5.5rem]" strokeWidth={1} />}
						title="Datadog" // i18n-ignore: brand name
					/>
				</div>
			</div>
		</div>
	);
}