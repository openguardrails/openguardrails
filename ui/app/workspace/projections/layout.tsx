import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { createFileRoute } from "@tanstack/react-router";
import ProjectionsPage from "./page";

function RouteComponent() {
	// Projections are read by routing rules and share their permission.
	const hasAccess = useRbac(RbacResource.RoutingRules, RbacOperation.View);
	if (!hasAccess) {
		return <NoPermissionView entity="projections" />;
	}
	return <ProjectionsPage />;
}

export const Route = createFileRoute("/workspace/projections")({
	component: RouteComponent,
});
