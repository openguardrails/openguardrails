import type { UserAccessProfile } from "@enterprise/lib/types/accessProfile";

/** A team or business unit membership: manual, or synced from the identity provider. */
export interface Membership {
	id: string;
	name: string;
	source: string;
	synced: boolean;
}

export interface UserRoleRef {
	id: string;
	name: string;
	description?: string;
	is_system_role: boolean;
	dac?: string;
}

export interface User {
	id: string;
	name: string;
	email: string;
	role_id?: string | null;
	role?: UserRoleRef | null;
	source?: string;
	active?: boolean;
	is_service_account?: boolean;
	has_password?: boolean;
	is_local_admin?: boolean;
	profile?: Record<string, unknown>;
	config?: Record<string, unknown>;
	claims?: Record<string, unknown>;
	access_profile?: Pick<UserAccessProfile, "id" | "name"> & { access_profile_id?: string; source?: string };
	access_profiles?: Array<{ id: string; access_profile_id: string; name: string; source: string; is_active: boolean }>;
	teams?: Membership[];
	business_units?: Membership[];
	virtual_key_count?: number;
	created_by?: string | null;
	last_login_at?: string | null;
	created_at: string;
	updated_at: string;
}

export interface GetUsersResponse {
	users: User[];
	count: number;
	total_count: number;
	total: number;
	page: number;
	limit: number;
	offset: number;
	total_pages: number;
	has_more: boolean;
}
