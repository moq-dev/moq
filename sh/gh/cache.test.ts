// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
// Cache's warm matrix runs only for pushes that change what it publishes; runtime runs on every push.
import { expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

type Step = { id?: string; run?: string };
type Job = {
	needs?: string;
	if?: string;
	concurrency?: { group: string; "cancel-in-progress": boolean };
	steps?: Step[];
};

const workflow = Bun.YAML.parse(await Bun.file(".github/workflows/cache.yml").text());
const jobs = workflow.jobs as Record<string, Job>;

test("warm waits for the push's path check, per runner, and runtime waits for nothing", () => {
	expect(jobs.warm.needs).toBe("changes");
	expect(jobs.warm.if).toBe("github.ref == 'refs/heads/main' && needs.changes.outputs.warm == 'true'");
	// A workflow-level paths filter would also skip runtime on a push that only changes Rust.
	expect(workflow.on.push.paths).toBeUndefined();
	expect(workflow.on.workflow_dispatch).toBeDefined();
	// Active runs finish (a cold macOS upload is 60 minutes); only the pending one is replaced.
	expect(jobs.warm.concurrency).toEqual({
		group: "cache-warm-${{ matrix.runner }}-${{ github.ref }}",
		"cancel-in-progress": false,
	});
	// Every push changes crates, and `just gh cache-rev` pins runtime's closures.
	expect(jobs.runtime.needs).toBeUndefined();
	expect(jobs.runtime.if).toBe("github.ref == 'refs/heads/main'");
});

// The gate, run against a stub `gh` that answers the compare API with a fixture.
async function warm(event: string, compare: string | null): Promise<{ warm: string; stdout: string }> {
	const dir = mkdtempSync(join(tmpdir(), "moq-cache-warm-"));
	try {
		writeFileSync(
			join(dir, "gh"),
			compare === null ? "#!/usr/bin/env bash\nexit 1\n" : `#!/usr/bin/env bash\nprintf '%s\\n' "$GH_FILES"\n`,
		);
		chmodSync(join(dir, "gh"), 0o755);
		const output = join(dir, "output");
		writeFileSync(output, "");
		const proc = Bun.spawn(["bash", "sh/gh/cache-warm.sh"], {
			env: {
				PATH: `${dir}:${process.env.PATH}`,
				GITHUB_OUTPUT: output,
				GH_FILES: compare ?? "",
				EVENT: event,
				REPO: "moq-dev/moq",
				BEFORE: "a".repeat(40),
				SHA: "b".repeat(40),
			},
			stdout: "pipe",
		});
		expect(await proc.exited).toBe(0);
		return { warm: readFileSync(output, "utf8").trim(), stdout: await new Response(proc.stdout).text() };
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test("a push warms only when it changed the dev shell, libav, or the job's own machinery", async () => {
	const warms = [
		"flake.lock",
		"flake.nix",
		"nix/overlay.nix",
		"js/libav/package.nix",
		"js/libav/build.ts",
		"infra/nix/justfile",
		"sh/gh/cache.sh",
		".github/workflows/cache.yml",
		".github/actions/nix/action.yml",
		".github/justfile",
	];
	const skips = [
		"rs/moq-net/src/lib.rs",
		"Cargo.lock",
		"rs/Cargo.nix",
		"js/net/src/index.ts",
		"sh/gh/cache-runtime.sh",
		".github/workflows/nightly.yml",
		"xflake.nix",
		"doc/nix/flake.nix",
	];
	const verdicts = await Promise.all([
		...warms.map(async (path) => [path, (await warm("push", `doc/readme.md\n${path}`)).warm] as const),
		...skips.map(async (path) => [path, (await warm("push", path)).warm] as const),
	]);
	expect(Object.fromEntries(verdicts)).toEqual({
		...Object.fromEntries(warms.map((path) => [path, "warm=true"])),
		...Object.fromEntries(skips.map((path) => [path, "warm=false"])),
	});
});

test("anything the gate cannot decide warms", async () => {
	const [dispatch, failed, empty] = await Promise.all([
		warm("workflow_dispatch", "rs/moq-net/src/lib.rs"),
		warm("push", null),
		warm("push", ""),
	]);
	expect(dispatch.warm).toBe("warm=true");
	expect(failed.warm).toBe("warm=true");
	expect(failed.stdout).toContain("could not compare");
	expect(empty.warm).toBe("warm=false");
});
