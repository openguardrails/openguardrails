import { ClusterSettingsView } from "@/components/cluster/clusterSettingsView";

// Read-only: cluster_config lives in config.json and changes take a restart.
export default function ClusterSettingsPage() {
	return (
		<div className="mx-auto w-full max-w-7xl p-4 md:p-0">
			<ClusterSettingsView />
		</div>
	);
}
