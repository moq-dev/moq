import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { sideEffectLeaks, specifiers } from "./deps";

describe("specifiers", () => {
	test("finds module references", () => {
		const source = `
			import "@moq/side-effect";
			import { Value } from "@moq/static";
			import type { Type } from "@moq/type";
			import Equals = require("@moq/equals");
			type Query = import("@moq/query").Query;
			export { Other } from "@moq/export";
			const dynamic = import("@moq/dynamic");
			const template = import(\`@moq/template\`);
			const required = require("@moq/require");
		`;

		expect(specifiers(source)).toEqual([
			"@moq/side-effect",
			"@moq/static",
			"@moq/type",
			"@moq/equals",
			"@moq/query",
			"@moq/export",
			"@moq/dynamic",
			"@moq/template",
			"@moq/require",
		]);
	});

	test("reads declaration files", () => {
		const source = `
			import { type Report, Support } from "@moq/static";
			export { type Show } from "@moq/export";
			export default class Banner extends Support {
				protected detect(): Promise<Report>;
			}
			export declare function rows(): import("@moq/query").Rows;
		`;

		expect(specifiers(source)).toEqual(["@moq/static", "@moq/export", "@moq/query"]);
	});

	test("ignores comments and strings", () => {
		const source = `
			// import "@moq/comment";
			/* export { Value } from "@moq/block-comment"; */
			const quoted = 'import("@moq/quoted")';
			const template = \`require("@moq/template")\`;
		`;

		expect(specifiers(source)).toEqual([]);
	});
});

describe("sideEffectLeaks", () => {
	test("flags transitive imports of side-effectful modules from main entry", () => {
		const dir = mkdtempSync(join(tmpdir(), "moq-deps-test-"));
		try {
			mkdirSync(join(dir, "src"), { recursive: true });
			writeFileSync(join(dir, "src/index.ts"), 'export * from "./helper.ts";\n');
			writeFileSync(join(dir, "src/helper.ts"), 'import "./element.ts";\n');
			writeFileSync(join(dir, "src/element.ts"), "export const el = 1;\n");

			const pkg = {
				exports: { ".": "./src/index.ts", "./element": "./src/element.ts" },
				sideEffects: ["./src/element.ts"],
			};
			expect(sideEffectLeaks(dir, pkg)).toEqual(["src/helper.ts -> src/element.ts"]);

			writeFileSync(join(dir, "src/helper.ts"), "export const ok = 1;\n");
			expect(sideEffectLeaks(dir, pkg)).toEqual([]);

			// Type-only edges are erased, so they evaluate nothing.
			writeFileSync(
				join(dir, "src/helper.ts"),
				'import type { el } from "./element.ts";\nexport type { el } from "./element.ts";\nexport type T = typeof el;\n',
			);
			expect(sideEffectLeaks(dir, pkg)).toEqual([]);

			// A directory import resolves to its index file.
			mkdirSync(join(dir, "src/nested"));
			writeFileSync(join(dir, "src/nested/index.ts"), 'import "../element.ts";\n');
			writeFileSync(join(dir, "src/helper.ts"), 'import "./nested";\n');
			expect(sideEffectLeaks(dir, pkg)).toEqual(["src/nested/index.ts -> src/element.ts"]);

			// The main entry may not be side-effectful itself.
			expect(sideEffectLeaks(dir, { ...pkg, exports: { ".": "./src/element.ts" } })).toEqual([
				". -> src/element.ts",
			]);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	/** A package whose main entry imports `./src/helper.ts`, with `helper` as its source. */
	function leaks(helper: string, sideEffects = ["./src/element.ts"]): string[] {
		const dir = mkdtempSync(join(tmpdir(), "moq-deps-test-"));
		try {
			mkdirSync(join(dir, "src"));
			writeFileSync(join(dir, "src/index.ts"), 'export * from "./helper.ts";\n');
			writeFileSync(join(dir, "src/helper.ts"), helper);
			writeFileSync(join(dir, "src/element.ts"), "export type T = 1;\nexport const el = 1;\n");
			writeFileSync(join(dir, "src/data.json"), "{}\n");
			const exports = { ".": "./src/index.ts", "./element": "./src/element.ts" };
			return sideEffectLeaks(dir, { name: "@moq/test", exports, sideEffects });
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	}

	test("skips declarations whose every specifier is type-only", () => {
		expect(leaks('export { type T } from "./element.ts";\nimport { type T as U } from "./element.ts";\n')).toEqual(
			[],
		);
		expect(leaks('export { type T, el } from "./element.ts";\n')).toEqual(["src/helper.ts -> src/element.ts"]);
	});

	test("resolves a .js specifier to its TypeScript source", () => {
		expect(leaks('import "./element.js";\n')).toEqual(["src/helper.ts -> src/element.ts"]);
	});

	test("reports relative imports it cannot resolve", () => {
		expect(leaks('import "./missing.ts";\n')).toEqual(["src/helper.ts imports unresolved ./missing.ts"]);
	});

	test("does not follow lazy dynamic imports or non-script files", () => {
		expect(leaks('export const load = () => import("./element.ts");\nimport "./data.json";\n')).toEqual([]);
		expect(leaks('if (globalThis.window) void import("./element.ts");\n')).toEqual([
			"src/helper.ts -> src/element.ts",
		]);
	});

	test("follows imports of the package's own subpaths by name", () => {
		expect(leaks('import "@moq/test/element";\n')).toEqual(["src/helper.ts -> src/element.ts"]);
		expect(leaks('import "@moq/test/gone";\n')).toEqual(["src/helper.ts imports unresolved @moq/test/gone"]);
	});

	test("follows evaluating queries and checks listed non-script files", () => {
		expect(leaks('import "./element.ts?v=1";\n')).toEqual(["src/helper.ts -> src/element.ts"]);
		expect(leaks('import "./data.json";\n', ["./src/data.json"])).toEqual(["src/helper.ts -> src/data.json"]);
	});

	test("rejects sideEffects entries naming missing files", () => {
		expect(leaks("export const ok = 1;\n", ["./src/gone.ts"])).toEqual([
			"sideEffects entry ./src/gone.ts names a missing file",
		]);
	});

	test("rejects glob sideEffects entries", () => {
		expect(leaks("export const ok = 1;\n", ["./src/*.ts"])).toEqual([
			"sideEffects entry ./src/*.ts is a glob; list each file",
		]);
	});
});
