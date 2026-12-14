// Registers the probe that tells entity sheets an access profile governs the entity,
// so they hide its own budget and rate-limit fields (the server refuses them).
import { registerEntityGovernanceProbe } from "@/lib/registries/entityGovernance";
import { useRbac, RbacOperation, RbacResource } from "@enterprise/lib/contexts/rbacContext";
import { useGetEntityAccessProfileQuery } from "@enterprise/lib/store/apis/orgApi";

import type { EntityGovernanceKind, EntityGovernanceProbe } from "@/lib/registries/entityGovernance";

function useEntityGovernance(kind: EntityGovernanceKind, entityId: string, enabled: boolean): EntityGovernanceProbe {
	const canView = useRbac(RbacResource.AccessProfiles, RbacOperation.View);
	const skip = !enabled || !entityId || !canView;
	const { data, error, isLoading, refetch } = useGetEntityAccessProfileQuery({ entityType: kind, entityId }, { skip });
	if (skip) return { isLoading: false };
	const status = (error as { status?: number } | undefined)?.status;
	if (status === 404) return { isLoading: false };
	if (error) return { isLoading: false, failed: true, retry: () => void refetch() };
	return { isLoading, governedBy: data?.access_profile?.name };
}

registerEntityGovernanceProbe(useEntityGovernance);

export {};
