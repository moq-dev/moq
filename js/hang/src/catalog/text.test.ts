import { expect, test } from "bun:test";
import { TranscriptSchema } from "./text.ts";

test("entity spans require words on a final revision and may end just past the last word", () => {
	const word = { start: 1, end: 2, text: "cue", speaker: 0 };
	const entity = { label: "example", value: "cue", words: { start: 0, end: 1 } };
	const final = { ...word, id: 0, final: true, words: [word], entities: [entity] };
	expect(TranscriptSchema.parse(final)).toEqual(final);
	for (const revision of [
		{ ...final, words: undefined },
		{ ...final, final: false },
		{ ...final, entities: [{ ...entity, words: { start: 0, end: 0 } }] },
		{ ...final, entities: [{ ...entity, words: { start: 0, end: 2 } }] },
	])
		expect(TranscriptSchema.safeParse(revision).success).toBe(false);
});
