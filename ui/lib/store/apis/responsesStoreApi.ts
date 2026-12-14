/**
 * The gateway's Responses store (local previous_response_id): /api/responses/store.
 * Its settings live in client_config.responses_store (configApi).
 */

import type { ResponsesStoreStatus } from "@/lib/types/config";
import { baseApi } from "./baseApi";

export const responsesStoreApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getResponsesStore: builder.query<ResponsesStoreStatus, void>({
			query: () => ({ url: "/responses/store", method: "GET" }),
			providesTags: ["ResponsesStore"],
		}),
		// Forgets every stored response: continuing one of them is then 404.
		clearResponsesStore: builder.mutation<{ deleted: number }, void>({
			query: () => ({ url: "/responses/store", method: "DELETE" }),
			invalidatesTags: ["ResponsesStore"],
		}),
	}),
});

export const { useGetResponsesStoreQuery, useClearResponsesStoreMutation } = responsesStoreApi;
