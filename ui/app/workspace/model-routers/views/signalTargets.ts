import type { Signal } from "@/lib/types/signals";
import type { TargetGroup, TierTargetFormData } from "./tierTargetsEditor";

/**
 * The target row groups of a router with the "signal" classifier: one per
 * choice key of its signal, in the signal's order, then any key a saved target
 * still names that the signal no longer offers (described by `staleLabel`), so
 * opening the router never drops a saved target.
 */
export function signalTargetGroups(signal: Signal | undefined, saved: TierTargetFormData[], staleLabel: string): TargetGroup[] {
	const choices = signal?.question.type === "choice" ? (signal.question.choices ?? []) : [];
	const groups: TargetGroup[] = choices.map((choice) => ({
		value: choice.key,
		label: choice.key,
		description: choice.description,
		testKey: `key-${choice.key}`,
	}));
	const known = new Set(groups.map((group) => group.value));
	for (const target of saved) {
		if (!target.tier || known.has(target.tier)) continue;
		known.add(target.tier);
		groups.push({ value: target.tier, label: target.tier, description: staleLabel, testKey: `key-${target.tier}` });
	}
	return groups;
}
