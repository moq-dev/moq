import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("packaging rechecks the contents of an existing output and changes to locked tools", () => {
	const root = mkdtempSync(join(tmpdir(), "moq-package-"));
	try {
		const cwd = join(root, "js/example");
		mkdirSync(join(cwd, "dist"), { recursive: true });
		writeFileSync(join(root, "bun.lock"), "first");
		writeFileSync(join(root, "LICENSE-APACHE"), "Apache terms");
		writeFileSync(join(root, "LICENSE-MIT"), "MIT terms");
		writeFileSync(join(cwd, "README.md"), "Example");
		writeFileSync(
			join(cwd, "package.json"),
			JSON.stringify({
				name: "@moq/example",
				keywords: ["example"],
				homepage: "https://example.com",
				bugs: "https://example.com/issues",
				license: "Apache-2.0 OR MIT",
				version: "1.0.0",
				type: "module",
				exports: { ".": "./src/index.ts" },
			}),
		);
		writeFileSync(join(cwd, "dist/index.d.ts"), "export declare const n: number;");
		const js = join(cwd, "dist/index.js");
		writeFileSync(js, "export const n = 1;");
		const build = () =>
			Bun.spawnSync([process.execPath, join(import.meta.dir, "package.ts")], {
				cwd,
				env: { ...process.env, GITHUB_ACTIONS: "false" },
			});
		const first = build();
		expect(first.exitCode).toBe(0);
		expect(first.stdout.toString()).toContain("Running publint");
		expect(readFileSync(join(cwd, "dist/LICENSE-APACHE"), "utf8")).toBe("Apache terms");
		expect(readFileSync(join(cwd, "dist/LICENSE-MIT"), "utf8")).toBe("MIT terms");
		const repeat = build();
		expect(repeat.exitCode).toBe(0);
		expect(repeat.stdout.toString()).not.toContain("Running publint");
		rmSync(join(root, "LICENSE-MIT"));
		const missing = build();
		expect(missing.exitCode).not.toBe(0);
		expect(missing.stderr.toString()).toContain("LICENSE-MIT");
		writeFileSync(join(root, "LICENSE-MIT"), "updated terms");
		expect(build().stdout.toString()).toContain("Running publint");
		writeFileSync(join(root, "bun.lock"), "second");
		expect(build().stdout.toString()).toContain("Running publint");
		writeFileSync(js, 'import "@moq/undeclared";');
		expect(build().exitCode).not.toBe(0);
		expect(build().exitCode).not.toBe(0);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});
