import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { createFileRoute } from "@tanstack/react-router";
import RouterLearningPage from "./page";

function RouteComponent() {
	// Learning belongs to routing rules and model routers; it shares the routing rules permission.
	const hasAccess = useRbac(RbacResource.RoutingRules, RbacOperation.View);
	if (!hasAccess) {
		return <NoPermissionView entity="router learning" />;
	}
	return <RouterLearningPage />;
}

export const Route = createFileRoute("/workspace/router-learning")({
	component: RouteComponent,
});
