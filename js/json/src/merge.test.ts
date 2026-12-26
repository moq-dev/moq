import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { Merged } from "./merge.ts";
import { isObject, type Obj, set } from "./object.ts";

const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value));

// RFC 7396's own algorithm, copying instead of editing in place.
function reference(target: unknown, patch: unknown): unknown {
	if (!isObject(patch)) return patch;
	const result: Obj = isObject(target) ? { ...target } : {};
	for (const [key, value] of Object.entries(patch)) {
		if (value === null) delete result[key];
		else set(result, key, reference(Object.hasOwn(result, key) ? result[key] : undefined, value));
	}
	return result;
}

const key = fc.oneof(
	fc.constantFrom("a", "b", "c", "", "__proto__", "constructor", "\0", '"\\\n', "雪", "😀", "1"),
	fc.string({ maxLength: 8, unit: "grapheme" }),
);
const leaf = fc.oneof(
	fc.constant(null),
	fc.boolean(),
	fc.double({ noNaN: true, noDefaultInfinity: true }),
	fc.string({ maxLength: 16, unit: "grapheme" }),
	fc.constantFrom("雪\0", '"\\\n\u0001', "😀"),
);
const value: fc.Arbitrary<unknown> = fc.letrec((tie) => ({
	value: fc.oneof(
		{ maxDepth: 4, depthSize: "small", withCrossShrink: true },
		leaf,
		fc.array(tie("value"), { maxLength: 4 }),
		fc.dictionary(key, tie("value"), { maxKeys: 4 }),
	),
})).value;
const object = fc.dictionary(key, value, { maxKeys: 6 });
const patches = fc.array(fc.oneof({ arbitrary: object, weight: 8 }, { arbitrary: value, weight: 1 }), {
	minLength: 1,
	maxLength: 24,
});

test("the size stays exact, and the merge agrees with RFC 7396, across patches", async () => {
	await fc.assert(
		fc.property(value, patches, (initial, patches) => {
			// Parsed, as a frame is, so nothing is shared and every value is one JSON holds.
			let expected: unknown = JSON.parse(JSON.stringify(initial));
			const merged = new Merged(JSON.parse(JSON.stringify(initial)));
			expect(merged.size).toBe(encode(expected).byteLength);
			for (const patch of patches) {
				const text = JSON.stringify(patch);
				expected = reference(expected, JSON.parse(text));
				merged.merge(JSON.parse(text));
				expect(JSON.stringify(merged.value)).toBe(JSON.stringify(expected));
				expect(merged.size).toBe(encode(expected).byteLength);
			}
		}),
		{ seed: 0x6d6f71, numRuns: 500 },
	);
});
