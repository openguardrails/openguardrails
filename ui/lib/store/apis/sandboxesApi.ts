import { baseApi } from "./baseApi";

export type Runtime = "local" | "kata";
export type Template = { name: string; image: string; cpus: number; memory_mib: number };
export type Limits = { max_instances: number; lifetime_minutes: number; idle_minutes: number };
export type Instance = {
	id: string;
	owner: string;
	template: Template;
	runtime: Runtime;
	created: number;
	expires: number;
	last_activity: number;
	status: "starting" | "ready" | "busy" | "deleting" | "failed" | "cleanup_failed";
};
export type Overview = {
	instances: Instance[];
	templates: Template[];
	runtimes: { kind: Runtime; enabled: boolean }[];
	settings: Limits;
	authenticated: boolean;
	owner: string | null;
	network: "offline";
	host_mounts: false;
	auto_allow: false;
};
export type CommandResult = { stdout: string; stderr: string; exit_code: number; truncated: boolean };

const root = "/sandboxes";
const tags = ["Sandboxes" as const];
export const sandboxesApi = baseApi.injectEndpoints({
	endpoints: (b) => ({
		getSandboxOverview: b.query<Overview, void>({ query: () => ({ url: root }), providesTags: tags, keepUnusedDataFor: 0 }),
		createSandbox: b.mutation<Instance, { runtime: Runtime; template: string }>({
			query: (body) => ({ url: root, method: "POST", body }),
			invalidatesTags: tags,
		}),
		destroySandbox: b.mutation<void, string>({
			query: (id) => ({ url: root + "/instances/" + encodeURIComponent(id), method: "DELETE" }),
			invalidatesTags: tags,
		}),
		executeSandbox: b.mutation<CommandResult, { id: string; command: string }>({
			query: ({ id, command }) => ({ url: root + "/instances/" + encodeURIComponent(id) + "/exec", method: "POST", body: { command } }),
			invalidatesTags: tags,
		}),
		saveSandboxTemplate: b.mutation<Template, Template>({
			query: (body) => ({ url: root + "/templates/" + encodeURIComponent(body.name), method: "PUT", body }),
			invalidatesTags: tags,
		}),
		deleteSandboxTemplate: b.mutation<void, string>({
			query: (name) => ({ url: root + "/templates/" + encodeURIComponent(name), method: "DELETE" }),
			invalidatesTags: tags,
		}),
		saveSandboxLimits: b.mutation<Limits, Limits>({
			query: (body) => ({ url: root + "/settings", method: "PUT", body }),
			invalidatesTags: tags,
		}),
		checkSandboxRuntime: b.mutation<{ ok: boolean }, Runtime>({
			query: (kind) => ({ url: root + "/runtimes/" + kind + "/check", method: "GET" }),
		}),
	}),
});
export const {
	useGetSandboxOverviewQuery,
	useCreateSandboxMutation,
	useDestroySandboxMutation,
	useExecuteSandboxMutation,
	useSaveSandboxTemplateMutation,
	useDeleteSandboxTemplateMutation,
	useSaveSandboxLimitsMutation,
	useCheckSandboxRuntimeMutation,
} = sandboxesApi;
