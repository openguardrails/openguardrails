/**
 * Router learning: routing rules and model routers that learn which candidate
 * route serves best from outcomes (Beta posteriors, Thompson sampling).
 * Mirrors /api/routing/learning and /api/routing/outcomes.
 */

export type LearningMode = "off" | "observe" | "enforce";
export const LEARNING_MODES: readonly LearningMode[] = ["off", "observe", "enforce"] as const;

/** A rule's or router's `learning` block. */
export interface LearningConfig {
	mode: LearningMode;
	min_samples?: number;
	prior_weight?: number;
	half_life_hours?: number;
	cost_weight?: number;
	auto_outcomes?: boolean;
	ask_feedback?: boolean;
}

/** One candidate route's counts (forgotten by the half-life) and posterior. */
export interface LearningArm {
	route: string;
	/** Whether the route is still one of the subject's candidates. */
	candidate?: boolean;
	successes: number;
	failures: number;
	samples: number;
	posterior_mean: number;
	updated_at?: string | null;
}

export type LearningSubjectKind = "rule" | "router";

/** A learning subject: `rule:<id>` or `router:<id>`. */
export interface LearningSubject {
	subject: string;
	kind: LearningSubjectKind;
	id: string;
	name: string;
	learning: LearningConfig;
	samples: number;
	warm: boolean;
	arms: LearningArm[];
	outcomes?: RoutingOutcome[];
}

export interface LearningListResponse {
	/** Whether a rule or router is learning (observe or enforce) right now. */
	live: boolean;
	count: number;
	subjects: LearningSubject[];
}

export interface LearningResetResponse {
	message: string;
	subject: string;
	arms: number;
}

export type OutcomeLabel = "success" | "failure";

/** One request's outcome (one per log id). */
export interface RoutingOutcome {
	log_id: string;
	subject: string;
	route: string;
	/** 1 success, 0 failure, or a score in [0, 1]. */
	value: number;
	outcome?: string;
	reason?: string | null;
	/** api, user_feedback or turn_relation. */
	source: string;
	/** Whether it moved the counts (the route was a candidate). */
	counted: boolean;
	created_at?: string;
}

export interface RoutingOutcomeRequest {
	log_id: string;
	outcome?: OutcomeLabel;
	score?: number;
	reason?: string;
	route?: string;
}

export interface RoutingOutcomeResponse {
	outcome: RoutingOutcome;
	duplicate: boolean;
}

/** One candidate's score in a learning decision. */
export interface LearningTraceScore {
	score?: number;
	posterior_mean?: number;
	predicted_quality?: number;
	cost_penalty?: number;
	samples?: number;
}

/** log.metadata.ogr_learning: what learning decided for a request. */
export interface LearningTrace {
	subject?: string;
	name?: string;
	mode?: string;
	auto_outcomes?: boolean;
	candidates?: string[];
	base?: string | null;
	proposal?: string | null;
	chosen?: string | null;
	/** observe, keep_base or switch. */
	action?: string;
	reason?: string;
	sampled?: boolean;
	samples?: number;
	scores?: Record<string, LearningTraceScore>;
}

/** log.metadata.ogr_learning_feedback: an automatic outcome this request gave an earlier one. */
export interface LearningFeedbackTrace {
	log_id?: string;
	subject?: string;
	route?: string;
	value?: number;
	source?: string;
	reason?: string;
}
