import { expect, test } from "bun:test";
import { TextConfigSchema, TranscriptSchema } from "./text.ts";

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

test("a cea608 rendition keeps its channel apart from its display label", () => {
	const config = {
		format: "cea608",
		role: "caption",
		label: "English",
		channel: "CC3",
		container: { kind: "legacy" as const },
	};
	expect(TextConfigSchema.parse(config)).toEqual(config);
	expect(TextConfigSchema.parse({ ...config, channel: "SERVICE12" }).channel).toBe("SERVICE12");
	expect(TextConfigSchema.parse({ ...config, channel: undefined }).channel).toBeUndefined();
});
