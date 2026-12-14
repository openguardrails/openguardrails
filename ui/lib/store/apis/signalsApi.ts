/**
 * Signals RTK Query API: /api/routing/signals.
 */

import type { Signal, SignalListResponse, SignalPreset, SignalTestMessage, SignalTestResult } from "@/lib/types/signals";
import { baseApi } from "./baseApi";

export type SignalTestInput = ({ text: string; messages?: never } | { messages: SignalTestMessage[]; text?: never }) & {
	/** A response-stage signal is asked about this answer. */
	answer?: string;
};

export const signalsApi = baseApi.injectEndpoints({
	endpoints: (builder) => ({
		getSignals: builder.query<SignalListResponse, void>({
			query: () => ({ url: "/routing/signals", method: "GET" }),
			providesTags: ["Signals"],
		}),
		getSignal: builder.query<Signal, string>({
			query: (name) => ({ url: `/routing/signals/${encodeURIComponent(name)}`, method: "GET" }),
			transformResponse: (response: { signal: Signal }) => response.signal,
			providesTags: (_result, _error, name) => [{ type: "Signals", id: name }],
		}),
		getSignalPresets: builder.query<SignalPreset[], void>({
			query: () => ({ url: "/routing/signals/presets", method: "GET" }),
			transformResponse: (response: { presets?: SignalPreset[] }) => response.presets ?? [],
		}),
		// Body is a whole signal, or {preset, ...overrides}.
		createSignal: builder.mutation<Signal, Signal | ({ preset: string } & Partial<Signal>)>({
			query: (body) => ({ url: "/routing/signals", method: "POST", body }),
			transformResponse: (response: { signal: Signal }) => response.signal,
			invalidatesTags: ["Signals"],
		}),
		updateSignal: builder.mutation<Signal, { name: string; data: Partial<Omit<Signal, "name">> }>({
			query: ({ name, data }) => ({ url: `/routing/signals/${encodeURIComponent(name)}`, method: "PUT", body: data }),
			transformResponse: (response: { signal: Signal }) => response.signal,
			invalidatesTags: ["Signals"],
		}),
		deleteSignal: builder.mutation<void, string>({
			query: (name) => ({ url: `/routing/signals/${encodeURIComponent(name)}`, method: "DELETE" }),
			invalidatesTags: ["Signals"],
		}),
		// Asks a saved signal's question about the given text or messages.
		testSavedSignal: builder.mutation<SignalTestResult, { name: string } & SignalTestInput>({
			query: ({ name, ...body }) => ({ url: `/routing/signals/${encodeURIComponent(name)}/test`, method: "POST", body }),
		}),
		// Asks an unsaved signal (the editor's draft) about the given text or messages.
		testSignalDraft: builder.mutation<SignalTestResult, { signal: Signal } & SignalTestInput>({
			query: (body) => ({ url: "/routing/signals/test", method: "POST", body }),
		}),
	}),
});

export const {
	useGetSignalsQuery,
	useGetSignalQuery,
	useGetSignalPresetsQuery,
	useCreateSignalMutation,
	useUpdateSignalMutation,
	useDeleteSignalMutation,
	useTestSavedSignalMutation,
	useTestSignalDraftMutation,
} = signalsApi;
