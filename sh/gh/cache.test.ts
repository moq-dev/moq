// Cache runs on a daily schedule and can be dispatched when runtime packages need refreshing.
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

	expect(cache.on).not.toHaveProperty("push");
	expect(cache.on.schedule).toEqual([{ cron: "0 6 * * *" }]);
	expect(cache.on).toHaveProperty("workflow_dispatch");
	for (const path of ["flake.nix", "flake.lock", ...actions, ...machinery]) {
		expect(existsSync(path), path).toBe(true);
	}
});
