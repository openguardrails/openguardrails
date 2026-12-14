import { describe, expect, it } from "vitest";

import { displayedBaseUrl, storedBaseUrl } from "./config";

describe("provider base URLs", () => {
	it("shows the default a provider calls when none is stored", () => {
		expect(displayedBaseUrl("openai", undefined)).toBe("https://api.openai.com");
		expect(displayedBaseUrl("xiangxin", "")).toBe("https://api.xiangxinai.cn");
		expect(displayedBaseUrl("openai", "https://proxy.internal/v1")).toBe("https://proxy.internal/v1");
		expect(displayedBaseUrl("azure", undefined)).toBeUndefined();
	});

	it("stores nothing for the default, so the provider keeps following it", () => {
		expect(storedBaseUrl("ngila", "https://api.ngila.ai")).toBeUndefined();
		expect(storedBaseUrl("ngila", "https://api.ngila.ai/")).toBeUndefined();
		expect(storedBaseUrl("ngila", "  ")).toBeUndefined();
		expect(storedBaseUrl("ngila", "https://ngila.corp.internal")).toBe("https://ngila.corp.internal");
		expect(storedBaseUrl("azure", "https://r.openai.azure.com")).toBe("https://r.openai.azure.com");
	});
});
