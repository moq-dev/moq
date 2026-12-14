import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

const clock = resolve("js/clock");
const dist = join(clock, "dist");
const manifest = JSON.parse(readFileSync(join(dist, "package.json"), "utf8"));
const scratch = resolve(".tmp");
mkdirSync(scratch, { recursive: true });
const project = mkdtempSync(join(scratch, "clock-copies-"));

try {
	for (const name of ["clock-a", "clock-b"]) {
		const pkg = join(project, "node_modules", name);
		cpSync(dist, pkg, { recursive: true });
		// Distinct package IDs keep TypeScript from unifying the two installations.
		writeFileSync(join(pkg, "package.json"), JSON.stringify({ ...manifest, name }));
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
	const check = Bun.spawnSync(["bun", "x", "tsc", "-p", project], {
		cwd: clock,
		stdout: "inherit",
		stderr: "inherit",
	});
	if (!check.success) throw new Error("The published clock declarations failed the two-copy check");
} finally {
	rmSync(project, { recursive: true, force: true });
}
