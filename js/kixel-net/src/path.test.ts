import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { check, checkPrefix, covers, hidden, intersect, invalid, minimal, parts } from "./path.ts";

const segment = fc.constantFrom("a", "b", "ab", "\\/", "a\\\\");
const path = fc.array(segment, { maxLength: 4 }).map((segments) => segments.join("/"));
const paths = fc.array(path, { maxLength: 5 });

test("paths have one spelling", () => {
	for (const good of ["", "a", "a/b", "a\\/b/c", "\\\\", ".x/*", "é", "a\\/", "\\/", "a\\//b"]) {
		expect(invalid(good)).toBeUndefined();
		expect(parts(good).join("/")).toBe(good);
	}
	expect(parts("a\\/b/c")).toEqual(["a\\/b", "c"]);
	for (const bad of [
		"/",
		"/a",
		"a/",
		"a//b",
		"\\a",
		"a\\",
		"\\\\/",
		"\ud800",
		`${"a/".repeat(32)}a`,
		"é".repeat(2049),
	])
		expect(() => check(bad)).toThrow(TypeError);
	expect(() => checkPrefix("a/*")).toThrow(TypeError);
});

test("whole segments cover and hide", () => {
	expect(covers("a", "a/b")).toBe(true);
	expect(covers("a", "ab")).toBe(false);
	expect(covers("", "a")).toBe(true);
	expect(covers("a/b", "a")).toBe(false);
	expect(hidden("a", "a/.b/c")).toBe(true);
	expect(hidden(".a", ".a/b")).toBe(false);
});

test("sets of prefixes keep what they cover", () => {
	void fc.assert(
		fc.property(paths, paths, path, (a, b, at) => {
			const within = (set: readonly string[]) => set.some((prefix) => covers(prefix, at));
			const least = minimal(a);
			expect(within(least)).toBe(within(a));
			expect(least.some((x) => least.some((y) => x !== y && covers(x, y)))).toBe(false);
			expect(within(intersect(a, b))).toBe(within(a) && within(b));
		}),
	);
});
