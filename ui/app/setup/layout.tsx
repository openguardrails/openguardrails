import { ThemeProvider } from "@/components/themeProvider";
import i18n from "@/lib/i18n";
import { ReduxProvider } from "@/lib/store/provider";
import { DEFAULT_POST_LOGIN_PATH } from "@/lib/utils/loginGoto";
import { getApiBaseUrl } from "@/lib/utils/port";
import { createFileRoute, redirect } from "@tanstack/react-router";
import { NuqsAdapter } from "nuqs/adapters/tanstack-router";
import { I18nextProvider } from "react-i18next";
import SetupView from "./page";

function RouteComponent() {
	return (
		<I18nextProvider i18n={i18n}>
			<ThemeProvider attribute="class" defaultTheme="system" enableSystem>
				<ReduxProvider>
					<NuqsAdapter>
						<div className="bg-background min-h-screen">
							<SetupView />
						</div>
					</NuqsAdapter>
				</ReduxProvider>
			</ThemeProvider>
		</I18nextProvider>
	);
}

interface SetupSearch {
	// "ngila": only the Ngila key step (reachable after the first run).
	step?: "ngila";
	// "enterprise": open on the enterprise form (a builder switching modes).
	mode?: "enterprise";
}

// /setup is the first-run page: builder or enterprise, then the Ngila key.
// Once the choice is made it only serves the Ngila step and a builder's
// switch to enterprise; anything else goes on to the workspace.
export const Route = createFileRoute("/setup")({
	validateSearch: (search: Record<string, unknown>): SetupSearch => ({
		step: search.step === "ngila" ? "ngila" : undefined,
		mode: search.mode === "enterprise" ? "enterprise" : undefined,
	}),
	loaderDeps: ({ search }) => search,
	loader: async ({ deps }) => {
		let data: { setup_required?: boolean; is_auth_enabled?: boolean; has_valid_token?: boolean } | null = null;
		try {
			const res = await fetch(`${getApiBaseUrl()}/session/is-auth-enabled`, { credentials: "include" });
			if (res.ok) data = await res.json();
		} catch {
			// Unreachable: show the page; its calls report the error.
		}
		if (!data || data.setup_required) return;
		const signedOut = !!data.is_auth_enabled && !data.has_valid_token;
		if (signedOut) throw redirect({ to: "/login" });
		const switching = deps.mode === "enterprise" && !data.is_auth_enabled;
		if (deps.step !== "ngila" && !switching) throw redirect({ href: DEFAULT_POST_LOGIN_PATH });
	},
	component: RouteComponent,
});
