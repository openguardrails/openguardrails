import type { User } from "@enterprise/lib/types/user";

export interface GetVirtualKeyUsersResponse {
	users: User[];
}

export { useAttachVirtualKeyUsersMutation, useDetachVirtualKeyUserMutation, useGetVirtualKeyUsersQuery } from "./orgApi";
