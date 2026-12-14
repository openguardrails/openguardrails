import { ClusterOverviewView } from "@/components/cluster/clusterOverviewView";

// Topology and Diagnostics tabs.
export default function ClusterOverviewPage() {
	return (
		<div className="mx-auto w-full max-w-7xl p-4 md:p-0">
			<ClusterOverviewView />
		</div>
	);
}
