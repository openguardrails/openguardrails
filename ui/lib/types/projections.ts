/**
 * Projections: scores and partitions computed from signals (and other
 * projections) that routing rules read as `projections.<name>` and
 * `projections.<band>`. Mirrors /api/routing/projections.
 */

export type ProjectionType = "score" | "partition";
export const PROJECTION_TYPES: readonly ProjectionType[] = ["score", "partition"] as const;

export type ProjectionMethod = "threshold_bands" | "multi_emit";
export const PROJECTION_METHODS: readonly ProjectionMethod[] = ["threshold_bands", "multi_emit"] as const;

export type ProjectionSemantics = "exclusive" | "softmax";
export const PROJECTION_SEMANTICS: readonly ProjectionSemantics[] = ["exclusive", "softmax"] as const;

export type ProjectionValueSource = "binary" | "probability" | "raw";

/** One score input: exactly one of signal, cel or projection. */
export interface ProjectionInput {
	signal?: string;
	/** signal inputs only: the choice the input reads. */
	label?: string;
	cel?: string;
	projection?: string;
	value?: ProjectionValueSource;
	weight?: number;
	match?: number;
	miss?: number;
}

export interface ProjectionBand {
	name: string;
	gt?: number;
	gte?: number;
	lt?: number;
	lte?: number;
}

export interface ProjectionMember {
	name?: string;
	signal: string;
	label?: string;
}

export interface Projection {
	name: string;
	description?: string;
	type: ProjectionType;
	// score
	inputs?: ProjectionInput[];
	bands?: ProjectionBand[];
	method?: ProjectionMethod;
	slope?: number;
	// partition
	members?: Array<string | ProjectionMember>;
	semantics?: ProjectionSemantics;
	temperature?: number;
	default?: string;
	enabled?: boolean;
	/** Set on imported projections, e.g. "vllm-sr:<name>@<hash>". */
	origin?: string;
	/** Read-only: every CEL name the projection publishes. */
	cel?: string[];
	created_at?: string;
	updated_at?: string;
}

export interface ProjectionListResponse {
	projections: Projection[];
	count: number;
}

export const DEFAULT_PROJECTION_SLOPE = 12;
