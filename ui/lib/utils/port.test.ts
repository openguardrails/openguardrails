import { afterEach, describe, expect, it, vi } from "vitest";
import { getApiBaseUrl, getEndpointUrl, getExampleBaseUrl, getWebSocketUrl } from "./port";

/** Stubs a production `window` at https://abc.com with the injected base path. */
function stubWindow(basePath: string | undefined) {
	vi.stubGlobal("window", {
		__OGR_BASE_PATH__: basePath,
		location: { protocol: "https:", host: "abc.com", port: "", pathname: "/", search: "" },
	});
}

afterEach(() => {
	vi.unstubAllGlobals();
	vi.unstubAllEnvs();
});

describe("port URLs", () => {
	it("stay at the root without a base path", () => {
		stubWindow(undefined);
		expect(getApiBaseUrl()).toBe("/api");
		expect(getWebSocketUrl("/ws")).toBe("wss://abc.com/ws");
		expect(getExampleBaseUrl()).toBe("https://abc.com");
		expect(getEndpointUrl("/api/version")).toBe("/api/version");
	});

	it("carry the base path when one is injected", () => {
		stubWindow("/ogr");
		expect(getApiBaseUrl()).toBe("/ogr/api");
		expect(getWebSocketUrl("/ws")).toBe("wss://abc.com/ogr/ws");
		expect(getExampleBaseUrl()).toBe("https://abc.com/ogr");
		expect(getEndpointUrl("/api/version")).toBe("/ogr/api/version");
	});

	it("uses the browser host through the development proxy", () => {
		vi.stubEnv("NODE_ENV", "development");
		vi.stubEnv("OGR_DEV_PROXY", "true");
		stubWindow(undefined);
		expect(getApiBaseUrl()).toBe("/api");
		expect(getExampleBaseUrl()).toBe("https://abc.com");
		expect(getEndpointUrl("/skills/openguardrails/SKILL.md")).toBe("/skills/openguardrails/SKILL.md");
	});
});
