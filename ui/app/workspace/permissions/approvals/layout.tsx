import { createFileRoute } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { PermissionApprovals } from "../views/permissionReview";
function Page() {
	const access = useRbac(RbacResource.GuardrailsConfig, RbacOperation.Update);
	return access ? <PermissionApprovals /> : <NoPermissionView entity="guardrails configuration" />;
}
export const Route = createFileRoute("/workspace/permissions/approvals")({ component: Page });
