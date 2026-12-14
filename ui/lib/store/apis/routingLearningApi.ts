/**
 * Router learning and routing outcomes: /api/routing/learning and /api/routing/outcomes.
 */

import type {
	LearningConfig,
	LearningListResponse,
	LearningResetResponse,
	LearningSubject,
	RoutingOutcome,
	RoutingOutcomeRequest,
	RoutingOutcomeResponse,
} from "@/lib/types/routingLearning";
import { baseApi } from "./baseApi";

const subjectUrl = (subject: string) => `/routing/learning/${encodeURIComponent(subject)}`;

export const routingLearningApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getRoutingLearning: builder.query<LearningListResponse, void>({
			query: () => ({ url: "/routing/learning", method: "GET" }),
			providesTags: ["RoutingLearning"],
		}),
		getRoutingLearningSubject: builder.query<LearningSubject, string>({
			query: (subject) => ({ url: subjectUrl(subject), method: "GET" }),
			providesTags: (_result, _error, subject) => [{ type: "RoutingLearning", id: subject }],
		}),
		// Changes the rule's or router's learning block; the rule or router changes with it.
		updateRoutingLearning: builder.mutation<LearningSubject, { subject: string; data: Partial<LearningConfig> }>({
			query: ({ subject, data }) => ({ url: subjectUrl(subject), method: "PUT", body: data }),
			invalidatesTags: ["RoutingLearning", "RoutingRules", "ModelRouters"],
		}),
		// Forgets every count of the subject; the outcomes stay recorded.
		resetRoutingLearning: builder.mutation<LearningResetResponse, string>({
			query: (subject) => ({ url: subjectUrl(subject), method: "DELETE" }),
			invalidatesTags: ["RoutingLearning"],
		}),
		// A log without an outcome answers 404, which reads as null.
		getRoutingOutcome: builder.query<RoutingOutcome | null, string>({
			queryFn: async (logId, _queryApi, _extraOptions, baseQuery) => {
				const result = await baseQuery(`/routing/outcomes/${encodeURIComponent(logId)}`);
				if (result.error) {
					if ((result.error as { status?: unknown }).status === 404) return { data: null };
					return { error: result.error };
				}
				return { data: (result.data as { outcome: RoutingOutcome }).outcome };
			},
			providesTags: (_result, _error, logId) => [{ type: "RoutingOutcomes", id: logId }],
		}),
		recordRoutingOutcome: builder.mutation<RoutingOutcomeResponse, RoutingOutcomeRequest>({
			query: (body) => ({ url: "/routing/outcomes", method: "POST", body }),
			invalidatesTags: (_result, _error, body) => [{ type: "RoutingOutcomes", id: body.log_id }, "RoutingLearning"],
		}),
	}),
});

export const {
	useGetRoutingLearningQuery,
	useGetRoutingLearningSubjectQuery,
	useUpdateRoutingLearningMutation,
	useResetRoutingLearningMutation,
	useGetRoutingOutcomeQuery,
	useRecordRoutingOutcomeMutation,
} = routingLearningApi;
