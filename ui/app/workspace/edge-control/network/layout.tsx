import { createFileRoute } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import ConfigView from "@enterprise/components/edge-control/configView";
function Page() {
	const allowed = useRbac(RbacResource.EdgeConfig, RbacOperation.View);
	if (!allowed) return <NoPermissionView entity="edge" />;
	return (
		<div className="mx-auto flex min-h-0 w-full max-w-7xl flex-col p-4" data-testid="edge-network-page">
			<ConfigView network />
		</div>
	);
}
export const Route = createFileRoute("/workspace/edge-control/network")({ component: Page });
