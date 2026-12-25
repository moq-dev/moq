// Cache publishes the Smoke pins and Cache warm the dev shells, each only when its inputs change.
import { expect, test } from "bun:test";
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

type Job = { needs?: unknown; strategy?: { matrix: { runner: string[] } } };

const read = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const cache = await read("cache");
const warm = await read("cache-warm");

test("a push to main builds the runtime closures Smoke pins", () => {
	expect(Object.keys(cache.jobs)).toEqual(["runtime"]);
	expect(cache.on.workflow_dispatch).toBeDefined();
	const job = cache.jobs.runtime as Job & { concurrency: unknown; "runs-on": string };
	// biome-ignore lint/suspicious/noTemplateCurlyInString: a GitHub Actions expression.
	expect(job["runs-on"]).toBe("${{ matrix.runner }}");
	expect(job.strategy).toEqual({
		"fail-fast": false,
		matrix: { runner: ["ubuntu-24.04", "ubuntu-24.04-arm"] },
	});
	expect(job.concurrency).toEqual({
		// biome-ignore lint/suspicious/noTemplateCurlyInString: a GitHub Actions expression.
		group: "cache-runtime-${{ matrix.runner }}-${{ github.ref }}",
		"cancel-in-progress": false,
	});
});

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

test("the dev shells warm only for their inputs, one pending run per runner", () => {
	expect(Object.keys(warm.jobs)).toEqual(["warm"]);
	const job = warm.jobs.warm as Job & { concurrency: unknown };
	// Active runs finish (a cold macOS upload is 60 minutes); only the pending one is replaced.
	expect(job.concurrency).toEqual({
		// biome-ignore lint/suspicious/noTemplateCurlyInString: a GitHub Actions expression.
		group: "cache-warm-${{ matrix.runner }}-${{ github.ref }}",
		"cancel-in-progress": false,
	});
	expect(warm.on.workflow_dispatch).toBeDefined();
	// A changed input outside this list leaves the dev shell stale, so each must exist.
	for (const path of warm.on.push.paths as string[]) {
		expect(existsSync(path.replace(/\/\*\*$/, "")), path).toBe(true);
	}
	expect(warm.on.push.paths).toContain("flake.lock");
	expect(warm.on.push.paths).toContain(".github/workflows/cache-warm.yml");
});

function publish(scriptName: string, system: string) {
	// Give each requested package a separate output link as nix build does.
	const script = `
		nix() {
			case "$1 $2" in
				"eval --impure") echo "$SYSTEM" ;;
				"eval --raw") echo default ;;
				"develop "*) ;;
				"build "*)
					[[ \${@: -2:1} == --out-link ]] || return 1
					local prefix=\${!#} pkg index=
					for pkg in "$@"; do
						[[ $pkg == .#* ]] || continue
						ln -s "$pkg" "$prefix\${index:+-$index}"
						index=$((index + 1))
					done ;;
			esac
		}
		just() {
			if [[ $3 == roots || $3 == refresh ]]; then echo "$3 $6"; fi
			for path in "$@"; do
				if [[ -L $path ]]; then echo "$3 $(readlink "$path")"; fi
			done
		}
		source "sh/gh/$SCRIPT.sh"
	`;

	const result = Bun.spawnSync(["bash", "-c", script], {
		env: {
			PATH: process.env.PATH,
			SCRIPT: scriptName,
			SYSTEM: system,
			GITHUB_SHA: "test",
			NIX_SIGNING_KEY: "test",
			AWS_ACCESS_KEY_ID: "test",
			AWS_SECRET_ACCESS_KEY: "test",
		},
	});
	expect(result.exitCode, result.stderr.toString()).toBe(0);
	return result.stdout.toString().trim().split("\n");
}

test("each Linux runtime publishes and refreshes its own packages and dependencies", () => {
	for (const system of ["x86_64-linux", "aarch64-linux"]) {
		const lines = publish("cache-runtime", system);
		expect(lines).toContain(`roots runtime-${system}`);
		expect(lines).toContain(`refresh runtime-${system}`);
		for (const action of ["push", "roots"]) {
			for (const pkg of ["moq-relay", "moq", "moq-boy", "moq-shaper"]) {
				expect(lines).toContain(`${action} .#${pkg}`);
				expect(lines).toContain(`${action} .#${pkg}.deps`);
			}
		}
	}
});

test("the Linux benchmark runner is published and kept live with the dev shells", () => {
	for (const system of ["x86_64-linux", "aarch64-linux", "aarch64-darwin"]) {
		const lines = publish("cache", system);
		expect(lines).toContain(`refresh dev-${system}`);
		for (const action of ["push", "roots"]) {
			expect(lines).toContain(`${action} .#moq-libav`);
			expect(lines.includes(`${action} .#swole`), system).toBe(system.endsWith("-linux"));
		}
	}
});

test("Smoke pins the newest successful x86 upload even when ARM fails", () => {
	const dir = mkdtempSync(`${tmpdir()}/cache-rev-`);
	try {
		writeFileSync(
			`${dir}/gh`,
			`#!/usr/bin/env bash
set -euo pipefail
case "$2" in
	*/workflows/cache.yml/runs?"branch=main&event=push&"*page=1)
		echo '{"workflow_runs":[{"id":3,"head_sha":"new"},{"id":2,"head_sha":"pin"},{"id":1,"head_sha":"old"}]}' ;;
	*/runs/3/jobs) echo '{"jobs":[{"name":"Runtime (ubuntu-24.04-arm)","conclusion":"success"}]}' ;;
	*/runs/2/jobs) echo '{"jobs":[{"name":"Runtime (ubuntu-24.04)","conclusion":"success"},{"name":"Runtime (ubuntu-24.04-arm)","conclusion":"failure"}]}' ;;
	*) exit 1 ;;
esac | jq -r "$4"
`,
		);
		chmodSync(`${dir}/gh`, 0o755);
		const result = Bun.spawnSync(["just", "gh", "cache-rev"], { env: { PATH: `${dir}:${process.env.PATH}` } });
		expect(result.exitCode, result.stderr.toString()).toBe(0);
		expect(result.stdout.toString()).toBe("pin\n");
	} finally {
		rmSync(dir, { recursive: true });
	}
});
