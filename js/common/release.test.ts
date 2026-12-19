import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { preflight } from "./release.ts";
import type { Fixture } from "./release-fixture.ts";

const release = join(import.meta.dir, "release.ts");
const preload = join(import.meta.dir, "release-fixture.ts");

// Run the real release entrypoint with isolated command substitutes: no registry
// credentials, builds, or publishing escape the fixture.
function run(
	options: Fixture & {
		nested?: boolean;
		dryRun?: boolean;
		sibling?: { name: string; version: string; private?: boolean; scripts?: { release: string } };
	},
) {
	const cwd = mkdtempSync(join(tmpdir(), "moq-release-"));
	try {
		const bin = join(cwd, "bin");
		mkdirSync(bin);
		if (options.sibling) {
			mkdirSync(join(cwd, "sibling"));
			writeFileSync(
				join(cwd, "sibling", "package.json"),
				JSON.stringify({ scripts: { release: "unused" }, ...options.sibling }),
			);
		}
		writeFileSync(
			join(cwd, "package.json"),
			JSON.stringify({
				name: "@moq/fixture",
				version: "1.0.0",
				scripts: { release: "unused" },
				workspaces: options.sibling ? ["sibling"] : undefined,
				dependencies: { "@moq/source-only": "workspace:^" },
			}),
		);
		let packageDir = cwd;
		if (options.nested) {
			packageDir = join(cwd, "packages", "fixture");
			mkdirSync(packageDir, { recursive: true });
			const manifest = JSON.parse(readFileSync(join(cwd, "package.json"), "utf8"));
			delete manifest.workspaces;
			writeFileSync(join(packageDir, "package.json"), JSON.stringify(manifest));
		}
		writeFileSync(join(packageDir, "fixture.json"), JSON.stringify(options));
		mkdirSync(join(packageDir, "dist"));
		writeFileSync(join(packageDir, "dist/package.json"), JSON.stringify(options.manifest));
		const result = Bun.spawnSync(
			[process.execPath, "--preload", preload, release, ...(options.dryRun ? ["--dry-run"] : [])],
			{
				cwd: packageDir,
				env: {
					PATH: bin,
					HOME: cwd,
					MOQ_PUBLISH: JSON.stringify(options.published ? {} : { "@moq/fixture@1.0.0": "fixture.tgz" }),
					DRY_RUN: String(options.dryRun ?? false),
				},
				stdout: "pipe",
				stderr: "pipe",
			},
		);
		const calls: string[][] = JSON.parse(readFileSync(join(packageDir, "calls.json"), "utf8"));
		return { code: result.exitCode, output: result.stdout.toString() + result.stderr.toString(), calls };
	} finally {
		rmSync(cwd, { recursive: true, force: true });
	}
}

test("dry-run accepts an unpublished workspace dependency without publishing", () => {
	const result = run({
		dryRun: true,
		sibling: { name: "@moq/net", version: "999.0.0" },
		manifest: { dependencies: { "@moq/net": "^999.0.0" } },
	});
	expect(result.code).toBe(0);
	expect(result.output).toContain("waited 0s");
	expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
});

test("refuses all missing dependencies and peers before publishing", () => {
	const result = run({
		manifest: {
			dependencies: { "@moq/net": "^999.0.0", external: "1" },
			peerDependencies: { "@moq/signals": "^998.0.0" },
		},
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("@moq/net@^999.0.0");
	expect(result.output).toContain("@moq/signals@^998.0.0");
	expect(result.calls.some(([tool, cmd]) => tool === "npm" && cmd === "publish")).toBe(false);
});

test("checks built ranges, both constraints on a shared dependency, and not external packages", () => {
	const result = run({
		manifest: {
			dependencies: { "@moq/net": "^1.0.0", external: "1" },
			peerDependencies: { "@moq/net": "^2.0.0" },
		},
		replies: { "@moq/net@^1.0.0": { output: "1.2.0" } },
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("@moq/net@^2.0.0");
	const views = result.calls.filter(([tool, cmd]) => tool === "npm" && cmd === "view").map((c) => c[2]);
	expect(views.slice(0, 2)).toEqual(["@moq/net@^1.0.0", "@moq/net@^2.0.0"]);
	// Only the missing range is rechecked.
	expect(new Set(views.slice(2))).toEqual(new Set(["@moq/net@^2.0.0"]));
});

test("an empty successful registry response does not establish a matching version", () => {
	const result = run({
		manifest: { dependencies: { "@moq/net": "^9" } },
		replies: { "@moq/net@^9": {} },
	});
	expect(result.code).not.toBe(0);
});

test("registry errors prevent publishing and preserve the diagnostic", () => {
	const result = run({
		manifest: { dependencies: { "@moq/net": "^1" } },
		replies: {
			"@moq/net@^1": { error: "ECONNRESET registry unavailable" },
		},
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("ECONNRESET");
	expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
});

test("matching dependencies publish, deduplicating identical dependency and peer ranges", () => {
	const result = run({
		manifest: { dependencies: { "@moq/net": "^1" }, peerDependencies: { "@moq/net": "^1" } },
		replies: {
			"@moq/net@^1": { output: "1.1.0\n1.2.0" },
		},
	});
	expect(result.code).toBe(0);
	expect(result.calls.filter((c) => c[1] === "view" && c[2] === "@moq/net@^1")).toHaveLength(1);
	expect(result.calls.at(-1)).toEqual(["npm", "publish", "fixture.tgz", "--access", "public"]);
});

test("a local sibling cannot satisfy the registry check for a real publish", () => {
	const result = run({
		sibling: { name: "@moq/net", version: "999.0.0" },
		manifest: { dependencies: { "@moq/net": "^999.0.0" } },
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("@moq/net@^999.0.0");
	expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
});

test("packages without internal dependencies need no registry check", () => {
	const result = run({ dryRun: true, manifest: {} });
	expect(result.code).toBe(0);
	expect(result.calls).toEqual([]);
});

test("an already-published version skips publishing", () => {
	const result = run({ published: true, manifest: { dependencies: { "@moq/net": "^999" } } });
	expect(result.code).toBe(0);
	expect(result.calls).toEqual([]);
});

for (const sibling of [undefined, { name: "@moq/net", version: "999.0.0" }]) {
	test(`dry-run rejects an unresolved non-sibling (sibling=${Boolean(sibling)})`, () => {
		const result = run({
			dryRun: true,
			sibling,
			manifest: { dependencies: { "@moq/ghost": "^999", ...(sibling ? { "@moq/net": "^999" } : {}) } },
		});
		expect(result.code).not.toBe(0);
		expect(result.output).toContain("@moq/ghost@^999");
		expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
	});
}
for (const sibling of [
	{ name: "@moq/net", version: "1.0.0" },
	{ name: "@moq/net", version: "999.0.0", private: true },
	{ name: "@moq/net", version: "999.0.0", scripts: undefined },
]) {
	test(`dry-run rejects a sibling that cannot supply the range: ${JSON.stringify(sibling)}`, () => {
		const result = run({ dryRun: true, sibling, manifest: { peerDependencies: { "@moq/net": "^999" } } });
		expect(result.code).not.toBe(0);
		expect(result.output).toContain("@moq/net@^999");
		expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
	});
}

test("dry-run cannot hide a registry failure behind a local sibling", () => {
	const result = run({
		dryRun: true,
		sibling: { name: "@moq/net", version: "1.0.0" },
		manifest: { dependencies: { "@moq/net": "^1" } },
		replies: { "@moq/net@^1": { error: "ECONNRESET registry unavailable" } },
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("ECONNRESET");
	expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
});

test("dry-run finds releasable siblings from a nested package directory", () => {
	const result = run({
		dryRun: true,
		nested: true,
		sibling: { name: "@moq/net", version: "2.0.0" },
		manifest: { dependencies: { "@moq/net": "^2" } },
	});
	expect(result.code).toBe(0);
	expect(result.output).toContain("waited 0s");
});

test("a registry version can satisfy a range even when the local sibling cannot", () => {
	const result = run({
		dryRun: true,
		sibling: { name: "@moq/net", version: "1.0.0" },
		manifest: { dependencies: { "@moq/net": "^2" } },
		replies: { "@moq/net@^2": { output: "2.0.0" } },
	});
	expect(result.code).toBe(0);
	expect(result.output).toContain("waited 0s");
});

test("a sibling still propagating through the registry CDN is awaited, then published", () => {
	const result = run({
		manifest: { dependencies: { "@moq/net": "^1" } },
		replies: { "@moq/net@^1": { output: "1.0.0", misses: 3 } },
	});
	expect(result.code).toBe(0);
	expect(result.output).toContain("waited 30s");
	expect(result.calls.filter((c) => c[1] === "view" && c[2] === "@moq/net@^1")).toHaveLength(4);
	expect(result.calls.at(-1)).toEqual(["npm", "publish", "fixture.tgz", "--access", "public"]);
});

test("a sibling the registry never serves fails after 420 s without publishing", () => {
	const result = run({
		manifest: { dependencies: { "@moq/net": "^1" } },
		replies: { "@moq/net@^1": { output: "1.0.0", misses: 99 } },
	});
	expect(result.code).not.toBe(0);
	expect(result.output).toContain("@moq/net@^1");
	expect(result.output).toContain("waited 420s");
	expect(result.calls.some((c) => c[1] === "publish")).toBe(false);
});

test("a dry run never waits for the registry", () => {
	const result = run({
		dryRun: true,
		manifest: { dependencies: { "@moq/net": "^999" } },
		sibling: { name: "@moq/net", version: "999.0.0" },
	});
	expect(result.code).toBe(0);
	expect(result.output).toContain("waited 0s");
});

const candidates = ["clock", "net", "watch"].map((pkg) => ({
	name: `@moq/${pkg}`,
	version: "1.0.1",
	tarball: `${pkg}.tgz`,
	integrity: `sha512-${pkg}`,
	exports: ["."],
}));
const previous = new Map([
	["@moq/clock", "1.0.0"],
	["@moq/net", "1.0.1"],
]);

test("a partial retry verifies selected versions and skips rebuilt unchanged dependents", () => {
	for (const retry of [false, true]) {
		const views: string[] = [];
		const plan = preflight(candidates, previous, false, (spec) => {
			views.push(spec);
			if (spec === "@moq/net@1.0.1") return "unchanged version with rebuilt sibling range";
			if (retry && spec === "@moq/clock@1.0.1") return "sha512-clock";
			return undefined;
		});
		expect(views).toEqual(["@moq/clock@1.0.1", "@moq/net@1.0.1", "@moq/watch@1.0.1"]);
		expect(plan).toEqual({ ...(!retry && { "@moq/clock@1.0.1": "clock.tgz" }), "@moq/watch@1.0.1": "watch.tgz" });
	}
});

test("a later push recovers unchanged versions missed by a canceled release", () => {
	const unchanged = new Map(candidates.map(({ name, version }) => [name, version]));
	const plan = preflight(candidates, unchanged, false, (spec) =>
		spec === "@moq/net@1.0.1" ? undefined : "sha512-previous",
	);
	expect(plan).toEqual({ "@moq/net@1.0.1": "net.tgz" });
});

test("an unchanged version still needs a successful registry lookup or explicit E404", () => {
	const unchanged = candidates.slice(1, 2);
	expect(() => preflight(unchanged, previous, false, () => null)).toThrow();
	expect(() =>
		preflight(unchanged, previous, false, () => {
			throw new Error("offline");
		}),
	).toThrow("offline");
});

for (const result of ["sha512-conflict", null, [], new Error("offline")]) {
	test(`a later conflict or failed lookup blocks the entire publish plan: ${JSON.stringify(result)}`, () => {
		expect(() =>
			preflight(candidates, previous, false, (spec) => {
				if (spec === "@moq/clock@1.0.1") return undefined;
				if (spec === "@moq/net@1.0.1") return "sha512-previous";
				if (result instanceof Error) throw result;
				return result;
			}),
		).toThrow();
	});
}

test("main can lag a backport but a real cut cannot downgrade it", () => {
	const base = new Map([["@moq/clock", "1.0.2"]]);
	const older = candidates.slice(0, 1);
	expect(
		preflight(older, base, true, () => {
			throw new Error("unexpected lookup");
		}),
	).toEqual({});
	expect(() => preflight(older, base, false, () => undefined)).toThrow("downgrade");
});
