// Main and release PRs land through GitHub's merge queue (queue.yml); no workflow checks a pull request.
import assert from "node:assert/strict";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const platform = await workflow("platform");
const sharedFfi = await workflow("release-shared-ffi");
const nightly = await workflow("nightly");
const weeklyRelease = await workflow("weekly-release");

// No workflow lands around the merge queue.
assert.equal(
	await Bun.file(".github/workflows/land.yml").exists(),
	false,
	"no workflow may land around the merge queue",
);

// Queue is the one merge group and Kixel Queue candidate build: the main and
// release rulesets require the `Merge queue / CI` context, which queue-pr.yml
// reports (skipped) on release PRs (main lands via Kixel Queue with
// `--candidate-check`) and the build below reports from the queue, on a
// self-hosted runner, without secrets.
const candidateRef = "refs/heads/quest-queue/main/candidate";
const candidatePush = `github.event_name == 'push' && !github.event.deleted && github.ref == '${candidateRef}'`;
const assertExactCandidateGuard = (
	steps: { name?: string; if?: string; env?: Record<string, string>; run?: string; uses?: string }[],
	label: string,
) => {
	const guardIndex = steps.findIndex((s) => s.name === "Verify candidate ref");
	const checkoutIndex = steps.findIndex((s) => s.uses?.startsWith("actions/checkout@"));
	assert.ok(guardIndex >= 0 && guardIndex < checkoutIndex, `${label} must verify the candidate ref before checkout`);
	const guard = steps[guardIndex];
	assert.equal(guard.if, "github.event_name == 'push'", `${label} candidate guard runs on push`);
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	assert.equal(guard.env?.REF, "${{ github.ref }}", `${label} candidate guard reads github.ref via env`);
	for (const [ref, ok] of [
		[candidateRef, true],
		["refs/heads/Quest-Queue/main/candidate", false],
		["refs/heads/main", false],
	] as const) {
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", guard.run ?? ""], {
			env: { ...process.env, REF: ref },
		});
		assert.equal(run.exitCode === 0, ok, `${label} candidate guard at ${ref}`);
	}
};

const queue = await workflow("queue");
// Inside the call, github.workflow is this name, which rust-cache's self-hosted guard requires.
assert.equal(queue.name, "Queue");
assert.deepEqual(
	Object.keys(queue.on).sort(),
	["merge_group", "push"],
	"a skipped job here would report on PRs and groups alike",
);
assert.deepEqual(queue.on.merge_group, { types: ["checks_requested"] });
assert.deepEqual(queue.on.push, { branches: ["quest-queue/main/candidate"] });
assert.equal(queue.concurrency, undefined, "a cancelled group would report Merge queue / CI cancelled");
assert.deepEqual(queue.permissions, { contents: "read" });
assert.deepEqual(Object.keys(queue.jobs), ["build", "nvidia"]);
assert.equal(queue.jobs.build.name, "Merge queue");
assert.equal(
	queue.jobs.build.uses,
	"moq-dev/moq/.github/workflows/queue-build.yml@main",
	"its runner groups admit this repository's queue-build.yml only at main",
);
assert.equal(queue.jobs.build.permissions, undefined, "the call inherits the read-only workflow token");
assert.equal(queue.jobs.build.secrets, undefined, "the merge queue build gets no secrets");
assert.ok(!JSON.stringify(queue).includes("secrets."), "the merge queue build gets no secrets");

const nvidia = await workflow("queue-nvidia");
assert.equal(queue.jobs.nvidia.uses, "moq-dev/moq/.github/workflows/queue-nvidia.yml@main");
assert.equal(queue.jobs.nvidia.needs, "build");
assert.equal(
	queue.jobs.nvidia.if,
	"github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/main'",
);
assert.equal(
	queue.jobs.nvidia.with.affected,
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ needs.build.outputs.nvidia != 'false' }}",
);
// Post-land NVIDIA observation runs directly on queue-nvidia.yml for non-merge-queue
// pushes to protected main rather than on quest-queue/main/candidate (which
// quest-land cancels once Merge queue / CI passes).
assert.equal(nvidia.name, "NVIDIA");
assert.deepEqual(Object.keys(nvidia.on).sort(), ["push", "workflow_call"]);
assert.deepEqual(nvidia.on.push, { branches: ["main"] });
assert.equal(nvidia.concurrency, undefined, "a later unaffected push must not cancel a pending affected run");
assert.deepEqual(nvidia.on.workflow_call.inputs.affected, {
	description: "The group's diff can affect the NVIDIA tests (used by merge_group callers).",
	type: "boolean",
	required: false,
	default: true,
});
assert.deepEqual(nvidia.permissions, { contents: "read" });
const mainPush =
	"github.event_name == 'push' && !github.event.deleted && github.ref_protected && github.ref == 'refs/heads/main' && github.workflow == 'NVIDIA' && github.actor != 'github-merge-queue[bot]'";
assert.equal(
	nvidia.jobs.nvidia.if,
	`github.repository == 'moq-dev/moq' && ((inputs.affected && github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/main' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/')) || (${mainPush}))`,
);
assert.deepEqual(nvidia.jobs.nvidia["runs-on"], ["self-hosted", "public-nvidia", "nixos"]);
const nvidiaSteps = nvidia.jobs.nvidia.steps as {
	name?: string;
	id?: string;
	if?: string;
	env?: Record<string, string>;
	run?: string;
	uses?: string;
	with?: Record<string, unknown>;
}[];
const nvidiaGuardIndex = nvidiaSteps.findIndex((s) => s.name === "Verify main ref");
const nvidiaCheckoutIndex = nvidiaSteps.findIndex((s) => s.uses?.startsWith("actions/checkout@"));
assert.ok(
	nvidiaGuardIndex >= 0 && nvidiaGuardIndex < nvidiaCheckoutIndex,
	"queue-nvidia must verify the main ref and caller workflow before checkout",
);
const nvidiaGuard = nvidiaSteps[nvidiaGuardIndex];
assert.equal(nvidiaGuard.if, "github.event_name == 'push'");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(nvidiaGuard.env?.REF, "${{ github.ref }}");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(nvidiaGuard.env?.WORKFLOW, "${{ github.workflow }}");
for (const [workflowName, ref, ok] of [
	["NVIDIA", "refs/heads/main", true],
	["NVIDIA", "refs/heads/MAIN", false],
	["NVIDIA", candidateRef, false],
	["nvidia", "refs/heads/main", false],
	["Queue", "refs/heads/main", false],
] as const) {
	const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", nvidiaGuard.run ?? ""], {
		env: { ...process.env, WORKFLOW: workflowName, REF: ref },
	});
	assert.equal(run.exitCode === 0, ok, `queue-nvidia main guard at ${workflowName}@${ref}`);
}
const nvidiaCheckout = nvidiaSteps[nvidiaCheckoutIndex];
assert.equal(nvidiaCheckout.with?.["persist-credentials"], false);
const fetchDepthExpr = nvidiaCheckout.with?.["fetch-depth"];
assert.equal(
	fetchDepthExpr,
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ github.event_name == 'push' && '0' || '1' }}",
);
const evalFetchDepth = new Function(
	"github",
	`return (${String(fetchDepthExpr).replace(/^\$\{\{\s*|\s*\}\}$/g, "")});`,
);
assert.equal(evalFetchDepth({ event_name: "push" }), "0");
assert.equal(evalFetchDepth({ event_name: "merge_group" }), "1");
const nvidiaScopeIndex = nvidiaSteps.findIndex((s) => s.name === "NVIDIA test scope");
const nvidiaCacheIndex = nvidiaSteps.findIndex((s) => s.name === "Rust cache");
const nvidiaRunIndex = nvidiaSteps.findIndex((s) => s.name === "NVIDIA tests");
assert.ok(
	nvidiaScopeIndex > nvidiaCheckoutIndex && nvidiaScopeIndex < nvidiaCacheIndex && nvidiaCacheIndex < nvidiaRunIndex,
	"queue-nvidia computes push scope after checkout and before cache/tests",
);
const nvidiaScopeStep = nvidiaSteps[nvidiaScopeIndex];
assert.equal(nvidiaScopeStep.id, "scope");
assert.equal(nvidiaScopeStep.if, "github.event_name == 'push'");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(nvidiaScopeStep.env?.BEFORE, "${{ github.event.before }}");
assert.equal(nvidiaSteps[nvidiaCacheIndex].if, "github.event_name != 'push' || steps.scope.outputs.affected == 'true'");
assert.equal(nvidiaSteps[nvidiaRunIndex].if, "github.event_name != 'push' || steps.scope.outputs.affected == 'true'");
assert.equal(nvidiaSteps[nvidiaRunIndex].run, "exec nix develop --command just rs nvidia");
assert.ok(!JSON.stringify(nvidia).includes("secrets."));

// Exercise queue-nvidia's push scope step across normal, missing/zero, non-ancestor, and failing cases.
const nvidiaScopeRepo = mkdtempSync(join(tmpdir(), "moq-nvidia-scope-"));
try {
	const git = (...args: string[]) => {
		const run = Bun.spawnSync(
			["git", "-C", nvidiaScopeRepo, "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", ...args],
			{
				env: {
					...process.env,
					GIT_AUTHOR_NAME: "t",
					GIT_AUTHOR_EMAIL: "t@t",
					GIT_COMMITTER_NAME: "t",
					GIT_COMMITTER_EMAIL: "t@t",
				},
			},
		);
		assert.equal(run.exitCode, 0, `git ${args.join(" ")}: ${run.stderr}`);
		return run.stdout.toString().trim();
	};
	git("init", "-q", "-b", "main");
	writeFileSync(join(nvidiaScopeRepo, "a.txt"), "1\n");
	git("add", "a.txt");
	git("commit", "-q", "-m", "first");
	const first = git("rev-parse", "HEAD");
	writeFileSync(join(nvidiaScopeRepo, "a.txt"), "2\n");
	git("commit", "-q", "-am", "second");
	git("checkout", "-q", "--orphan", "other");
	writeFileSync(join(nvidiaScopeRepo, "a.txt"), "other\n");
	git("commit", "-q", "-am", "unrelated");
	const unrelated = git("rev-parse", "HEAD");
	git("checkout", "-q", "main");

	const bin = join(nvidiaScopeRepo, ".bin");
	Bun.spawnSync(["mkdir", bin]);
	writeFileSync(join(bin, "nix"), '#!/usr/bin/env bash\nshift 2\nexec "$@"\n', { mode: 0o755 });
	writeFileSync(
		join(bin, "just"),
		'#!/usr/bin/env bash\nprintf "%s\\n" "$*" > "$JUST_ARGS"\nprintf "%s\\n" "$FAKE_AFFECTED"\nexit "$FAKE_EXIT"\n',
		{ mode: 0o755 },
	);
	const ghOut = join(nvidiaScopeRepo, ".github-output");
	const justArgs = join(nvidiaScopeRepo, ".just-args");
	const runScope = (before: string, fakeAffected = "true", fakeExit = "0") => {
		writeFileSync(ghOut, "");
		rmSync(justArgs, { force: true });
		return Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", nvidiaScopeStep.run ?? ""], {
			cwd: nvidiaScopeRepo,
			env: {
				...process.env,
				PATH: `${bin}:${process.env.PATH}`,
				BEFORE: before,
				GITHUB_OUTPUT: ghOut,
				JUST_ARGS: justArgs,
				FAKE_AFFECTED: fakeAffected,
				FAKE_EXIT: fakeExit,
			},
		});
	};

	const affectedRun = runScope(first, "true");
	assert.equal(affectedRun.exitCode, 0, affectedRun.stderr.toString());
	assert.equal(readFileSync(ghOut, "utf8"), "affected=true\n");
	assert.equal(readFileSync(justArgs, "utf8").trim(), `rs nvidia-affected ${first}`);

	const unaffectedRun = runScope(first, "false");
	assert.equal(unaffectedRun.exitCode, 0, unaffectedRun.stderr.toString());
	assert.equal(readFileSync(ghOut, "utf8"), "affected=false\n");
	assert.equal(readFileSync(justArgs, "utf8").trim(), `rs nvidia-affected ${first}`);

	for (const [label, before] of [
		["zero sha", "0".repeat(40)],
		["empty before", ""],
		["missing sha", "f".repeat(40)],
		["unrelated commit", unrelated],
	] as const) {
		const fallback = runScope(before, "false");
		assert.equal(fallback.exitCode, 0, `${label}: ${fallback.stderr.toString()}`);
		assert.equal(readFileSync(ghOut, "utf8"), "affected=true\n", `${label} falls back to affected=true`);
		assert.equal(await Bun.file(justArgs).exists(), false, `${label} skips just rs nvidia-affected`);
	}

	assert.notEqual(runScope(first, "maybe").exitCode, 0, "invalid affected output fails loud");
	assert.notEqual(runScope(first, "true", "1").exitCode, 0, "failing nvidia-affected fails loud");
} finally {
	rmSync(nvidiaScopeRepo, { recursive: true, force: true });
}

// queue-pr.yml reports `Merge queue / CI` skipped on release PRs, and on a dispatched
// open PR head, with nothing but `checks: write` and `pull-requests: read`.
const queuePr = await workflow("queue-pr");
assert.deepEqual(Object.keys(queuePr.on).sort(), ["pull_request", "workflow_dispatch"]);
assert.deepEqual(queuePr.on.pull_request.branches, ["release"]);
assert.ok(queuePr.on.pull_request.types.includes("edited"), "retargeting a PR must report the context");
assert.equal(queuePr.on.pull_request.paths, undefined, "the required context must always report");
assert.ok(queuePr.on.workflow_dispatch.inputs.sha.required);
assert.equal(queuePr.concurrency, undefined, "a cancelled pull request run would fail the required context");
assert.deepEqual(queuePr.permissions, { contents: "read" });
// A job's context is its name; queue.yml's call reports the build as `<caller> / <job>`.
const build = await workflow("queue-build");
const context = `${queue.jobs.build.name} / ${build.jobs.build.name}`;
const nvidiaContext = `${queue.jobs.nvidia.name} / ${nvidia.jobs.nvidia.name}`;
assert.deepEqual(Object.keys(queuePr.jobs), ["merge-queue", "nvidia"]);
const reportJob = queuePr.jobs["merge-queue"];
assert.equal(reportJob.name, context);
assert.equal(reportJob.if, "github.event_name == 'workflow_dispatch'", "it must skip on a pull request");
assert.deepEqual(reportJob.permissions, { checks: "write", "pull-requests": "read" });
assert.equal(reportJob.steps.length, 1, "the report checks nothing out and runs no code from a PR");
assert.equal(reportJob.steps[0].env.CONTEXT, context);
assert.equal(reportJob.steps[0].env.NVIDIA_CONTEXT, nvidiaContext);
assert.equal(queuePr.jobs.nvidia.name, nvidiaContext);
assert.equal(queuePr.jobs.nvidia.if, "github.event_name == 'merge_group'");
assert.equal(queuePr.jobs.nvidia.permissions, undefined);
// A dispatch posts its context only on an open main or release PR's head, never on a merge group's commit.
const dispatchStub = mkdtempSync(join(tmpdir(), "moq-queue-dispatch-"));
try {
	const mainHead = "a".repeat(40);
	const releaseHead = "c".repeat(40);
	const pulls = join(dispatchStub, "pulls");
	writeFileSync(`${pulls}.main`, JSON.stringify([{ number: 1, head: { sha: mainHead } }]));
	writeFileSync(`${pulls}.release`, JSON.stringify([{ number: 2, head: { sha: releaseHead } }]));
	// The stub answers each base's open-PR listing from its fixture through the step's own filter.
	writeFileSync(
		join(dispatchStub, "gh"),
		// biome-ignore lint/suspicious/noTemplateCurlyInString: a bash script, not a template.
		'#!/usr/bin/env bash\nprintf "%s\\n" "$@" >> "$GH_ARGS"\nre="/pulls[?]state=open&base=(main|release)&"\n[[ "$*" =~ $re ]] || exit 0\nfile="$GH_PULLS.${BASH_REMATCH[1]}"\nwhile [[ "$1" != --jq ]]; do shift; done\njq -r "$2" "$file"\n',
		{ mode: 0o755 },
	);
	for (const [sha, posts] of [
		[mainHead, true],
		[releaseHead, true],
		["b".repeat(40), false],
	] as const) {
		const args = join(dispatchStub, "args");
		rmSync(args, { force: true });
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", reportJob.steps[0].run], {
			env: {
				PATH: `${dispatchStub}:${process.env.PATH}`,
				GH_ARGS: args,
				GH_PULLS: pulls,
				REPO: "o/r",
				SHA: sha,
				CONTEXT: context,
				NVIDIA_CONTEXT: nvidiaContext,
			},
		});
		assert.equal(run.exitCode === 0, posts, `at ${sha} exit`);
		const posted = readFileSync(args, "utf8").split("\n");
		assert.equal(posted.filter((arg) => arg === "repos/o/r/check-runs").length, posts ? 2 : 0, `at ${sha} posts`);
		if (posts) {
			for (const arg of [`name=${context}`, `name=${nvidiaContext}`, `head_sha=${sha}`, "conclusion=skipped"])
				assert.ok(posted.includes(arg), `posts ${arg}`);
		}
	}
} finally {
	rmSync(dispatchStub, { recursive: true, force: true });
}

// queue-build.yml is the build queue.yml calls at main, the workflow its
// runner groups admit for this repository. Only that call runs it, and it builds
// only in the merge queue or Kixel Queue's main candidate, on a self-hosted
// runner, read-only and without secrets.
assert.deepEqual(Object.keys(build.on), ["workflow_call"]);
assert.deepEqual(build.permissions, { contents: "read" });
assert.deepEqual(Object.keys(build.jobs), ["build"]);
assert.equal(build.jobs.build.name, "CI");
assert.equal(
	build.jobs.build.if,
	`github.repository == 'moq-dev/moq' && (github.event_name == 'merge_group' || (${candidatePush}))`,
);
// `main` builds on arm64. `release` ships x86-64 binaries and has no Nightly behind it, so it builds there.
assert.deepEqual(build.jobs.build["runs-on"], [
	"self-hosted",
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/release' && 'public' || 'public-linux-arm64' }}",
]);
assert.equal(build.jobs.build.permissions, undefined, "the build keeps the workflow's read-only token");
// A hung build must report before the queue's timeout: 90 minutes on main, 240 on
// release, whose group runs every module and the API diff.
assert.equal(
	build.jobs.build["timeout-minutes"],
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/release' && 170 || 80 }}",
);
assert.ok(
	!JSON.stringify(build).includes("secrets."),
	"the merge queue build gets no secrets, only the read-only job token",
);
assertExactCandidateGuard(build.jobs.build.steps, "queue-build");
const buildCheckoutIndex = build.jobs.build.steps.findIndex((step: { uses?: string }) =>
	step.uses?.startsWith("actions/checkout@"),
);
const buildCheckout = build.jobs.build.steps[buildCheckoutIndex];
assert.equal(buildCheckout.with["persist-credentials"], false);
assert.equal(build.jobs.build.env.BASE, undefined, "BASE is resolved after checkout for merge_group and push");
// A failed or cancelled build fails `Merge queue / CI` itself, so the group drops at once.
// A cancel or timeout signals only the step's process; exec makes that just, so
// the dispatcher hears it and prints what a hung lane waits on.
const gates = [build.jobs.build.steps, weeklyRelease.jobs.gate.steps]
	.flat()
	.filter((step: { run?: string }) => /\bjust (ci|gate|api-diff)\b(?!-)/.test(step.run ?? ""));
assert.equal(gates.length, 4);
for (const step of gates) assert.match(step.run, /^exec nix develop --command just (ci|gate|api-diff)\b/m, step.name);
// A main group or candidate checks its diff and, while the cycle is additive,
// refuses a break of a published API its diff can change; a release group runs
// every module and refuses any break, unless it is a cut outside the additive phase.
const release = "github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/release'";
const step = (name: string) => build.jobs.build.steps.find((s: { name?: string }) => s.name === name);
const resolveBaseIndex = build.jobs.build.steps.findIndex((s: { name?: string }) => s.name === "Resolve base");
const checkIndex = build.jobs.build.steps.findIndex((s: { name?: string }) => s.name === "Check");
assert.ok(
	resolveBaseIndex > buildCheckoutIndex && resolveBaseIndex < checkIndex,
	"Resolve base runs after checkout and before Check",
);
assert.equal(
	step("Check").if,
	"github.event_name != 'merge_group' || github.event.merge_group.base_ref != 'refs/heads/release'",
);
assert.match(step("Check").run, /just ci "\$BASE"$/m);
assert.equal(
	step("NVIDIA test scope").if,
	"github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/main'",
);
assert.match(step("NVIDIA test scope").run, /just rs nvidia-affected "\$BASE"/);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(build.jobs.build.outputs.nvidia, "${{ steps.nvidia.outputs.affected }}");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(build.on.workflow_call.outputs.nvidia.value, "${{ jobs.build.outputs.nvidia }}");
assert.equal(step("Gate").if, release);
assert.match(step("Gate").run, /just gate$/m);
// No Nightly follows a backport, so its group builds the feature shapes `main` leaves to Nightly.
assert.equal(step("Isolated features").if, release);
assert.match(step("Isolated features").run, /just rs::no-async rs::net-fuzz rs::media-defaults$/);
assert.equal(step("API diff").if, undefined);
assert.match(step("API diff").run, /^args=\(--deny\)$/m);
assert.match(step("API diff").run, /^exec nix develop --command just api-diff "\$\{args\[@\]\}"$/m);
assert.equal(
	step("API diff").env.REF,
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ github.event_name == 'merge_group' && github.event.merge_group.base_ref || github.ref }}",
);
assert.equal(
	step("Keep the API diff report").if,
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ !cancelled() && steps.api-diff.outputs.ran && ((github.event_name == 'merge_group' && github.event.merge_group.base_ref == 'refs/heads/release') || steps.api-diff.outcome == 'failure') }}",
);
// Run Resolve base and API diff in a scratch repository:
// - Resolve base uses merge_group.base_sha on merge_group, and git merge-base
//   refs/remotes/origin/main HEAD on push (fetching origin main if absent).
// - API diff on release drops --deny only for a merge whose second parent is on
//   main outside the additive phase; on main or quest-queue/main/candidate,
//   only the additive phase runs it, scoped to the diff.
const apiRepo = mkdtempSync(join(tmpdir(), "moq-queue-api-diff-"));
const originRepo = mkdtempSync(join(tmpdir(), "moq-queue-origin-"));
try {
	const gitAt = (cwd: string, ...args: string[]) => {
		const run = Bun.spawnSync(
			["git", "-C", cwd, "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", ...args],
			{
				env: {
					...process.env,
					GIT_AUTHOR_NAME: "t",
					GIT_AUTHOR_EMAIL: "t@t",
					GIT_COMMITTER_NAME: "t",
					GIT_COMMITTER_EMAIL: "t@t",
				},
			},
		);
		assert.equal(run.exitCode, 0, `git ${args.join(" ")}: ${run.stderr}`);
		return run.stdout.toString().trim();
	};
	const git = (...args: string[]) => gitAt(apiRepo, ...args);
	const commit = (message: string, phase: string) => {
		writeFileSync(join(apiRepo, "version.json"), JSON.stringify({ phase, message }));
		git("add", "version.json");
		git("commit", "-q", "-m", message);
		return git("rev-parse", "HEAD");
	};
	gitAt(originRepo, "init", "-q", "--bare");
	git("init", "-q", "-b", "release");
	git("remote", "add", "origin", originRepo);
	const base = commit("release", "breaking");
	git("checkout", "-q", "-b", "main");
	const mainBreaking = commit("main breaking", "breaking");
	git("checkout", "-q", "-b", "additive", base);
	const mainAdditive = commit("main additive", "additive");
	git("checkout", "-q", "-b", "backport", base);
	const backport = commit("backport", "breaking");
	git("update-ref", "refs/remotes/origin/main", mainBreaking);
	git("branch", "-f", "main", mainAdditive);

	// Verify Resolve base for merge_group and candidate pushes (including multi-commit
	// batches, merge commits where HEAD^2 != merge-base, and missing origin/main ref).
	const ghEnv = join(apiRepo, ".github-env");
	const resolveBase = (env: Record<string, string>) => {
		writeFileSync(ghEnv, "");
		return Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step("Resolve base").run], {
			cwd: apiRepo,
			env: { ...process.env, GITHUB_ENV: ghEnv, ...env },
		});
	};
	const mg = resolveBase({ EVENT_NAME: "merge_group", MERGE_GROUP_BASE: base });
	assert.equal(mg.exitCode, 0, mg.stderr.toString());
	assert.equal(readFileSync(ghEnv, "utf8"), `BASE=${base}\n`);

	git("checkout", "-q", "-b", "candidate", mainBreaking);
	commit("pick 1", "additive");
	commit("pick 2", "additive");
	const candidatePushRun = resolveBase({ EVENT_NAME: "push", MERGE_GROUP_BASE: "" });
	assert.equal(candidatePushRun.exitCode, 0, candidatePushRun.stderr.toString());
	assert.equal(readFileSync(ghEnv, "utf8"), `BASE=${mainBreaking}\n`, "push uses merge-base with origin/main");

	// When refs/remotes/origin/main is missing, Resolve base fetches origin main.
	git("push", "-q", "origin", `${mainBreaking}:refs/heads/main`);
	git("update-ref", "-d", "refs/remotes/origin/main");
	const fetchedPushRun = resolveBase({ EVENT_NAME: "push", MERGE_GROUP_BASE: "" });
	assert.equal(fetchedPushRun.exitCode, 0, fetchedPushRun.stderr.toString());
	assert.equal(readFileSync(ghEnv, "utf8"), `BASE=${mainBreaking}\n`, "push fetches origin main when absent");

	assert.notEqual(
		resolveBase({ EVENT_NAME: "workflow_dispatch", MERGE_GROUP_BASE: "" }).exitCode,
		0,
		"unexpected event fails",
	);
	assert.notEqual(
		resolveBase({ EVENT_NAME: "merge_group", MERGE_GROUP_BASE: "not-a-sha" }).exitCode,
		0,
		"invalid merge_group base SHA fails",
	);

	const bin = join(apiRepo, ".bin");
	Bun.spawnSync(["mkdir", bin]);
	// `nix develop --command <cmd...>` runs the command; `just` prints its arguments.
	writeFileSync(join(bin, "nix"), '#!/usr/bin/env bash\nshift 2\nexec "$@"\n', { mode: 0o755 });
	// biome-ignore lint/suspicious/noTemplateCurlyInString: a shell expansion, not a template.
	writeFileSync(join(bin, "just"), '#!/usr/bin/env bash\necho "$*${API_DIFF_BASE:+ base=$API_DIFF_BASE}"\n', {
		mode: 0o755,
	});
	const output = join(apiRepo, ".output");
	const diff = (merge: () => void, ref = "refs/heads/release") => {
		git("checkout", "-q", "--detach", base);
		merge();
		writeFileSync(output, "");
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step("API diff").run], {
			cwd: apiRepo,
			env: { PATH: `${bin}:${process.env.PATH}`, REF: ref, BASE: base, GITHUB_OUTPUT: output },
		});
		assert.equal(run.exitCode, 0, run.stderr.toString());
		const ran = readFileSync(output, "utf8") === "ran=1\n";
		const printed = run.stdout.toString().trim().replace(` base=${base}`, " base=BASE");
		assert.equal(ran, printed !== "", "the step reports whether it ran, which keeps the report");
		return printed;
	};
	const merge = (head: string) => () => git("merge", "-q", "--no-ff", "-m", "merge", head);
	assert.equal(diff(merge(mainBreaking)), "api-diff base=BASE", "a cut in the breaking phase only reports");
	git("update-ref", "refs/remotes/origin/main", mainAdditive);
	assert.equal(diff(merge(mainAdditive)), "api-diff --deny base=BASE", "a cut in the additive phase denies");
	assert.equal(diff(merge(backport)), "api-diff --deny base=BASE", "a backport denies");
	assert.equal(
		diff(() => git("cherry-pick", mainBreaking)),
		"api-diff --deny base=BASE",
		"a single-parent group, even of main's change, denies",
	);
	// A main group or candidate diffs against the published releases, so it leaves the JS baseline on `release`.
	const onMain = (phase: string) => () => {
		writeFileSync(join(apiRepo, "version.json"), JSON.stringify({ phase }));
		git("commit", "-q", "-am", phase);
	};
	for (const ref of ["refs/heads/main", candidateRef]) {
		assert.equal(
			diff(onMain("additive"), ref),
			`api-diff --deny --changed=${base}`,
			`an additive ${ref} denies a break its diff can make`,
		);
		assert.equal(diff(onMain("breaking"), ref), "", `a breaking ${ref} skips the diff`);
	}
	assert.equal(
		diff(() => {
			git("rm", "-q", "version.json");
			git("commit", "-q", "-m", "none");
		}),
		"api-diff --deny base=BASE",
		"a release group before the first shared cut has no version.json and denies",
	);
	const badRef = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step("API diff").run], {
		cwd: apiRepo,
		env: { PATH: `${bin}:${process.env.PATH}`, REF: "refs/heads/other", BASE: base, GITHUB_OUTPUT: output },
	});
	assert.notEqual(badRef.exitCode, 0, "API diff rejects an unexpected ref");
} finally {
	rmSync(apiRepo, { recursive: true, force: true });
	rmSync(originRepo, { recursive: true, force: true });
}

// Every other workflow stays out of pull requests and main's merge groups:
// agents run checks locally, and optional checks run nightly on main.
const files = (await readdir(".github/workflows")).filter((file) => file.endsWith(".yml"));
for (const file of files) {
	const name = file.replace(/\.yml$/, "");
	if (["queue", "queue-pr"].includes(name)) continue;
	const config = await workflow(name);
	assert.equal(config.on.merge_group, undefined, `${file} must not run in the merge queue`);
	assert.equal(config.on.pull_request, undefined, `${file} must not check pull requests`);
	for (const [id, job] of Object.entries(config.jobs ?? {})) {
		if (JSON.stringify(job).includes("APP_PRIVATE_KEY")) {
			// `bot` holds only the key; `publish`, for release refs alone, also
			// holds it for jobs that need it beside a registry credential.
			assert.ok(
				["bot", "publish"].includes((job as { environment?: string }).environment ?? ""),
				`${file}/${id} must scope the bot key`,
			);
		}
	}
}

const dependabot = await workflow("dependabot");
const request = dependabot.jobs["request-landing"];
const classifyIndex = request.steps.findIndex((step: { id?: string }) => step.id === "classify");
const tokenIndex = request.steps.findIndex((step: { name?: string }) => step.name === "Generate moq-bot token");
const enqueueIndex = request.steps.findIndex((step: { name?: string }) => step.name === "Request checked landing");
assert.ok(classifyIndex >= 0 && tokenIndex > classifyIndex && enqueueIndex > tokenIndex);
const tokenStep = request.steps[tokenIndex];
const enqueue = request.steps[enqueueIndex];
assert.equal(tokenStep.if, "steps.classify.outputs.request_landing == 'true'");
assert.equal(tokenStep.with["permission-workflows"], undefined, "landing token must omit workflows permission");
assert.equal(enqueue.if, "steps.classify.outputs.request_landing == 'true'");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(enqueue.env.PR_HEAD, "${{ github.event.pull_request.head.sha }}");
assert.ok(enqueue.run.includes('quest merge "$PR_URL" --land "$PR_HEAD"'));
// Requesting a landing only enqueues the pinned head; the queue and its watcher do the rest.
assert.ok(!enqueue.run.includes("quest land"), "Dependabot must not run the land daemons' commands");
assert.ok(!JSON.stringify(request).includes("gh pr merge"));
for (const checkout of request.steps.filter((step: { uses?: string }) => step.uses?.startsWith("actions/checkout@"))) {
	assert.equal(checkout.with?.ref, "main", "Dependabot must only check out main");
}

// Platform runs its native suites over every package, and Nightly runs it on main.
assert.deepEqual(Object.keys(platform.jobs).sort(), ["macos", "post", "windows"]);
assert.equal(nightly.jobs.platform.uses, "./.github/workflows/platform.yml");
assert.deepEqual(platform.on.push.branches, ["release"]);

// Only release checks can turn Nightly or Weekly release red.
const signal = await workflow("nightly-signal");
const weekly = await workflow("weekly");
for (const [caller, names] of [
	[signal, ["runner-vm", "ietf-conformance"]],
	[weekly, ["oss-scanner", "quic-interop", "kani"]],
] as const) {
	for (const name of names) {
		assert.ok(caller.jobs[name]);
		assert.equal(nightly.jobs[name], undefined);
		assert.equal(weeklyRelease.jobs[name], undefined);
	}
}
assert.equal(weeklyRelease.jobs["api-diff"].uses, "./.github/workflows/api-diff.yml");
assert.equal(signal.jobs.android.with.emulator, true);
assert.equal(nightly.jobs.android.with?.emulator ?? false, false);
assert.equal(nightly.jobs["release-moq-sh"].with["dry-run"], true);
assert.equal(nightly.jobs.tests.with.tier, "nightly");
assert.equal(weeklyRelease.jobs.tests.with.tier, "weekly-release");
assert.equal(weekly.jobs.tests.with.tier, "weekly");
const suites = await workflow("suite-tests");
const recipes = (tier: string) =>
	suites.jobs[tier].strategy.matrix.include.flatMap((lane: { recipe: string }) => lane.recipe.split(", "));
// Each tier's caller names a job, or its lanes would silently never run.
for (const [tier, job] of Object.entries<{ if: string }>(suites.jobs)) assert.equal(job.if, `inputs.tier == '${tier}'`);
// The release checks too slow for every night; the seeded sweeps also run nightly on fewer cases.
const releaseOnly = ["rs sweep", "rs tsan core", "rs tsan media", "rs tsan relay"];
const seeded = ["rs quic-sim", "test route-race", "test route-sweep"];
assert.deepEqual(recipes("weekly-release").sort(), [...releaseOnly, ...seeded].sort());
assert.ok(recipes("nightly").includes("test seed-smoke"));
assert.ok(recipes("nightly").includes("rs uring"));
for (const recipe of recipes("weekly")) {
	assert.ok(!recipes("nightly").includes(recipe) && !recipes("weekly-release").includes(recipe), recipe);
}
for (const name of ["x11", "android", "features"]) {
	assert.ok(
		Object.values(nightly.jobs).some(
			(job) => (job as { uses?: string }).uses === `./.github/workflows/${name}.yml`,
		),
		`nightly must call ${name}.yml`,
	);
}
// The Kotlin wrapper stages inside release-shared-ffi's Kotlin package job.
for (const job of ["release-swift-lib", "release-shared-ffi", "release-js"]) {
	assert.ok(nightly.jobs[job], `nightly must dry-run ${job}`);
}

// Release FFI only runs nightly and on tags, so it builds every platform.
const targets = JSON.parse(sharedFfi.jobs.native.with.targets);
assert.ok(targets.some((target: string) => target.includes("-apple-")));
assert.ok(targets.some((target: string) => target.includes("-windows-")));

// The feature matrix shares none of the queue's default-feature test artifacts, so
// it runs on a schedule, each shard of `just rs features` in exactly one tier.
const shards = /^\s*all=\(([^)]*)\)$/m.exec(readFileSync("rs/justfile", "utf8"))?.[1].split(" ");
assert.ok(shards, "rs/justfile's features recipe must list its shards as all=(...)");
assert.deepEqual(
	[nightly, weeklyRelease].flatMap((caller) => JSON.parse(caller.jobs.features.with.shards)),
	shards,
);
// The queue's Rust modules overlap only when both are set: the lanes, and the jobs to run them.
assert.equal(build.jobs.build.env.CHECK_PARALLEL_RUST, "1");
assert.equal(build.jobs.build.env.CHECK_JOBS, "6");
// Weekly release runs the whole gate over every package on a GitHub-hosted runner, on
// x86-64, which `main`'s arm64 queue never builds.
assert.equal(weeklyRelease.jobs.gate["runs-on"], "ubuntu-24.04");
// The exact command: `just gate -rs` would skip a module.
assert.match(weeklyRelease.jobs.gate.steps.at(-1).run, /^exec nix develop --command just gate$/m);
// It reads the Rust cache only: a read-write build of every package overflows the runner's disk.
const gateCache = weeklyRelease.jobs.gate.steps.find((step: { name?: string }) => step.name === "Rust cache");
assert.equal(gateCache.with.write, false);
assert.equal(weeklyRelease.jobs.gate.environment, undefined, "the gate must not get the cache-write key");
// Trusted async work takes the self-hosted `public-async` runners only on this repository's
// `main`; branch dispatches and forks stay hosted. They share the merge queue's build cache, so
// a job there runs only this tree, code its lock files pin, and moq's own releases, and neither
// publishes nor holds a secret. The runner group's allowlist names these same workflow files, so
// a new one changes there first (kixel-ai/dotfiles nixos/modules/ci-public-workflows.nix).
const asyncGuard = `github.ref == 'refs/heads/main' && github.repository == 'moq-dev/moq' && fromJSON('["self-hosted","public-async"]') || `;
const asyncWorkflows = new Set<string>();
for (const file of readdirSync(".github/workflows").filter((name) => name.endsWith(".yml"))) {
	const parsed = await workflow(file.slice(0, -".yml".length));
	for (const [id, job] of Object.entries<Record<string, unknown>>(parsed.jobs ?? {})) {
		if (!JSON.stringify(job["runs-on"] ?? "").includes("public-async")) continue;
		const name = `${file}:${id}`;
		asyncWorkflows.add(file);
		const runner = job["runs-on"] as string;
		const plain = runner.startsWith(`\${{ ${asyncGuard}'ubuntu-`);
		const matrix = runner.startsWith(`\${{ matrix.runner == 'ubuntu-24.04' && ${asyncGuard}matrix.runner || `);
		assert.ok(plain || matrix, `${name} must take public-async only on moq-dev/moq main`);
		assert.equal(job.environment, undefined, `${name} must hold no environment`);
		assert.ok(!JSON.stringify(job).includes("secrets."), `${name} must read no secret`);
		const granted = (job.permissions ?? parsed.permissions ?? {}) as Record<string, string>;
		for (const [scope, access] of Object.entries(granted)) {
			// The id-token reaches the Rust cache on hosted runs.
			assert.ok(access !== "write" || scope === "id-token", `${name} must not be granted ${scope}: write`);
		}
	}
}
assert.deepEqual(
	[...asyncWorkflows].sort(),
	["android", "ietf-conformance", "runner-vm", "suite-tests", "video"].map((name) => `${name}.yml`),
);
console.log("queue event policy passed");
