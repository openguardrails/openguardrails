import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { createFileRoute } from "@tanstack/react-router";
import SignalsPage from "./page";

// Signals are read by routing rules, so the page follows the Routing Rules permission.
function RouteComponent() {
	const hasAccess = useRbac(RbacResource.RoutingRules, RbacOperation.View);
	if (!hasAccess) {
		return <NoPermissionView entity="signals" />;
	}
	return <SignalsPage />;
}

export const Route = createFileRoute("/workspace/signals")({
	component: RouteComponent,
});
