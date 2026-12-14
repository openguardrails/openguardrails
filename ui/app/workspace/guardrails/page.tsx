import { SystemOneOnboardingCard } from "@/components/systemOneOnboardingCard";
import PoliciesView from "./views/policiesView";

export default function GuardrailsPage() {
	return (
		<div className="mx-auto w-full max-w-7xl">
			<SystemOneOnboardingCard className="mb-4" />
			<PoliciesView />
		</div>
	);
}
