import { createFileRoute } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import InventoryView from "@enterprise/components/edge-control/inventoryView";
function Page() {
	const allowed = useRbac(RbacResource.Inventory, RbacOperation.View);
	if (!allowed) return <NoPermissionView entity="edge" />;
	return (
		<div className="mx-auto flex min-h-0 w-full max-w-7xl flex-col p-4" data-testid="edge-applications-page">
			<InventoryView catalog="app" />
		</div>
	);
}
export const Route = createFileRoute("/workspace/edge-control/applications")({ component: Page });
