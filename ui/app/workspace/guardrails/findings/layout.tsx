import { createFileRoute } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import GuardrailFindingsPage from "./page";

// Findings are log rows, so viewing them needs log access on top of the
// guardrails access the parent route already checks.
function RouteComponent() {
	const hasLogsAccess = useRbac(RbacResource.Logs, RbacOperation.View);
	if (!hasLogsAccess) {
		return <NoPermissionView entity="guardrail findings" />;
	}
	return <GuardrailFindingsPage />;
}

export const Route = createFileRoute("/workspace/guardrails/findings")({
	component: RouteComponent,
});
