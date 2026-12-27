import { afterEach, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { check } from "./no-polling-interval.ts";

const ALLOW = "js/common/no-polling-interval.allow";
const directories: string[] = [];

afterEach(() => {
	for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
});

function checkout(files: Record<string, string>, allow: string[] = []): string {
	const root = mkdtempSync(join(tmpdir(), "moq-lint-"));
	directories.push(root);
	expect(Bun.spawnSync(["git", "init", "--quiet"], { cwd: root }).success).toBe(true);
	copyFileSync(join(import.meta.dir, "../../biome.jsonc"), join(root, "biome.jsonc"));
	for (const [path, body] of Object.entries({
		".gitignore": "dist\n",
		[ALLOW]: ["# Reviewed", ...allow, ""].join("\n"),
		...files,
	})) {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), body);
	}
	return root;
}

test("only interval calls in non-test library code need review", () => {
	const root = checkout({
		"js/watch/src/ui/view.ts": [
			"// interval()",
			"/* effect.interval() */",
			'const example = "interval()";',
			"function interval() {}",
			"const delay = refresh.interval;",
			"interval /* wait */ (delay);",
			"effect.interval(refresh, delay);",
			"parent?.interval(() => tick(), delay);",
			'parent["interval"](tick, delay);',
		].join("\n"),
		"js/clock/src/host.ts": "interval();",
		"js/signals/src/index.ts": "clock.interval();",
		"js/watch/src/ui/view.test.ts": "interval();",
		"js/watch/bench/view.ts": "interval();",
		"demo/web/src/main.ts": "interval();",
	});
	const errors = check(root);
	expect(errors.map((error) => error.split(":").slice(0, 2).join(":"))).toEqual([
		"js/watch/src/ui/view.ts:6",
		"js/watch/src/ui/view.ts:7",
		"js/watch/src/ui/view.ts:8",
		"js/watch/src/ui/view.ts:9",
	]);
	expect(errors[0]).toContain("MoQ");
	expect(errors[0]).toContain("AGENTS.md");
	expect(errors[0]).toContain(ALLOW);
});

test("reviewed reporting intervals stay exempt only until the last call is gone", () => {
	const report = "js/publish/src/broadcast.ts";
	const echo = "js/watch/src/echo.ts";
	const files = { [report]: "effect.interval(report, period);", [echo]: "interval(write, period);" };
	expect(check(checkout(files, [report, echo]))).toEqual([]);
	expect(check(checkout({ ...files, [report]: "// interval();" }, [report, echo]))).toEqual([
		`${ALLOW}: ${report} no longer calls interval; remove its line`,
	]);
	expect(check(checkout({ [echo]: files[echo] }, [report, echo]))).toEqual([
		`${ALLOW}: ${report} is outside the check; remove its line`,
	]);
	for (const allow of [
		[echo, report],
		[report, echo, echo],
	]) {
		expect(check(checkout(files, allow))).toEqual([`${ALLOW}: sort the paths and list each once`]);
	}
});

test("transport libraries are subject to the interval check too", () => {
	const root = checkout({
		"js/net/src/session.ts": "interval();",
		"js/qmux/src/widget.vue": "<script setup>\neffect.interval();\n</script>",
	});
	expect(
		check(root)
			.map((error) => error.split(" ")[0])
			.sort(),
	).toEqual(["js/net/src/session.ts:1:", "js/qmux/src/widget.vue:2:"]);
});

test("Biome blocks version comparisons outside the transports and leaves reporting alone", () => {
	const comparison = 'if (version === "moq-lite-07") run();';
	const path = "js/watch/src/video/player.ts";
	const root = checkout({
		[path]: [
			comparison,
			"if ('moq-transport-23' !== version) run();",
			'if (version == ("moq-lite-06" as const)) run();',
			"if (`moq-transport-22` != version) run();",
			"switch (version) {",
			'case "moq-lite-07": break;',
			"case 'moq-transport-23': break;",
			"}",
			'switch ("moq-lite-07") { case version: break; }',
			'if (name === "prefix-moq-lite-07") run();',
			'if (name === "moq-other-07") run();',
			'if (label === report("moq-lite-07")) run();',
			'report("moq-transport-23", version);',
			`// ${comparison}`,
			"Bun.sleep(10);",
		].join("\n"),
		"js/net/src/lite/version.ts": comparison,
		"js/qmux/src/session.ts": comparison,
		"js/watch/src/video/player.test.ts": comparison,
		"js/watch/bench/player.ts": comparison,
	});
	for (const file of new Bun.Glob("*.grit").scanSync(import.meta.dir)) {
		copyFileSync(join(import.meta.dir, file), join(root, "js/common", file));
	}
	const cli = Bun.resolveSync("@biomejs/biome/bin/biome", import.meta.dir);
	const result = Bun.spawnSync(["node", cli, "lint", "--reporter=json", "js"], { cwd: root });
	expect(result.exitCode).toBe(1);
	type Diagnostic = { category: string; message: string; location: { path: string; start: { line: number } } };
	const { diagnostics }: { diagnostics: Diagnostic[] } = JSON.parse(result.stdout.toString());
	const plugins = diagnostics.filter((d) => d.category === "plugin");
	expect(
		plugins.filter((d) => d.message.includes("@moq/net")).map((d) => [d.location.path, d.location.start.line]),
	).toEqual([1, 2, 3, 4, 6, 7, 9].map((line) => [path, line]));
	// The same source still gets the existing clock plugin.
	expect(plugins.some((d) => d.message.includes("@moq/clock"))).toBe(true);
});
