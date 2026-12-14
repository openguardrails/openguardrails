import type { Budget, RateLimit } from "@/lib/types/governance";

export interface BusinessUnit {
	id: string;
	name: string;
	customer_ids: string[];
	customers?: Array<{ id: string; name: string }>;
	rate_limit_id?: string | null;
	calendar_aligned?: boolean;
	user_count?: number;
	customer_count?: number;
	virtual_key_count?: number;
	budgets?: Budget[];
	rate_limit?: RateLimit;
	access_profile?: { id: string; access_profile_id: string; name: string };
	created_by?: string | null;
	created_at: string;
	updated_at: string;
}

export interface GetBusinessUnitsResponse {
	business_units: BusinessUnit[];
	count: number;
	total_count: number;
	limit: number;
	offset: number;
}
