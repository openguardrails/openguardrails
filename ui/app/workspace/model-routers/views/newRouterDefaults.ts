import { type AnalyzerConfig, defaultDecisionTimeout } from "@/lib/types/complexityRouter";
import { splitModelRef } from "@/lib/utils/signals";

/**
 * What the creation wizard starts a new router from: the gateway's defaults,
 * set to the decision classifier asking the gateway's System-1 model, as the
 * gateway itself does for a router created without a classifier. The
 * timeout follows the System-1 provider's default when the defaults leave it
 * unset or at the previous provider's default.
 */
export function newRouterDefaults(config: AnalyzerConfig, systemOneModel: string): AnalyzerConfig {
	const { provider, model } = splitModelRef(systemOneModel);
	if (!provider || !model) return { ...config, classifier: "decision" };
	const previous = config.decision;
	const timeout =
		!previous?.timeout || previous.timeout === defaultDecisionTimeout(previous.provider)
			? defaultDecisionTimeout(provider)
			: previous.timeout;
	return {
		...config,
		classifier: "decision",
		decision: {
			previous_message_count: 1,
			...previous,
			provider,
			model,
			timeout,
		},
	};
}
