import type { ContextAdmissionConfig, ResponsesStoreConfig, SessionRoutingConfig } from "@/lib/types/config";

/** Server defaults (framework configstore client defaults). */
export const ROUTING_STATE_DEFAULTS = {
	responsesTtlDays: 30,
	switchMargin: 0.05,
	stayBias: 0.1,
	idleTimeoutSeconds: 300,
	admissionMargin: 0.3,
} as const;

const SECONDS_PER_DAY = 86_400;

/** The routing state settings as the form edits them. */
export interface RoutingStateForm {
	responsesEnabled: boolean;
	/** Retention in whole days (the API takes seconds). */
	responsesTtlDays: number;
	sessionEnabled: boolean;
	switchMargin: number;
	stayBias: number;
	idleTimeoutSeconds: number;
	admissionEnabled: boolean;
	admissionMargin: number;
}

export interface RoutingStateConfig {
	responses_store?: ResponsesStoreConfig;
	session_routing?: SessionRoutingConfig;
	context_admission?: ContextAdmissionConfig;
}

export function routingStateFromConfig(cc: RoutingStateConfig | undefined): RoutingStateForm {
	const d = ROUTING_STATE_DEFAULTS;
	const ttl = cc?.responses_store?.ttl_seconds;
	return {
		responsesEnabled: cc?.responses_store?.enabled ?? false,
		responsesTtlDays: ttl ? Math.max(1, Math.round(ttl / SECONDS_PER_DAY)) : d.responsesTtlDays,
		sessionEnabled: cc?.session_routing?.enabled ?? false,
		switchMargin: cc?.session_routing?.switch_margin ?? d.switchMargin,
		stayBias: cc?.session_routing?.stay_bias ?? d.stayBias,
		idleTimeoutSeconds: cc?.session_routing?.idle_timeout_seconds ?? d.idleTimeoutSeconds,
		admissionEnabled: cc?.context_admission?.enabled ?? false,
		admissionMargin: cc?.context_admission?.margin ?? d.admissionMargin,
	};
}

export function routingStateToConfig(f: RoutingStateForm): Required<RoutingStateConfig> {
	return {
		responses_store: { enabled: f.responsesEnabled, ttl_seconds: f.responsesTtlDays * SECONDS_PER_DAY },
		session_routing: {
			enabled: f.sessionEnabled,
			switch_margin: f.switchMargin,
			stay_bias: f.stayBias,
			idle_timeout_seconds: f.idleTimeoutSeconds,
		},
		context_admission: { enabled: f.admissionEnabled, margin: f.admissionMargin },
	};
}

export function sameRoutingState(a: RoutingStateForm, b: RoutingStateForm): boolean {
	return (Object.keys(a) as (keyof RoutingStateForm)[]).every((k) => a[k] === b[k]);
}

/** The first invalid field and the i18n key (under modelSettings.routingState) of its message. */
export type RoutingStateError = { field: keyof RoutingStateForm; key: "ttlRange" | "fractionRange" | "idleRange" };

/** Mirrors the server's checks (PUT /api/config). */
export function validateRoutingState(f: RoutingStateForm): RoutingStateError | null {
	const fraction = (v: number) => Number.isFinite(v) && v >= 0 && v <= 1;
	if (!Number.isInteger(f.responsesTtlDays) || f.responsesTtlDays < 1 || f.responsesTtlDays > 365) {
		return { field: "responsesTtlDays", key: "ttlRange" };
	}
	for (const field of ["switchMargin", "stayBias", "admissionMargin"] as const) {
		if (!fraction(f[field])) return { field, key: "fractionRange" };
	}
	if (!Number.isInteger(f.idleTimeoutSeconds) || f.idleTimeoutSeconds < 0 || f.idleTimeoutSeconds > 86_400) {
		return { field: "idleTimeoutSeconds", key: "idleRange" };
	}
	return null;
}
