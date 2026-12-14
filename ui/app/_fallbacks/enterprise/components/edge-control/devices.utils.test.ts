import { EdgeDevice } from "@/lib/types/edge";
import { describe, expect, it } from "vitest";
import { enrollCommand, filterDevices, managedConfig, MANAGED_CONFIG_PATHS, NO_FILTERS } from "./devices.utils";

const device = (id: string, over: Partial<EdgeDevice>): EdgeDevice => ({
	id,
	hostname: id,
	platform: "linux",
	arch: "x86_64",
	agent_version: "1",
	created_at: "",
	last_seen_at: "",
	owner: null,
	os_version: "",
	hardware_id: "",
	apps: [],
	mcp_servers: [],
	...over,
});

describe("filterDevices", () => {
	const a = device("a", { platform: "macos", owner: "Neha", apps: [{ key: "cursor", version: "1", status: "denied" }] });
	const b = device("b", {
		hardware_id: "HW-9",
		mcp_servers: [{ key: "npx:fs", name: "fs", app: "codex-cli", transport: "stdio", tools: [], status: "pending" }],
	});
	const ids = (f: Partial<typeof NO_FILTERS>, q = "") => filterDevices([a, b], { ...NO_FILTERS, ...f }, q).map((d) => d.id);

	it("matches any value in a section and all sections", () => {
		expect(ids({})).toEqual(["a", "b"]);
		expect(ids({ os: ["macos", "linux"] })).toEqual(["a", "b"]);
		expect(ids({ os: ["macos"], mcp: ["npx:fs"] })).toEqual([]);
		expect(ids({ appStatus: ["denied"] })).toEqual(["a"]);
		expect(ids({ mcpStatus: ["pending"] })).toEqual(["b"]);
	});

	it("searches hostname, owner and hardware id", () => {
		expect(ids({}, "neha")).toEqual(["a"]);
		expect(ids({}, "hw-9")).toEqual(["b"]);
	});
});

describe("enrollment instructions", () => {
	it("gives a command and a managed config with the gateway and token", () => {
		expect(enrollCommand("https://gw", "tok")).toBe("sudo ogr-edge enroll --gateway https://gw --token tok");
		expect(JSON.parse(managedConfig("https://gw", "tok"))).toEqual({ base_url: "https://gw", enrollment_token: "tok" });
	});
	it("names the paths the agent reads", () => {
		expect(MANAGED_CONFIG_PATHS.map((p) => p.path)).toContain("/etc/openguardrails-edge/config.json");
	});
});
