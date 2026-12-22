import { expect, test } from "bun:test";
import { parse } from "./xml.ts";

const LIMITS = { elements: 16, depth: 8, attributes: 8 };

test("normalizes literal attribute whitespace but keeps whitespace a character reference makes", () => {
	const root = parse(`<a v="x\ty&#10;z&#9;"/>`, LIMITS);
	expect(root.attributes.get("v")).toBe("x y\nz\t");
});
