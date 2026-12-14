import { describe, expect, test } from "vitest";
import { routingInputToText, sameRoutingInput, textToRoutingInput } from "./routingInput";

describe("routing input editor", () => {
	const config = {
		skip_user_messages_matching: ["^Client context:"],
		strip_blocks: [{ start: "<relevant-memories>", end: "</relevant-memories>" }],
	};

	test("round-trips through the editor text", () => {
		const text = routingInputToText(config);
		expect(text).toEqual({ skip: "^Client context:", blocks: "<relevant-memories> | </relevant-memories>" });
		expect(textToRoutingInput(text)).toEqual({ config });
	});

	test("blank lines are ignored and empty text sends empty lists", () => {
		expect(textToRoutingInput({ skip: "\n  \n", blocks: "" })).toEqual({
			config: { skip_user_messages_matching: [], strip_blocks: [] },
		});
		expect(routingInputToText(undefined)).toEqual({ skip: "", blocks: "" });
	});

	test("a block line needs a start and an end", () => {
		expect(textToRoutingInput({ skip: "", blocks: "<a> | </a>\n<b>" }).error).toEqual({ key: "blockFormat", line: 2 });
		expect(textToRoutingInput({ skip: "", blocks: " | </a>" }).error).toEqual({ key: "blockFormat", line: 1 });
	});

	test("too many patterns are refused", () => {
		const skip = Array.from({ length: 33 }, (_, i) => `^p${i}`).join("\n");
		expect(textToRoutingInput({ skip, blocks: "" }).error).toEqual({ key: "tooMany", max: 32 });
	});

	test("unset and empty select the same text", () => {
		expect(sameRoutingInput(undefined, { skip_user_messages_matching: [], strip_blocks: [] })).toBe(true);
		expect(sameRoutingInput(undefined, config)).toBe(false);
	});
});
