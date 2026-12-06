import { afterAll, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as Clock from "./index.ts";

const src = import.meta.dir;
const dir = mkdtempSync(join(tmpdir(), "moq-clock-copies-"));
afterAll(() => rmSync(dir, { recursive: true, force: true }));

// A second copy of the package, as a bundle or `node_modules` holding two versions would load it.
function copy(to: string): string {
	mkdirSync(to, { recursive: true });
	for (const file of readdirSync(src)) if (!file.includes(".test")) cpSync(join(src, file), join(to, file));
	return join(to, "index.ts");
}

const Other: typeof Clock = await import(copy(join(dir, "runtime")));

test("the copies are distinct classes", () => {
	expect(Other.Duration).not.toBe(Clock.Duration);
});

test("each copy recognizes the other's values and only them", () => {
	expect(Clock.Duration.is(Other.Duration.millis(1))).toBe(true);
	expect(Other.Duration.is(Clock.Duration.ZERO)).toBe(true);
	expect(Clock.Instant.is(Other.Instant.ZERO)).toBe(true);
	expect(Clock.Wall.is(Other.Wall.UNIX_EPOCH)).toBe(true);

	for (const value of [Other.Instant.ZERO, Other.Wall.UNIX_EPOCH, 5, null, undefined, {}, "1ms"]) {
		expect(Clock.Duration.is(value)).toBe(false);
	}
	// Like a cross-origin window, which throws on reading its own properties.
	const guarded = new Proxy(Object.create(null), {
		get: () => {
			throw new Error("read");
		},
	});
	expect(Clock.Duration.is(guarded)).toBe(false);
	expect(Clock.Instant.is(Other.Duration.ZERO)).toBe(false);
	expect(Clock.Wall.is(Other.Instant.ZERO)).toBe(false);
});

test("values from both copies compare and compute together", () => {
	const mine = Clock.Duration.micros(1_500);
	const theirs = Other.Duration.micros(1_500);
	expect(mine.eq(theirs)).toBe(true);
	expect(theirs.eq(mine)).toBe(true);

	const longer = Other.Duration.millis(2);
	expect(mine.cmp(longer)).toBe(-1);
	expect(longer.cmp(mine)).toBe(1);
	expect(mine.add(longer).asMicros()).toBe(3_500);
	expect(longer.sub(mine).asMicros()).toBe(500);

	const at = Clock.Instant.ZERO.saturatingAdd(theirs);
	expect(at.since(Other.Instant.ZERO).eq(mine)).toBe(true);
	expect(Other.Wall.unixMillis(10).add(mine).asUnixMillis()).toBe(11.5);
	expect(Clock.Wall.unixMillis(10).cmp(Other.Wall.unixMillis(11))).toBe(-1);
});

test("test matchers still compare values", () => {
	expect(Clock.Duration.millis(5)).toEqual(Clock.Duration.millis(5));
	expect(Clock.Duration.millis(5)).not.toEqual(Clock.Duration.millis(6));
	expect(Clock.Wall.unixMillis(5)).not.toEqual(Clock.Wall.unixMillis(6));
});

test("the published declarations of two installed copies accept each other's values", () => {
	const types = join(dir, "types");
	const emit = Bun.spawnSync(
		[
			"bun",
			"x",
			"tsc",
			"-p",
			join(src, "..", "tsconfig.build.json"),
			"--outDir",
			types,
			"--emitDeclarationOnly",
			"--declarationMap",
			"false",
		],
		{ cwd: src },
	);
	expect(emit.stdout.toString() + emit.stderr.toString()).toBe("");

	const project = join(dir, "consumer");
	for (const name of ["clock-a", "clock-b"]) {
		const pkg = join(project, "node_modules", name);
		cpSync(types, pkg, { recursive: true });
		writeFileSync(join(pkg, "package.json"), JSON.stringify({ name, type: "module", types: "./index.d.ts" }));
	}
	writeFileSync(
		join(project, "tsconfig.json"),
		JSON.stringify({
			compilerOptions: { strict: true, noEmit: true, module: "esnext", moduleResolution: "bundler", types: [] },
			files: ["main.ts"],
		}),
	);
	writeFileSync(
		join(project, "main.ts"),
		`import * as A from "clock-a";
import * as B from "clock-b";

export const duration: A.Duration = B.Duration.millis(1);
export const instant: B.Instant = A.Instant.ZERO;
export const wall: A.Wall = B.Wall.UNIX_EPOCH;
export const sum: B.Duration = A.Duration.ZERO.add(B.Duration.ZERO);
export const later: A.Instant = B.Instant.ZERO.saturatingAdd(A.Duration.ZERO);

// @ts-expect-error a number is not a duration
export const number: A.Duration = 5;
// @ts-expect-error nor is a plain object
export const object: A.Duration = {};
// @ts-expect-error nor another clock type
export const other: A.Duration = B.Instant.ZERO;
// @ts-expect-error an instant is not a wall time
export const kind: A.Wall = B.Instant.ZERO;
// @ts-expect-error a wall time is not an instant
export const back: A.Instant = B.Wall.UNIX_EPOCH;
`,
	);
	const check = Bun.spawnSync(["bun", "x", "tsc", "-p", project], { cwd: src });
	expect(check.stdout.toString() + check.stderr.toString()).toBe("");
});
