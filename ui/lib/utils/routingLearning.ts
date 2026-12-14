import type { LearningArm, LearningFeedbackTrace, LearningMode, LearningTrace } from "@/lib/types/routingLearning";
import { LEARNING_MODES } from "@/lib/types/routingLearning";

/** Default `learning.min_samples`: enforce keeps the base route until a subject has this many. */
export const DEFAULT_MIN_SAMPLES = 10;

function readObject(raw: unknown): Record<string, unknown> | null {
	let value = raw;
	if (typeof value === "string") {
		try {
			value = JSON.parse(value);
		} catch {
			return null;
		}
	}
	if (!value || typeof value !== "object" || Array.isArray(value)) return null;
	return value as Record<string, unknown>;
}

/** Reads log.metadata.ogr_learning (an object or its JSON text), null when absent. */
export function parseLearningTrace(metadata: Record<string, unknown> | undefined | null): LearningTrace | null {
	const trace = readObject(metadata?.ogr_learning);
	return trace ? (trace as LearningTrace) : null;
}

/** Reads log.metadata.ogr_learning_feedback (an object or its JSON text), null when absent. */
export function parseLearningFeedback(metadata: Record<string, unknown> | undefined | null): LearningFeedbackTrace | null {
	const feedback = readObject(metadata?.ogr_learning_feedback);
	return feedback ? (feedback as LearningFeedbackTrace) : null;
}

/**
 * Whether an outcome may be recorded against a log: a learning rule or router decided it,
 * or a routing rule or model router routed it (the server answers 422 when neither learns).
 */
export function canRecordOutcome(log: {
	metadata?: Record<string, unknown> | null;
	routing_rule_id?: string;
	routing_rule?: { id: string } | null;
	model_router_id?: string;
}): boolean {
	return parseLearningTrace(log.metadata) !== null || !!log.routing_rule_id || !!log.routing_rule?.id || !!log.model_router_id;
}

export function isLearningMode(value: unknown): value is LearningMode {
	return typeof value === "string" && (LEARNING_MODES as readonly string[]).includes(value);
}

/** Candidates first, then by posterior mean (best first), then by route. */
export function sortArms(arms: readonly LearningArm[]): LearningArm[] {
	return [...arms].sort((a, b) => {
		const ca = a.candidate === false ? 1 : 0;
		const cb = b.candidate === false ? 1 : 0;
		if (ca !== cb) return ca - cb;
		if (b.posterior_mean !== a.posterior_mean) return b.posterior_mean - a.posterior_mean;
		return a.route.localeCompare(b.route);
	});
}

/** Counts are fractional once the half-life forgets them; show at most two decimals. */
export function formatCount(value: number | undefined | null): string {
	if (value == null || !Number.isFinite(value)) return "0";
	return Number.isInteger(value) ? String(value) : value.toFixed(2).replace(/\.?0+$/, "");
}

/** A posterior mean or score in [0, 1] as a percentage. */
export function formatMean(value: number | undefined | null): string {
	if (value == null || !Number.isFinite(value)) return "-";
	return `${(value * 100).toFixed(1)}%`;
}
