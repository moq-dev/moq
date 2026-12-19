import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { settle } from "./propagation.ts";
import { smoke } from "./smoke.ts";

const dryRun = process.argv.includes("--dry-run") || process.env.DRY_RUN !== "false";

type Candidate = { name: string; version: string; tarball: string; integrity: string; exports: string[] };

/** Verify the pinned cut and recover missing versions from earlier failed or canceled runs. */
export function preflight(
	candidates: Candidate[],
	previous: Map<string, string>,
	dryRun: boolean,
	lookup = (spec: string) => view(spec, "dist.integrity"),
) {
	const publish: Record<string, string> = {};
	const selected: string[] = [];
	for (const { name, version, tarball, integrity } of candidates) {
		const old = previous.get(name);
		const order = old === undefined ? 1 : Bun.semver.order(version, old);
		// Backports may put release ahead of main until the pre-cut merge.
		if (order < 0) {
			if (dryRun) continue;
			throw new Error(`Refusing downgrade of ${name} from ${old} to ${version}`);
		}
		const spec = `${name}@${version}`;
		if (order > 0) selected.push(spec);
		const published = lookup(spec);
		if (published === undefined) {
			if (order === 0) console.log(`Recovering unpublished ${spec}`);
			publish[spec] = tarball;
			continue;
		}
		if (typeof published !== "string" || !published) throw new Error(`Missing registry integrity for ${spec}`);
		// Rebuilding unchanged dependents can change their packaged sibling ranges.
		if (order === 0) continue;
		if (published !== integrity)
			throw new Error(`Cannot publish ${spec}: registry integrity ${published} differs from ${integrity}`);
		console.log(`Already published identical ${spec}`);
	}
	console.log("Selected for this cut:", selected);
	return publish;
}

function workspaces(read: (file: string) => string) {
	const paths: string[] = JSON.parse(read("package.json")).workspaces;
	return paths
		.map((path) => {
			if (/[*?[\]{}!]/.test(path)) throw new Error(`Unsupported workspace pattern: ${path}`);
			const pkg = JSON.parse(read(join(path, "package.json"))) as {
				name: string;
				version: string;
				private?: boolean;
				scripts?: { release?: string };
				exports: Record<string, unknown>;
			};
			return { path, pkg };
		})
		.filter(({ pkg }) => !pkg.private && pkg.scripts?.release);
}

function cut(base: string) {
	const baseline = workspaces((file) => execFileSync("git", ["show", `${base}:${file}`], { encoding: "utf8" }));
	const previous = new Map(baseline.map(({ pkg }) => [pkg.name, pkg.version]));
	const packages = workspaces((file) => readFileSync(file, "utf8"));
	const dir = mkdtempSync(join(tmpdir(), "moq-cut-"));
	try {
		// Bun schedules builds and publishes in workspace dependency order.
		execFileSync("bun", [...packages.flatMap(({ pkg }) => ["--filter", pkg.name]), "build"], { stdio: "inherit" });
		const candidates = packages.map(({ path, pkg }) => {
			// Without an explicit path, npm can pack the parent workspace if dist loses its manifest.
			const [pack] = JSON.parse(
				execFileSync("npm", ["pack", resolve(path, "dist"), "--json", "--pack-destination", dir], {
					encoding: "utf8",
				}),
			);
			if (pack.name !== pkg.name || pack.version !== pkg.version || !pack.integrity)
				throw new Error(`Unexpected pack result for ${pkg.name}`);
			return {
				name: pack.name,
				version: pack.version,
				integrity: pack.integrity,
				tarball: join(dir, pack.filename),
				exports: Object.keys(pkg.exports),
			};
		});
		const publish = preflight(candidates, previous, dryRun);
		execFileSync("bun", ["--filter", "*", "release"], {
			stdio: "inherit",
			env: { ...process.env, DRY_RUN: String(dryRun), MOQ_PUBLISH: JSON.stringify(publish) },
		});
		if (dryRun) smoke(dir, candidates);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

if (import.meta.main) {
	if (process.argv[2] === "--cut") cut(process.argv[3]);
	else await release();
}

async function release() {
	const { name, version } = await Bun.file("package.json").json();
	const plan = JSON.parse(process.env.MOQ_PUBLISH ?? "null");
	if (!plan) throw new Error("Run just js release from the workspace root");
	const tarball = plan[`${name}@${version}`];
	if (!dryRun && !tarball) return;
	// Dry runs may use a releasable workspace version; real publishes require npm.
	const siblings = new Map<string, string>();
	if (dryRun) {
		for (let root = process.cwd(); ; root = dirname(root)) {
			const file = Bun.file(join(root, "package.json"));
			if (await file.exists()) {
				const workspace = await file.json();
				if (workspace.workspaces) {
					for (const { pkg } of workspaces((file) => readFileSync(join(root, file), "utf8")))
						siblings.set(pkg.name, pkg.version);
					break;
				}
			}
			if (dirname(root) === root) break;
		}
	}
	const manifest = JSON.parse(await Bun.file("dist/package.json").text()) as {
		dependencies?: Record<string, string>;
		peerDependencies?: Record<string, string>;
	};
	await checkDependencies(
		[...Object.entries(manifest.dependencies ?? {}), ...Object.entries(manifest.peerDependencies ?? {})]
			.filter(([name]) => name.startsWith("@moq/"))
			.map(([name, range]) => `${name}@${range}`),
		siblings,
	);

	if (!dryRun) execFileSync("npm", ["publish", tarball, "--access", "public"], { stdio: "inherit", cwd: "dist" });
}

// Whether the registry serves a version satisfying `spec`. Only a missing version is "no":
// a broken registry must not masquerade as an unpublished sibling and give the gate a pass.
function view(spec: string, field: string): unknown {
	try {
		const output = execFileSync("npm", ["view", spec, field, "--json", "--prefer-online"], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		}).trim();
		return output ? JSON.parse(output) : null;
	} catch (error) {
		const command = error as { stdout?: string; stderr?: string };
		let code: string | undefined;
		try {
			code = JSON.parse(command.stdout ?? "").error?.code;
		} catch {
			/* Preserve the original failure below. */
		}
		if (code !== "E404") throw new Error(`Cannot resolve ${spec}: ${command.stderr ?? error}`, { cause: error });
		return undefined;
	}
}

function registryHas(spec: string): boolean {
	const versions = view(spec, "version");
	return typeof versions === "string" ? versions.length > 0 : Array.isArray(versions) && versions.length > 0;
}

async function checkDependencies(specs: string[], siblings: Map<string, string>) {
	let missing = [...new Set(specs)].filter((spec) => !registryHas(spec));
	// A sibling published moments ago by this run's earlier wave is missing from npm's CDN
	// for a while, so wait for it rather than fail the wave. Dry runs never publish.
	if (!dryRun) missing = await settle(missing, registryHas);
	const unresolved = missing.filter((spec) => {
		const split = spec.lastIndexOf("@");
		const version = siblings.get(spec.slice(0, split));
		return !dryRun || !version || !Bun.semver.satisfies(version, spec.slice(split + 1));
	});
	if (unresolved.length) throw new Error(`Cannot publish: unresolved dependencies: ${unresolved.join(", ")}`);
}
