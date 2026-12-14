// Registers the user picker (and user search) so owner and scope selectors offer users.
import { registerUserPicker, registerUserSearchQuery } from "@/lib/registries/userPicker";
import { UserPicker } from "@enterprise/components/org/entityPicker";
import { useGetUsersQuery } from "@enterprise/lib/store/apis/orgApi";

registerUserPicker(UserPicker);
function useUserSearch(params: { search?: string; limit?: number }, options?: { skip?: boolean }) {
	const r = useGetUsersQuery({ search: params.search || undefined, limit: params.limit ?? 50 }, options);
	return {
		isFetching: r.isFetching,
		data: r.data ? { users: r.data.users.map((u) => ({ id: u.id, label: u.name || u.email })) } : undefined,
	};
}

registerUserSearchQuery(useUserSearch);

export {};
