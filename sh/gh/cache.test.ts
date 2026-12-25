// A push that misses cache.yml's paths publishes no runtime packages, so derive what they must cover and may skip.
import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { dirname, join } from "node:path";

const cache = Bun.YAML.parse(await Bun.file(".github/workflows/cache.yml").text());

// Every repository path a Nix file names, following the files it imports. An interpolated
// path counts as its directory.
async function nixInputs(file: string, seen = new Set<string>()): Promise<Set<string>> {
	if (seen.has(file)) return seen;
	seen.add(file);
	const source = (await Bun.file(file).text()).replace(/^\s*#.*$/gm, "");
	for (const [literal] of source.matchAll(/(?<![\w./}"-])\.\.?\/[\w./-]+/g)) {
		const path = join(dirname(file), literal).replace(/\/$/, "");
		if (path.endsWith(".nix") && existsSync(path)) await nixInputs(path, seen);
		else seen.add(path);
	}
	return seen;
}

test("Cache runs for every input of the runtime packages", async () => {
	expect(await Bun.file("flake.nix").text()).toContain("overlays.default = import ./nix/overlay.nix;");
	const inputs = await nixInputs("nix/overlay.nix");
	// The walk reached each file that names inputs, and the crates themselves.
	for (const path of ["nix/crates.nix", "nix/target-features.nix", "rs/Cargo.nix", "Cargo.toml", "rs/moq-relay"]) {
		expect([...inputs]).toContain(path);
	}
	const steps = cache.jobs.runtime.steps as { uses?: string }[];
	const actions = steps.flatMap(({ uses }) => (uses?.startsWith("./") ? [uses.slice(2)] : []));
	const machinery = [
		".github/workflows/cache.yml",
		".github/justfile",
		"sh/gh/cache-runtime.sh",
		"infra/nix/justfile",
	];

	const paths = (cache.on.push.paths as string[]).filter((path) => !path.startsWith("!"));
	const covered = (input: string) =>
		paths.some((path) => (path.endsWith("/**") ? `${input}/`.startsWith(path.slice(0, -2)) : input === path));
	const missing = ["flake.nix", "flake.lock", ...inputs, ...actions, ...machinery].filter((input) => !covered(input));
	expect(missing).toEqual([]);
	for (const path of paths) expect(existsSync(path.replace(/\/\*\*$/, "")), path).toBe(true);
});

type Dependencies = Record<string, string | { path?: string; workspace?: boolean }>;
type Tables = { dependencies?: Dependencies; "build-dependencies"?: Dependencies };
type Manifest = Tables & { target?: Record<string, Tables> };

// The directories of the workspace crates the given ones build from, themselves included.
async function crateClosure(dirs: string[], seen = new Set<string>()): Promise<Set<string>> {
	const workspace = Bun.TOML.parse(await Bun.file("Cargo.toml").text()) as {
		workspace: { dependencies: Dependencies };
	};
	for (let dir = dirs.pop(); dir; dir = dirs.pop()) {
		if (seen.has(dir)) continue;
		seen.add(dir);
		const manifest = Bun.TOML.parse(await Bun.file(`${dir}/Cargo.toml`).text()) as Manifest;
		for (const table of [manifest, ...Object.values(manifest.target ?? {})]) {
			for (const [name, dep] of Object.entries({ ...table.dependencies, ...table["build-dependencies"] })) {
				if (typeof dep === "string") continue;
				const shared = dep.workspace ? workspace.workspace.dependencies[name] : undefined;
				if (dep.path) dirs.push(join(dir, dep.path));
				else if (typeof shared === "object" && shared.path) dirs.push(shared.path);
			}
		}
	}
	return seen;
}

test("Cache skips only sources no runtime package compiles", async () => {
	const unreleased = Bun.TOML.parse(await Bun.file("nix/unreleased.toml").text()) as Record<string, string[]>;
	const paths = cache.on.push.paths as string[];
	const skipped = paths.filter((path) => path.startsWith("!")).map((path) => path.slice(1));
	// GitHub applies patterns in order, so an exclusion must follow the include it narrows.
	expect(paths.lastIndexOf("rs/**")).toBeLessThan(paths.findIndex((path) => path.startsWith("!")));

	// nix/crates.nix drops the same sources, and keeps no Markdown.
	const sources = [
		"rs/**/*.md",
		...unreleased.directories.map((name) => `rs/**/${name}/**`),
		...unreleased.files.map((name) => `rs/**/${name}`),
		...unreleased["crate-directories"].map((name) => `rs/*/${name}/**`),
	];
	expect(skipped).toEqual(expect.arrayContaining(sources));

	const crates = skipped.filter((path) => !sources.includes(path)).map((path) => path.replace(/\/\*\*$/, ""));
	for (const dir of crates) expect(existsSync(`${dir}/Cargo.toml`), dir).toBe(true);
	const runtime = await crateClosure(["moq-relay", "moq-cli", "moq-boy", "moq-shaper"].map((name) => `rs/${name}`));
	// The walk followed workspace and target dependencies.
	for (const dir of ["rs/kio/macros", "rs/moq-net", "rs/moq-uring"]) expect([...runtime]).toContain(dir);
	expect(crates.filter((dir) => runtime.has(dir))).toEqual([]);
});
