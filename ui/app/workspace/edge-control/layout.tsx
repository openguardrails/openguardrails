import { createFileRoute, Navigate, Outlet, useChildMatches } from "@tanstack/react-router";
import { NoPermissionView } from "@/components/noPermissionView";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { useIsAuthEnabledQuery } from "@/lib/store/apis/sessionApi";
import { withBasePath } from "@/lib/utils/basePath";
import { useTranslation } from "react-i18next";

function Edge() {
	const { t } = useTranslation("shell");
	const devices = useRbac(RbacResource.Devices, RbacOperation.View);
	const apps = useRbac(RbacResource.Inventory, RbacOperation.View);
	const config = useRbac(RbacResource.EdgeConfig, RbacOperation.View);
	const { data } = useIsAuthEnabledQuery();
	const children = useChildMatches();
	if (!devices && !apps && !config) return <NoPermissionView entity="edge" />;
	if (!children.length)
		return (
			<Navigate
				replace
				to={devices ? "/workspace/edge-control/devices" : apps ? "/workspace/edge-control/applications" : "/workspace/edge-control/network"}
			/>
		);
	return (
		<>
			{data && !data.is_auth_enabled && (
				<p className="m-3 rounded-md border p-3 text-sm">
					{t("managementAuth")}{" "}
					<a className="underline" href={withBasePath("/workspace/config/security")}>
						{t("nav.security")}
					</a>
				</p>
			)}
			<Outlet />
		</>
	);
}
export const Route = createFileRoute("/workspace/edge-control")({ component: Edge });
