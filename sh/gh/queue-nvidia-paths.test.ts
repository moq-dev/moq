import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

type Workflow = { on?: { push?: { paths?: string[] } } };
type Package = { name: string; manifest_path: string; dependencies: { name: string; kind: string | null }[] };
type Metadata = { workspace_root: string; packages: Package[] };

const workflow = Bun.YAML.parse(readFileSync(".github/workflows/queue-nvidia.yml", "utf8")) as Workflow;
const paths = workflow.on?.push?.paths ?? [];

// GitHub's path filters use * within a path component and ** across components.
// Keep this matcher local so the test checks the workflow's actual admission set.
const matches = (pattern: string, path: string) => {
	let source = "";
	for (let i = 0; i < pattern.length; i++) {
		if (pattern[i] === "*" && pattern[i + 1] === "*") {
			i++;
			if (pattern[i + 1] === "/") {
				i++;
				source += "(?:.*/)?";
			} else source += ".*";
		} else if (pattern[i] === "*") source += "[^/]*";
		else source += pattern[i].replace(/[.+?^${}()|[\]\\]/g, "\\$&");
	}
	return new RegExp(`^${source}$`).test(path);
};

const admitted = (path: string) => paths.some((pattern) => matches(pattern, path));
const probe = (glob: string) => {
	const parts = glob.split("/");
	return parts
		.map((part) => (part === "**" ? "probe" : part.replaceAll("**", "probe").replaceAll("*", "probe")))
		.join("/");
};

const metadata = JSON.parse(
	execFileSync("cargo", ["metadata", "--locked", "--format-version", "1", "--no-deps"], { encoding: "utf8" }),
) as Metadata;
const workspace = new Map(metadata.packages.map((pkg) => [pkg.name, pkg]));
const directory = (pkg: Package) =>
	pkg.manifest_path.replace(`${metadata.workspace_root}/`, "").replace(/\/Cargo\.toml$/, "");

// The crates whose change sh/rs/select.sh follows to the NVIDIA tests: normal
// and build dependencies transitively, but dev-dependencies only from the tested
// crates, since another crate's reach no further than its own tests.
const tested = ["moq-video", "moq-transcode"];
const closure = new Set<string>();
const pending = [...tested];
while (pending.length) {
	const name = pending.pop();
	if (!name || closure.has(name)) continue;
	closure.add(name);
	for (const { name: dependency, kind } of workspace.get(name)?.dependencies ?? []) {
		if (workspace.has(dependency) && (kind !== "dev" || tested.includes(name))) pending.push(dependency);
	}
}
const closureDirectories = new Set(metadata.packages.filter((pkg) => closure.has(pkg.name)).map(directory));

const reads = execFileSync("bash", ["sh/rs/reads.sh"], { encoding: "utf8" })
	.split("\n")
	.filter(Boolean)
	.map((line) => line.split(" ", 3) as [string, string, string])
	.filter(([crate]) => closureDirectories.has(crate));

// These are the paths that make select.sh choose ALL or directly enable the
// NVIDIA action. The directory probes cover future files too.
const selectorProbes = [
	"rs/justfile",
	"rs/workspace-features/__selector_probe__",
	"Cargo.toml",
	"Cargo.lock",
	"rust-toolchain.toml",
	".cargo/config.toml",
	".config/nextest.toml",
	"clippy.toml",
	".rustfmt.toml",
	"sh/local.sh",
	"sh/local.ts",
	"sh/rs/select.sh",
	"sh/rs/nvidia.sh",
	"flake.nix",
	"flake.lock",
	"nix/__selector_probe__",
	".github/actions/rust-cache/action.yml",
	".github/workflows/queue.yml",
	".github/workflows/queue-build.yml",
	".github/workflows/queue-nvidia.yml",
	...[...closureDirectories].map((crate) => `${crate}/__selector_probe__`),
];

test("queue-nvidia admits every NVIDIA selector input", () => {
	expect(paths.length).toBeGreaterThan(0);
	for (const path of [...new Set(selectorProbes)]) expect(admitted(path), path).toBe(true);
});

test("queue-nvidia admits no crate or document outside that closure", () => {
	for (const path of ["rs/moq-mux/src/lib.rs", "rs/moq-audio/src/lib.rs"]) expect(admitted(path), path).toBe(true);
	for (const path of [
		"quest/README.md",
		"doc/README.md",
		"rattle/moq_host/src/lib.rt",
		"rs/moq-auth/src/lib.rs",
		"rs/moq-hls/src/lib.rs",
	]) {
		expect(admitted(path), path).toBe(false);
	}
	for (const pkg of metadata.packages) {
		// The feature unifier is a build input, not a dependency.
		if (closure.has(pkg.name) || pkg.name === "workspace-features") continue;
		const path = `${directory(pkg)}/src/lib.rs`;
		expect(admitted(path), path).toBe(false);
	}
});

// The selector itself, over every tracked file the filter drops, so an input the
// closure above does not model still fails here.
test("sh/rs/select.sh finds no NVIDIA input among the excluded files", () => {
	const excluded = execFileSync("git", ["ls-files", "-z"], { encoding: "utf8", maxBuffer: 1 << 26 })
		.split("\0")
		// A fuzz shim selects the crate it fuzzes for its lint, and no NVIDIA test builds it.
		.filter((path) => path && !path.startsWith("fuzz/") && !admitted(path));
	expect(excluded.length).toBeGreaterThan(0);
	const directory = mkdtempSync(join(tmpdir(), "queue-nvidia-paths-"));
	try {
		const list = join(directory, "changed");
		writeFileSync(list, `${excluded.join("\n")}\n`);
		const affected = execFileSync("bash", ["sh/rs/select.sh", "nvidia", list], {
			encoding: "utf8",
			env: { ...process.env, LOCAL_SUPERVISED: "1" },
		});
		expect(affected.trim()).toBe("false");
	} finally {
		rmSync(directory, { recursive: true, force: true });
	}
}, 120_000);

test("every concrete external read has a matching filter", () => {
	for (const [, glob] of reads) {
		const path = glob.includes("*")
			? probe(glob)
			: statSync(glob, { throwIfNoEntry: false })?.isDirectory()
				? `${glob}/probe`
				: glob;
		expect(admitted(path), `${glob} -> ${path}`).toBe(true);
	}
});
