import "@/lib/i18n";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import type { Overview } from "@/lib/store/apis/sandboxesApi";
import { SandboxPage } from "./sandboxPage";

const template = { name: "alpine", image: "pinned", cpus: 2, memory_mib: 512 };
let data: Overview;
let edit: boolean;
vi.mock("@enterprise/lib", async (importOriginal) => ({
	...(await importOriginal<typeof import("@enterprise/lib")>()),
	useRbac: () => edit,
}));
vi.mock("@/lib/store/apis/sandboxesApi", () => {
	const mutation = () => [vi.fn(), {}];
	return {
		useGetSandboxOverviewQuery: () => ({ currentData: data }),
		useCreateSandboxMutation: mutation,
		useDestroySandboxMutation: mutation,
		useSaveSandboxTemplateMutation: mutation,
		useDeleteSandboxTemplateMutation: mutation,
		useSaveSandboxLimitsMutation: mutation,
		useCheckSandboxRuntimeMutation: mutation,
	};
});
beforeEach(() => {
	edit = true;
	data = {
		instances: [],
		templates: [template],
		settings: { max_instances: 4, idle_minutes: 0, lifetime_minutes: 60 },
		network: "offline",
		auto_allow: false,
		host_mounts: false,
		authenticated: true,
		owner: "mine",
		runtimes: [{ kind: "local", enabled: true }],
	};
});
const render = (page: Parameters<typeof SandboxPage>[0]["page"]) => renderToStaticMarkup(<SandboxPage page={page} />);
it("requires both a login and the appropriate grant", () => {
	expect(render("instances")).toContain("Create instance");
	expect(render("templates")).toContain("New template");
	expect(render("settings")).toContain("Save");
	edit = false;
	expect(render("instances")).not.toContain("Create instance");
	expect(render("templates")).not.toContain("New template");
	expect(render("settings")).not.toContain("Save");
	edit = true;
	data.authenticated = false;
	expect(render("instances")).toContain("/workspace/config/security");
	expect(render("instances")).not.toContain("Create instance");
	expect(render("templates")).not.toContain("New template");
});
it("never offers a console on another owner's VM", () => {
	data.instances = [
		{ id: "test-1", owner: "<admin>", template, runtime: "local", created: 1, expires: 60, last_activity: 1, status: "ready" },
	];
	expect(render("instances")).toContain("&lt;admin&gt;");
	expect(render("instances")).not.toContain("Console");
	data.instances[0].owner = "mine";
	expect(render("instances")).toContain("Console");
});
it("shows the configured isolation and available backends without implying an exemption", () => {
	expect(render("network")).toContain("--no-net");
	expect(render("network")).not.toContain("Kata");
	data.runtimes[0].enabled = false;
	expect(render("instances")).toContain("/workspace/sandboxes/runtimes");
	expect(render("instances")).not.toContain("Create instance");
	data.runtimes.push({ kind: "kata", enabled: true });
	expect(render("runtimes")).toContain("OGR_SANDBOX_KUBE_CONTEXT");
	expect(render("network")).toContain("dedicated namespace");
});
