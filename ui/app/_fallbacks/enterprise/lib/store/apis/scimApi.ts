// No auth-type endpoint: return undefined so consumers show the password section.
export const useGetAuthTypeQuery = (
	_args?: undefined,
	_opts?: { skip?: boolean },
): {
	data: { type: string; provider?: string } | undefined;
	isLoading: boolean;
	isError: boolean;
	error: null;
} => ({
	data: undefined,
	isLoading: false,
	isError: false,
	error: null,
});

// No SCIM provider list endpoint (identity sync lives at /api/governance/identity):
// an empty list, so identity-provider-only MCP auth paths stay hidden.
export const useGetSCIMProvidersQuery = (
	_args?: undefined,
	_opts?: { skip?: boolean },
): {
	data: { enabled: boolean }[] | undefined;
	isLoading: boolean;
	isError: boolean;
	error: null;
} => ({
	data: [],
	isLoading: false,
	isError: false,
	error: null,
});
