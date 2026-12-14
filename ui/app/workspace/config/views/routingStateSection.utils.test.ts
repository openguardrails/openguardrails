import { describe, expect, it } from "vitest";
import {
	ROUTING_STATE_DEFAULTS,
	routingStateFromConfig,
	routingStateToConfig,
	sameRoutingState,
	validateRoutingState,
} from "./routingStateSection.utils";

describe("routing state settings", () => {
	it("defaults to everything off with the server's numbers", () => {
		const f = routingStateFromConfig(undefined);
		expect(f.responsesEnabled).toBe(false);
		expect(f.sessionEnabled).toBe(false);
		expect(f.admissionEnabled).toBe(false);
		expect(f.responsesTtlDays).toBe(ROUTING_STATE_DEFAULTS.responsesTtlDays);
		expect(f.switchMargin).toBe(0.05);
		expect(f.stayBias).toBe(0.1);
		expect(f.admissionMargin).toBe(0.3);
	});

	it("round-trips the client config, retention in days", () => {
		const cc = {
			responses_store: { enabled: true, ttl_seconds: 7 * 86_400 },
			session_routing: { enabled: true, switch_margin: 0.2, stay_bias: 0, idle_timeout_seconds: 60 },
			context_admission: { enabled: true, margin: 0.1 },
		};
		const f = routingStateFromConfig(cc);
		expect(f.responsesTtlDays).toBe(7);
		expect(routingStateToConfig(f)).toEqual(cc);
		expect(sameRoutingState(f, routingStateFromConfig(cc))).toBe(true);
		expect(sameRoutingState(f, { ...f, stayBias: 0.3 })).toBe(false);
	});

	it("keeps sub-day retention at one day", () => {
		expect(routingStateFromConfig({ responses_store: { ttl_seconds: 3600 } }).responsesTtlDays).toBe(1);
	});

	it("validates like the server", () => {
		const ok = routingStateFromConfig(undefined);
		expect(validateRoutingState(ok)).toBeNull();
		expect(validateRoutingState({ ...ok, responsesTtlDays: 0 })).toEqual({ field: "responsesTtlDays", key: "ttlRange" });
		expect(validateRoutingState({ ...ok, responsesTtlDays: 400 })?.key).toBe("ttlRange");
		expect(validateRoutingState({ ...ok, switchMargin: 1.5 })).toEqual({ field: "switchMargin", key: "fractionRange" });
		expect(validateRoutingState({ ...ok, admissionMargin: Number.NaN })?.field).toBe("admissionMargin");
		expect(validateRoutingState({ ...ok, idleTimeoutSeconds: 90_000 })?.key).toBe("idleRange");
	});
});
