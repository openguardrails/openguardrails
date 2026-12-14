import { createFileRoute } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import FindingsView from "../../guardrails/views/findingsView";
function Page() {
	const access = useRbac(RbacResource.Logs, RbacOperation.View);
	return access ? <FindingsView permissions /> : <NoPermissionView entity="guardrail findings" />;
}
export const Route = createFileRoute("/workspace/permissions/decisions")({ component: Page });
