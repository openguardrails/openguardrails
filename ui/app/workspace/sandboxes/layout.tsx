import { createFileRoute, Outlet, useChildMatches } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { SandboxPage } from "./views/sandboxPage";

function Sandboxes() {
	const allowed = useRbac(RbacResource.Sandboxes, RbacOperation.View);
	const children = useChildMatches();
	if (!allowed) return <NoPermissionView entity="sandboxes" />;
	return <div className="mx-auto w-full max-w-7xl">{children.length ? <Outlet /> : <SandboxPage page="instances" />}</div>;
}
export const Route = createFileRoute("/workspace/sandboxes")({ component: Sandboxes });
