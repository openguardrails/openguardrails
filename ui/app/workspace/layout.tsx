import { createFileRoute, Outlet, redirect } from "@tanstack/react-router";
import { ClientLayout } from "../clientLayout";

function WorkspaceLayout({ children }: { children: React.ReactNode }) {
	return <ClientLayout>{children}</ClientLayout>;
}

function RouteComponent() {
	return (
		<WorkspaceLayout>
			<Outlet />
		</WorkspaceLayout>
	);
}

export const Route = createFileRoute("/workspace")({
	beforeLoad: ({ location }) => {
		if (location.pathname === "/workspace" || location.pathname === "/workspace/") {
			// OpenGuardrails lands on the Home page (quickstart + agent pointers).
			throw redirect({ to: "/workspace/home", replace: true });
		}
	},
	component: RouteComponent,
});