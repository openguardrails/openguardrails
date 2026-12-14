import "@/lib/i18n";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import ConfigView from "./configView";
import InventoryView from "./inventoryView";

vi.mock("@/components/pageTitle", () => ({ default: ({ title }: { title: string }) => <h1>{title}</h1> }));
vi.mock("@/lib/store/apis/sessionApi", async (importOriginal) => ({
	...(await importOriginal<typeof import("@/lib/store/apis/sessionApi")>()),
	useIsAuthEnabledQuery: () => ({ data: { is_auth_enabled: true } }),
}));
vi.mock("nuqs", async (importOriginal) => ({ ...(await importOriginal<typeof import("nuqs")>()), useQueryState: () => ["mcp", vi.fn()] }));
vi.mock("./tokensCard", () => ({ TokensCard: () => <div data-testid="tokens" /> }));
vi.mock("./caCard", () => ({ CACard: () => <div data-testid="ca" /> }));
vi.mock("./routingModes", () => ({ RoutingModes: () => <div data-testid="routing" /> }));
vi.mock("@/lib/store", async (importOriginal) => ({
	...(await importOriginal<typeof import("@/lib/store")>()),
	useGetEdgeSettingsQuery: () => ({
		data: {
			apps: {},
			domains: [],
			interception: false,
			fail_mode: "closed",
			allow_pending: false,
			mcp_enforcement: true,
			poll_interval_seconds: 15,
			pin_failure_ttl_seconds: 0,
		},
	}),
	useUpdateEdgeSettingsMutation: () => [vi.fn(), {}],
	useDecideEdgeMutation: () => [vi.fn(), {}],
	useGetEdgeAppsQuery: (_: unknown, options: { skip: boolean }) => (options.skip ? {} : { data: { apps: [] } }),
	useGetEdgeMCPServersQuery: (_: unknown, options: { skip: boolean }) => (options.skip ? {} : { data: { mcp_servers: [] } }),
}));
it("separates endpoint routing, CA and domains from enrollment and polling", () => {
	const settings = renderToStaticMarkup(<ConfigView />);
	const network = renderToStaticMarkup(<ConfigView network />);
	for (const id of ["tokens", "edge-poll_interval_seconds", "edge-allow-pending", "edge-mcp-enforcement"]) {
		expect(settings).toContain('data-testid="' + id + '"');
		expect(network).not.toContain('data-testid="' + id + '"');
	}
	for (const id of ["ca", "routing", "edge-domains", "edge-interception", "edge-pin_failure_ttl_seconds"]) {
		expect(network).toContain('data-testid="' + id + '"');
		expect(settings).not.toContain('data-testid="' + id + '"');
	}
});
it("pins the app and MCP routes while preserving the old catalog link", () => {
	const apps = renderToStaticMarkup(<InventoryView catalog="app" />);
	const mcp = renderToStaticMarkup(<InventoryView catalog="mcp" />);
	expect(apps).toContain("<h1>Edge · Applications</h1>");
	expect(mcp).toContain("<h1>Edge · MCP Servers</h1>");
	expect(apps + mcp).not.toContain("edge-catalog-");
	const legacy = renderToStaticMarkup(<InventoryView />);
	expect(legacy).toContain("<h1>Edge · MCP Servers</h1>");
	expect(legacy).toContain("edge-catalog-app");
});
