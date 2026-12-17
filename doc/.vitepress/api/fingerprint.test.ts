import { afterAll, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fingerprints } from "./fingerprint";
import { Sources } from "./sources";

const roots: string[] = [];
afterAll(() => {
	for (const root of roots) rmSync(root, { recursive: true, force: true });
});

/** Write a one-package workspace whose source reaches outside the package, returning its key and a writer. */
function workspace() {
	const root = mkdtempSync(join(tmpdir(), "moq-doc-fingerprint-"));
	roots.push(root);
	const write = (path: string, text: string) => {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), text);
	};
	// The default libs are nearly all of a build's parsing, under load seconds per key, and sit in
	// node_modules, which the key leaves to the lockfile, so they cannot change what these tests check.
	write("tsconfig.json", JSON.stringify({ compilerOptions: { strict: true, noLib: true } }));
	write("pkg/package.json", JSON.stringify({ name: "@test/pkg", exports: { ".": "./src/index.ts" } }));
	write("pkg/tsconfig.json", JSON.stringify({ extends: "../tsconfig.json", include: ["src"] }));
	write("pkg/src/index.ts", 'export * from "./dep";\nexport * from "../../shared";\n');
	write("pkg/src/dep/index.ts", "export const dep = 1;\n");
	write("pkg/README.md", "# pkg\n");
	write("shared.ts", "export const shared = 1;\n");
	const key = (sources?: Sources) =>
		fingerprints({ root, packages: [join(root, "pkg")] }, [], sources).get(realpathSync(join(root, "pkg")));
	return { key, write };
}

test("a checkout elsewhere gets the same key", () => {
	expect(workspace().key()).toBe(workspace().key());
});

test("a file only the program reaches changes the key", () => {
	const edits = {
		"shared.ts": "export const shared = 2;\n",
		"tsconfig.json": JSON.stringify({ compilerOptions: { noLib: true } }),
	};
	for (const [path, text] of Object.entries(edits)) {
		const { key, write } = workspace();
		const before = key();
		write(path, text);
		expect(key()).not.toBe(before);
	}
});

test("a new file where module resolution looks changes the key", () => {
	const { key, write } = workspace();
	const before = key();
	write("pkg/src/dep.ts", "export const dep = 2;\n");
	expect(key()).not.toBe(before);
});

test("a file the reference never reads keeps the key", () => {
	const { key, write } = workspace();
	const before = key();
	write("pkg/README.md", "# changed\n");
	write("pkg/bench/run.ts", "export {};\n");
	expect(key()).toBe(before);
});

test("a key hashes the source text its conversion parsed, even if the file changed since", () => {
	const { key, write } = workspace();
	const sources = new Sources();
	const before = key(sources);
	write("shared.ts", "export const shared = 2;\n");
	// The conversion would reuse the earlier parse, so its model belongs under the earlier key.
	expect(key(sources)).toBe(before);
	expect(key()).not.toBe(before);
});
