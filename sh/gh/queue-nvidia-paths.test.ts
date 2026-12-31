import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { readFileSync, statSync } from "node:fs";

type Workflow = { on?: { push?: { paths?: string[] } } };
type Package = { name: string; manifest_path: string; dependencies: { name: string }[] };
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
const closure = new Set<string>();
const pending = ["moq-video", "moq-transcode"];
while (pending.length) {
	const name = pending.pop();
	if (!name) break;
	if (closure.has(name)) continue;
	closure.add(name);
	for (const dependency of workspace.get(name)?.dependencies ?? []) {
		if (workspace.has(dependency.name)) pending.push(dependency.name);
	}
}

const reads = execFileSync("bash", ["sh/rs/reads.sh"], { encoding: "utf8" })
	.split("\n")
	.filter(Boolean)
	.map((line) => line.split(" ", 3) as [string, string, string])
	.filter(([crate]) => closure.has(crate.slice("rs/".length)));

// These are the paths that make select.sh choose ALL or directly enable the
// NVIDIA action. The broad roots below intentionally cover future files too.
const selectorProbes = [
	"rs/__selector_probe__",
	"rattle/__selector_probe__",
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
	...metadata.packages
		.filter((pkg) => closure.has(pkg.name))
		.map(
			(pkg) =>
				`${pkg.manifest_path.replace(`${metadata.workspace_root}/`, "").replace(/Cargo\.toml$/, "")}/__selector_probe__`,
		),
	...reads.map(([, glob]) => probe(glob)),
];

test("queue-nvidia admits every NVIDIA selector and dependency-read input", () => {
	expect(paths.length).toBeGreaterThan(0);
	for (const path of [...new Set(selectorProbes)]) expect(admitted(path), path).toBe(true);
});

test("queue-nvidia excludes unrelated documentation", () => {
	for (const path of ["quest/README.md", "doc/README.md"]) expect(admitted(path), path).toBe(false);
});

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
