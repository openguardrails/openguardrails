import type { RoutingInputConfig } from "@/lib/types/config";

/** Separates a strip block's start and end marker on one editor line. */
export const STRIP_BLOCK_SEPARATOR = " | ";

/** Server bounds (ogr_signals::routing_input). */
export const ROUTING_INPUT_MAX_SKIP_PATTERNS = 32;
export const ROUTING_INPUT_MAX_STRIP_BLOCKS = 32;

/** The editor's text for `routing_input`: skip patterns and strip blocks, one per line. */
export interface RoutingInputText {
	skip: string;
	blocks: string;
}

const lines = (text: string) =>
	text
		.split("\n")
		.map((line) => line.trim())
		.filter(Boolean);

export function routingInputToText(config: RoutingInputConfig | undefined): RoutingInputText {
	return {
		skip: (config?.skip_user_messages_matching ?? []).join("\n"),
		blocks: (config?.strip_blocks ?? []).map((block) => `${block.start}${STRIP_BLOCK_SEPARATOR}${block.end}`).join("\n"),
	};
}

export type RoutingInputError = { key: "blockFormat"; line: number } | { key: "tooMany"; max: number };

/**
 * Parses the editor's text. Empty lists are sent as `[]` (not omitted), since
 * a missing or null field leaves the stored value in place.
 */
export function textToRoutingInput(text: RoutingInputText): { config: Required<RoutingInputConfig>; error?: RoutingInputError } {
	const skip = lines(text.skip);
	const blocks: { start: string; end: string }[] = [];
	const blockLines = lines(text.blocks);
	for (const [index, line] of blockLines.entries()) {
		const at = line.indexOf(STRIP_BLOCK_SEPARATOR.trim());
		const start = at < 0 ? "" : line.slice(0, at).trim();
		const end = at < 0 ? "" : line.slice(at + 1).trim();
		if (!start || !end) {
			return { config: { skip_user_messages_matching: skip, strip_blocks: blocks }, error: { key: "blockFormat", line: index + 1 } };
		}
		blocks.push({ start, end });
	}
	const config = { skip_user_messages_matching: skip, strip_blocks: blocks };
	if (skip.length > ROUTING_INPUT_MAX_SKIP_PATTERNS) return { config, error: { key: "tooMany", max: ROUTING_INPUT_MAX_SKIP_PATTERNS } };
	if (blocks.length > ROUTING_INPUT_MAX_STRIP_BLOCKS) return { config, error: { key: "tooMany", max: ROUTING_INPUT_MAX_STRIP_BLOCKS } };
	return { config };
}

/** Whether two routing_input values select the same text. */
export function sameRoutingInput(a: RoutingInputConfig | undefined, b: RoutingInputConfig | undefined): boolean {
	const norm = (c: RoutingInputConfig | undefined) =>
		JSON.stringify([c?.skip_user_messages_matching ?? [], (c?.strip_blocks ?? []).map((block) => [block.start, block.end])]);
	return norm(a) === norm(b);
}
