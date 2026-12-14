import { baseApi } from "./baseApi";

// The built-in Ngila provider's key. Ngila-Judge (ngila/ngila-judge) answers
// the gateway's routing and guardrails by default, so the provider is always
// configured; only its key may be missing.
export interface NgilaKeyStatus {
	provider: string;
	model: string;
	model_name: string;
	ready: boolean;
	// env: env.NGILA_API_KEY is set; pasted: a key saved here; none: no key yet.
	key_source: "env" | "pasted" | "none";
	console_url: string;
}

export const ngilaApi = baseApi.injectEndpoints({
	overrideExisting: false,
	endpoints: (builder) => ({
		getNgilaKey: builder.query<NgilaKeyStatus, void>({
			query: () => ({ url: "/providers/ngila/api-key", method: "GET" }),
			providesTags: ["Providers"],
		}),
		setNgilaKey: builder.mutation<NgilaKeyStatus, { value: string }>({
			query: (body) => ({ url: "/providers/ngila/api-key", method: "PUT", body }),
			invalidatesTags: ["Providers", "ProviderKeys", "Signals"],
		}),
	}),
});

export const { useGetNgilaKeyQuery, useSetNgilaKeyMutation } = ngilaApi;
