// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
// Runner timing and action execution stay in CI. These tests check the cache and corpus setup.

import { expect, test } from "bun:test";
import { mkdtemp, readdir, readFile, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

type Step = {
	name?: string;
	id?: string;
	uses?: string;
	run?: string;
	if?: string;
};

type Job = {
	uses?: string;
	"runs-on"?: unknown;
	environment?: unknown;
	permissions?: Record<string, string>;
	steps?: Step[];
};

test("self-hosted x86-64 Linux queue jobs inherit the runner's remote mbx cache without B2 credentials", async () => {
	const action = Bun.YAML.parse(await Bun.file(".github/actions/rust-cache/action.yml").text());
	const setups = action.runs.steps.filter((step: Step) => step.uses?.startsWith("jdx/mr-boxington-action@"));
	expect(setups).toHaveLength(1);
	const selfHosted = setups[0];
	expect(selfHosted.id).toBe("mbx-self-hosted");
	expect(selfHosted.if).toBe("runner.environment == 'self-hosted'");
	const evalExpr = (expr: string) => new Function("runner", `return (${expr.replace(/^\$\{\{\s*|\s*\}\}$/g, "")});`);
	const selfHostedBackend = evalExpr(selfHosted.with.backend);
	// GitHub's expression `startsWith`, so the guard evaluates as written.
	const startsWith = (value: string, prefix: string) => value.startsWith(prefix);
	const guard = new Function("runner", "github", "startsWith", `return (${action.runs.steps[0].if});`);
	const queues = [
		"refs/heads/gh-readonly-queue/main/pr-1-0123456789abcdef0123456789abcdef01234567",
		"refs/heads/gh-readonly-queue/release/pr-1-0123456789abcdef0123456789abcdef01234567",
	];
	const candidate = "refs/heads/quest-queue/main/candidate";
	const refs = [
		"refs/heads/main",
		"refs/heads/release",
		"refs/heads/feature",
		"refs/pull/1/merge",
		...queues,
		"refs/heads/gh-readonly-queue/feature/pr-1-0",
		candidate,
		"refs/heads/quest-queue/release/candidate",
	];
	for (const name of ["Queue", "NVIDIA", "Land", "Check", "Untrusted"]) {
		for (const event of ["merge_group", "pull_request", "push", "schedule", "workflow_dispatch"]) {
			for (const ref of refs) {
				for (const refProtected of [false, true]) {
					const github = { workflow: name, event_name: event, ref, ref_protected: refProtected };
					const trusted =
						(name === "Queue" &&
							((event === "merge_group" && queues.includes(ref)) ||
								(event === "push" && ref === candidate))) ||
						(["push", "schedule", "workflow_dispatch"].includes(event) &&
							refProtected &&
							ref === "refs/heads/main");
					expect(guard({ environment: "self-hosted" }, github, startsWith)).toBe(!trusted);
					expect(guard({ environment: "github-hosted" }, github, startsWith)).toBe(false);
				}
			}
		}
	}
	const exactPush = action.runs.steps[1];
	expect(exactPush.if).toBe("runner.environment == 'self-hosted' && github.event_name != 'merge_group'");
	expect(exactPush.env.WORKFLOW).toBe("${{ github.workflow }}");
	expect(exactPush.env.REF).toBe("${{ github.ref }}");
	for (const [workflow, ref, ok] of [
		["Queue", candidate, true],
		["Queue", "refs/heads/Quest-Queue/main/candidate", false],
		["queue", candidate, false],
		["NVIDIA", "refs/heads/main", true],
		["NVIDIA", "refs/heads/MAIN", false],
		["NVIDIA", candidate, false],
		["Nightly", "refs/heads/main", true],
		["Nightly", "refs/heads/Main", false],
	] as const) {
		const check = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", exactPush.run], {
			env: { ...process.env, WORKFLOW: workflow, REF: ref },
		});
		expect(check.exitCode === 0, `${workflow}@${ref}`).toBe(ok);
	}
	// Linux self-hosted runners inherit MBX_REMOTE_* from their ci-slot unit without overrides;
	// non-Linux self-hosted runners (such as Windows) stay on local storage.
	expect(selfHosted.with["remote-url"]).toBeUndefined();
	expect(selfHosted.with["server-url"]).toBeUndefined();
	expect(selfHosted.with.namespace).toBeUndefined();
	expect(selfHostedBackend({ environment: "self-hosted", os: "Linux", arch: "X64" })).toBe("remote");
	// azure-arm's region has no cache server, and the action fails without one.
	expect(selfHostedBackend({ environment: "self-hosted", os: "Linux", arch: "ARM64" })).toBe("local");
	expect(selfHostedBackend({ environment: "self-hosted", os: "Windows" })).toBe("local");
	expect(selfHostedBackend({ environment: "self-hosted", os: "macOS" })).toBe("local");
	const dropState = action.runs.steps.find((step: Step) => step.name === "Drop another mbx version's private state");
	expect(dropState.env.VERSION).toBe("${{ steps.mbx-self-hosted.outputs.mbx-version }}");
	expect(action.runs.steps.find((step: Step) => step.name === "Cargo shim").if).toBe(
		"runner.environment == 'self-hosted'",
	);
	expect(action.runs.steps[0].run).toContain("exit 1");
	// Self-hosted runners store no incremental state, as setup-mbx sets for hosted ones,
	// before the first step that runs mbx.
	const steps: Step[] = action.runs.steps;
	const incremental = steps.findIndex((step) => step.run?.includes("MBX_SHARED_INCREMENTAL=false"));
	expect(incremental).toBeGreaterThan(-1);
	expect(steps[incremental].if).toBe("runner.environment == 'self-hosted'");
	const firstMbx = steps.findIndex((step) => /(^|\s)mbx /m.test(step.run ?? ""));
	expect(firstMbx).toBeGreaterThan(incremental);
});

test("macOS proc-macro path setup creates a fresh Cargo home", async () => {
	const action = Bun.YAML.parse(await Bun.file(".github/actions/rust-cache/action.yml").text());
	const step = action.runs.steps.find(
		(candidate: Step) => candidate.name === "Stabilize native macOS proc macro paths",
	);
	expect(step?.run).toContain('mkdir -p "${CARGO_HOME:-$HOME/.cargo}"');

	const home = await mkdtemp(join(tmpdir(), "moq-rust-cache-"));
	const physicalHome = await realpath(home);
	const githubEnv = join(home, "github-env");
	try {
		const result = Bun.spawnSync(["bash", "--noprofile", "--norc", "-euo", "pipefail", "-c", step.run], {
			env: {
				...process.env,
				HOME: home,
				GITHUB_ENV: githubEnv,
				CARGO_HOME: "",
				CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS: "",
			},
		});
		expect(result.exitCode).toBe(0);
		expect(await readFile(githubEnv, "utf8")).toContain(`CARGO_HOME=${physicalHome}/.cargo\n`);
	} finally {
		await rm(home, { recursive: true, force: true });
	}
});

test("the queue build keeps the runner's dependency caches and drops everything else untracked", async () => {
	const workflow = Bun.YAML.parse(await Bun.file(".github/workflows/queue-build.yml").text());
	const steps: (Step & { with?: Record<string, unknown> })[] = workflow.jobs.build.steps;
	const checkout = steps.findIndex((step) => step.uses?.startsWith("actions/checkout@"));
	expect(steps[checkout].with?.clean).toBe(false);
	const clean = steps.findIndex((step) => step.run?.startsWith("git clean -ffdx"));
	expect(clean).toBe(checkout + 1);
	const kept = [...(steps[clean].run ?? "").matchAll(/-e (\S+)/g)].map((match) => match[1]);
	expect(kept).toEqual(
		expect.arrayContaining(["node_modules", "/target", "/js/libav/dist", "/demo/relay-free/target"]),
	);
	expect(steps[clean].run).toMatch(
		/^rm -rf target\/doc demo\/carla\/bridge\/target\/doc demo\/relay-free\/target\/doc$/m,
	);
	// A package build recreates only its own dist, so another tree's would go stale.
	expect(kept.some((pattern) => pattern.includes("*/dist") || pattern === "dist")).toBe(false);
});

test("every hosted job using the Rust cache can request an OIDC token and holds no mbx key", async () => {
	const names = (await readdir(".github/workflows")).filter((name) => name.endsWith(".yml"));
	const hostedUsers: string[] = [];
	for (const name of names) {
		const text = await Bun.file(`.github/workflows/${name}`).text();
		expect(text, `${name} must not read the retired MBX_B2_* secrets`).not.toContain("MBX_B2_");
		const workflow = Bun.YAML.parse(text);
		const uses = (job: Job) => (job.steps ?? []).some((step) => step.uses === "./.github/actions/rust-cache");
		for (const [id, job] of Object.entries<Job>(workflow.jobs ?? {})) {
			// An expression picks a hosted runner off `main`; a literal label list never does.
			if (!uses(job) || (Array.isArray(job["runs-on"]) && job["runs-on"].includes("self-hosted"))) continue;
			hostedUsers.push(`${name}:${id}`);
			expect(
				(job.permissions ?? workflow.permissions)?.["id-token"],
				`${name}:${id} must grant id-token: write`,
			).toBe("write");
			expect(JSON.stringify(job.environment ?? ""), `${name}:${id} needs no write environment`).not.toContain(
				"cache-write",
			);
		}
		// A reusable workflow's caller cannot raise its token above what the caller grants.
		for (const [id, job] of Object.entries<Job>(workflow.jobs ?? {})) {
			const callee = /^\.\/\.github\/workflows\/(.+\.yml)$/.exec(job.uses ?? "")?.[1];
			if (callee === undefined) continue;
			const called = Bun.YAML.parse(await Bun.file(`.github/workflows/${callee}`).text());
			const needs = Object.values<Job>(called.jobs).some(
				(inner) => (inner.permissions ?? called.permissions)?.["id-token"] === "write",
			);
			if (needs) {
				expect((job.permissions ?? workflow.permissions)?.["id-token"], `${name}:${id} calls ${callee}`).toBe(
					"write",
				);
			}
		}
	}
	expect(hostedUsers.length).toBeGreaterThan(10);
});

test("weekly fuzzing restores and saves minimized target-specific corpora", async () => {
	const weekly = Bun.YAML.parse(await Bun.file(".github/workflows/suite-weekly.yml").text());
	const steps = weekly.jobs.fuzz.steps;
	const restore = steps.findIndex((step: Step) => step.uses?.startsWith("actions/cache/restore@"));
	const run = steps.findIndex((step: Step) => step.name === "Fuzz");
	const minimize = steps.findIndex((step: Step) => step.name === "Minimize corpus");
	const save = steps.findIndex((step: Step) => step.uses?.startsWith("actions/cache/save@"));
	expect(restore).toBeGreaterThan(0);
	expect(run).toBeGreaterThan(restore);
	expect(minimize).toBeGreaterThan(run);
	expect(save).toBeGreaterThan(minimize);
	const cached = steps[restore].with;
	expect(cached.path).toBe("fuzz/corpus/${{ matrix.target }}");
	expect(cached.key).toContain("${{ matrix.target }}");
	expect(cached.key).toContain("${{ github.run_id }}-${{ github.run_attempt }}");
	expect(cached.key).toStartWith(cached["restore-keys"].trim());
	expect(steps[save].with.path).toBe(cached.path);
	expect(steps[save].with.key).toBe(cached.key);
	// Keep the last healthy cache on a crash or failed minimization. A JS disagreement
	// must still save this run's discoveries, including the input that failed replay.
	expect(steps[minimize].if).toBeUndefined();
	expect(steps[minimize].id).toBe("minimize");
	expect(steps[save].if).toBe("${{ !cancelled() && steps.minimize.outcome == 'success' }}");
	const replay = steps.findIndex((step: Step) => step.name === "Replay minimized wire corpus in js/net");
	expect(replay).toBeGreaterThan(minimize);
	expect(replay).toBeLessThan(save);
	expect(steps[replay].env.CORPUS).toBe(cached.path);
	expect(steps[replay].run).toContain("just rs fuzz-corpus");
	expect(steps[minimize].run).toBe("nix develop .#rs --command just rs fuzz --minimize ${{ matrix.target }}");
	expect(steps.find((step: Step) => step.name === "Preserve failure inputs").if).toBe("${{ failure() }}");
});
