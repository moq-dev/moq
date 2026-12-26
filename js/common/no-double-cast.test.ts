import { afterEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { check, doubleCasts } from "./no-double-cast.ts";

const directories: string[] = [];
afterEach(() => {
	for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
});

const CAST = "export const fake = {} as unknown as string;\n";

/** A checkout holding these files, with `allow` as its list. */
function checkout(files: Record<string, string>, allow: string[] = []): string {
	const root = mkdtempSync(join(tmpdir(), "moq-double-cast-"));
	directories.push(root);
	const all: Record<string, string> = {
		"biome.jsonc": '{ "files": { "includes": ["**", "!!**/target", "!fixtures/data"] } } // comment\n',
		".gitignore": "dist\n",
		"js/common/no-double-cast.allow": ["# Why.", ...allow, ""].join("\n"),
		...files,
	};
	for (const [path, body] of Object.entries(all)) {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), body);
	}
	expect(Bun.spawnSync(["git", "init", "--quiet"], { cwd: root }).success).toBe(true);
	return root;
}

test("a double cast is found however it is written", () => {
	for (const source of [
		"f(x as unknown as T);",
		"f((x as unknown) as T);",
		"f(x as /* any shape */ unknown as T);",
		"f(`\u0024{x as unknown as T}`);",
		"class A { @field() b = x as unknown as T; }",
	]) {
		expect(doubleCasts("a.ts", source)).toEqual([1]);
	}
	expect(doubleCasts("a.ts", "f(\n\tx as\n\t\tunknown as\n\t\tT,\n);\nf(y as unknown as T);")).toEqual([2, 6]);
	expect(doubleCasts("a.tsx", "const a = <p>{x as unknown as T}</p>;")).toEqual([1]);
	expect(doubleCasts("a.mts", "const a = <T>(x: T) => x as unknown as string;")).toEqual([1]);
});

test("a single cast, a comment, or a string is not a double cast", () => {
	for (const source of [
		"f(x as unknown);",
		"f(x as T);",
		"// x as unknown as T",
		"f(x); /* x as unknown as T */",
		"/**\n * x as unknown as T\n */",
		'f("x as unknown as T");',
	]) {
		expect(doubleCasts("a.ts", source)).toEqual([]);
	}
});

test("a Vue file is checked in its script and its template", () => {
	const source = `<!-- x as unknown as T -->
<script setup lang="ts">
// x as unknown as T
const a = x as unknown as T;
</script>
<template><p>{{ a as unknown as T }}</p></template>
`;
	expect(doubleCasts("a.vue", source)).toEqual([4, 6]);
});

test("every script Biome covers is checked, tracked or not", () => {
	const root = checkout({
		"bench/a.ts": CAST,
		"js/net/bench/b.mjs": CAST,
		"top.tsx": CAST,
		"dist/ignored.ts": CAST,
		"rs/target/built.ts": CAST,
		"fixtures/data/c.ts": CAST,
		"notes.md": CAST,
	});
	symlinkSync("missing.ts", join(root, "link.ts"));
	const errors = check(root).sort();
	expect(errors.map((error) => error.split(" ")[0])).toEqual([
		"bench/a.ts:1:",
		"js/net/bench/b.mjs:1:",
		"top.tsx:1:",
	]);
	expect(errors[0]).toContain("Build a typed fake");
});

test("the list exempts a file only while it double-casts", () => {
	const allow = ["a.ts", "b.ts"];
	expect(check(checkout({ "a.ts": CAST, "b.ts": CAST }, allow))).toEqual([]);
	expect(check(checkout({ "a.ts": CAST, "b.ts": "// x as unknown as T\n" }, allow))).toEqual([
		"js/common/no-double-cast.allow: b.ts no longer double-casts; remove its line",
	]);
	expect(check(checkout({ "a.ts": CAST }, allow))).toEqual([
		"js/common/no-double-cast.allow: b.ts is not a script Biome covers; remove its line",
	]);
});

test("the list stays sorted, naming each file once", () => {
	const files = { "a.ts": CAST, "b.ts": CAST };
	for (const allow of [
		["b.ts", "a.ts"],
		["a.ts", "a.ts", "b.ts"],
	]) {
		expect(check(checkout(files, allow))).toEqual([
			"js/common/no-double-cast.allow: sort the paths and list each once",
		]);
	}
});
