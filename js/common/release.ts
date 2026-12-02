import { execFileSync } from "node:child_process";
import { mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { settle } from "./propagation.ts";

const dryRun = process.argv.includes("--dry-run") || process.env.DRY_RUN === "true";

const artifacts = process.env.RELEASE_ARTIFACTS;

// Read package.json to get the name and version.
const { name, version } = JSON.parse(await Bun.file("package.json").text());

function npmHasVersion(): boolean {
	try {
		const published = execFileSync("npm", ["view", name, "version"], {
			encoding: "utf8",
			stdio: ["pipe", "pipe", "pipe"],
		}).trim();
		return published === version;
	} catch {
		return false; // not published yet
	}
}

// Skip the registry check in dry-run mode so we always exercise the build and
// pack, even when the version is already published.
if (!dryRun && npmHasVersion()) {
	console.log(`⏭️  ${name}@${version} already published, skipping`);
	process.exit(0);
}

const archive = artifacts && join(artifacts, `${name.replace(/^@/, "").replace("/", "-")}-${version}.tgz`);
if (dryRun || !archive) {
	console.log(`📦 Building ${name}@${version}...`);
	execFileSync("bun", ["run", "build"], { stdio: "inherit" });
}

// Dry runs may use a releasable workspace version; real publishes require npm.
const siblings = new Map<string, string>();
if (dryRun) {
	for (let root = process.cwd(); ; root = dirname(root)) {
		const file = Bun.file(join(root, "package.json"));
		if (await file.exists()) {
			const workspace = await file.json();
			if (workspace.workspaces) {
				for (const path of workspace.workspaces as string[]) {
					// Match the literal workspace paths used by the release runner.
					if (/[*?[\]{}!]/.test(path)) throw new Error(`Unsupported workspace pattern: ${path}`);
					const sibling = await Bun.file(join(root, path, "package.json")).json();
					if (!sibling.private && sibling.scripts?.release) siblings.set(sibling.name, sibling.version);
				}
				break;
			}
		}
		if (dirname(root) === root) break;
	}
}
const manifestJson =
	!dryRun && archive
		? execFileSync("tar", ["-xOf", archive, "package/package.json"], { encoding: "utf8" })
		: await Bun.file("dist/package.json").text();
const manifest = JSON.parse(manifestJson) as {
	dependencies?: Record<string, string>;
	peerDependencies?: Record<string, string>;
};
await checkDependencies(
	[...Object.entries(manifest.dependencies ?? {}), ...Object.entries(manifest.peerDependencies ?? {})]
		.filter(([name]) => name.startsWith("@moq/"))
		.map(([name, range]) => `${name}@${range}`),
);

// npm
if (dryRun) {
	// `npm publish --dry-run` still hits the registry to check for version
	// conflicts and errors out when the version is already published (which
	// is the common case on PRs of main). `npm pack --dry-run` exercises the
	// same packaging path without any registry roundtrip.
	console.log(`🧪 Packing ${name}@${version} (dry-run)...`);
	if (artifacts) mkdirSync(artifacts, { recursive: true });
	const options = artifacts ? ["--pack-destination", artifacts] : ["--dry-run"];
	execFileSync("npm", ["pack", ...options], { stdio: "inherit", cwd: "dist" });
} else {
	console.log(`🚀 Publishing ${name}@${version} to npm...`);
	// Use npm for publishing to support OIDC trusted publishing
	const args = archive ? [archive] : [];
	execFileSync("npm", ["publish", "--access", "public", ...args], {
		stdio: "inherit",
		cwd: archive ? process.cwd() : "dist",
	});
}

// Whether the registry serves a version satisfying `spec`. Only a missing version is "no":
// a broken registry must not masquerade as an unpublished sibling and give the gate a pass.
function registryHas(spec: string): boolean {
	try {
		const output = execFileSync("npm", ["view", spec, "version", "--json"], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		}).trim();
		const versions = output ? JSON.parse(output) : [];
		return typeof versions === "string" ? versions.length > 0 : Array.isArray(versions) && versions.length > 0;
	} catch (error) {
		const command = error as { stdout?: string; stderr?: string };
		let code: string | undefined;
		try {
			code = JSON.parse(command.stdout ?? "").error?.code;
		} catch {
			/* Preserve the original failure below. */
		}
		if (code !== "E404") throw new Error(`Cannot resolve ${spec}: ${command.stderr ?? error}`, { cause: error });
		return false;
	}
}

async function checkDependencies(specs: string[]) {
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
