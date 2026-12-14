import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { RbacOperation, RbacResource } from "@enterprise/lib";
import { useNavItems } from "./navItems";

let mode = "builder";
const grants = new Set<string>();
vi.mock("@/lib/store", () => ({
	useGetCoreConfigQuery: () => ({ data: { client_config: { deployment_mode: mode } } }),
}));
vi.mock("@enterprise/lib", async (importOriginal) => ({
	...(await importOriginal<typeof import("@enterprise/lib")>()),
	useRbac: (resource: string, op: string) => grants.has(resource + "." + op),
}));

function Navigation() {
	const items = useNavItems().filter((i) => i.hasAccess && ["permissions", "guardrails", "sandboxes", "edge-control"].includes(i.id));
	return (
		<>
			{items.map((item) => (
				<section key={item.id} id={item.id}>
					{item.subItems
						?.filter((i) => i.hasAccess)
						.map((i) => (
							<a key={i.id} href={i.url}>
								{i.title}
							</a>
						))}
				</section>
			))}
		</>
	);
}

it("keeps permissions and guardrails separate in builder mode and gates approvals and decisions", () => {
	grants.clear();
	const nav = () => renderToStaticMarkup(<Navigation />);
	expect(nav()).toBe("");
	grants.add(RbacResource.GuardrailsConfig + "." + RbacOperation.View);
	const basic = nav();
	expect(basic).toContain('<section id="permissions"><a href="/workspace/permissions">');
	expect(basic).toContain('<section id="guardrails"><a href="/workspace/guardrails">');
	expect(basic).not.toMatch(/approvals|decisions|findings|sandboxes/);
	grants.add(RbacResource.GuardrailsConfig + "." + RbacOperation.Update);
	expect(nav()).toContain("/workspace/permissions/approvals");
	expect(nav()).not.toContain("/workspace/permissions/decisions");
	grants.add(RbacResource.Logs + "." + RbacOperation.View);
	const full = nav();
	expect(full).toContain("/workspace/permissions/decisions");
	expect(full).toContain("/workspace/guardrails/findings");
	expect(full).not.toContain("/workspace/guardrails/approvals");
});

it.each(["builder", "enterprise"])("shows separate Edge and Sandbox controls in %s", (deployment) => {
	mode = deployment;
	grants.clear();
	const nav = () => renderToStaticMarkup(<Navigation />);
	for (const resource of [RbacResource.GuardrailsConfig, RbacResource.Inventory, RbacResource.Sandboxes])
		grants.add(resource + "." + RbacOperation.View);
	const limited = nav();
	expect(limited).toContain("/workspace/edge-control/applications");
	expect(limited).toContain("/workspace/edge-control/mcp-servers");
	expect(limited).not.toMatch(/edge-control\/(devices|network|config|inventory|approvals)/);
	for (const resource of [RbacResource.Devices, RbacResource.EdgeConfig]) grants.add(resource + "." + RbacOperation.View);
	const full = nav();
	expect([...full.matchAll(/<section id="([^"]+)"/g)].map((match) => match[1])).toEqual([
		"permissions",
		"guardrails",
		"sandboxes",
		"edge-control",
	]);
	for (const path of ["devices", "applications", "mcp-servers", "network", "config"])
		expect(full).toContain("/workspace/edge-control/" + path);
	for (const path of ["templates", "runtimes", "network", "settings"]) expect(full).toContain("/workspace/sandboxes/" + path);
});
