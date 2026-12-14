import UnavailableView from "../../views/unavailableView";
import { withBasePath } from "@/lib/utils/basePath";

interface KafkaConnectorViewProps {
	onDelete?: () => void;
	isDeleting?: boolean;
}

/** OSS fallback for the Kafka connector: a "not available yet" card. */
export default function KafkaConnectorView(_props: KafkaConnectorViewProps) {
	return (
		<div className="space-y-6">
			<div className="space-y-4">
				<div className="flex w-full flex-col items-center justify-center py-8">
					<UnavailableView
						align="middle"
						className="mx-auto w-full max-w-lg"
						testIdPrefix="kafka-connector"
						icon={<img src={withBasePath("/images/kafka-logo.svg")} alt="" width={88} height={88} />}
						title="Kafka" // i18n-ignore: brand name
					/>
				</div>
			</div>
		</div>
	);
}
