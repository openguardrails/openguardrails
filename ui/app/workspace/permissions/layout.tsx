import { createFileRoute, Outlet, useChildMatches } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import PermissionPolicies from "./views/permissionPolicies";

function Permissions() {
	const view = useRbac(RbacResource.GuardrailsConfig, RbacOperation.View);
	const children = useChildMatches();
	if (!view) return <NoPermissionView entity="guardrails configuration" />;
	return <div className="mx-auto w-full max-w-7xl">{children.length ? <Outlet /> : <PermissionPolicies />}</div>;
}
export const Route = createFileRoute("/workspace/permissions")({ component: Permissions });
