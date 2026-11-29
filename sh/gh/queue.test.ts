// Main PRs land through GitHub's merge queue (queue.yml); release PRs retain their own checks.
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const check = await workflow("check");
const gate = await workflow("release-gate");
const platform = await workflow("platform");
const dart = await workflow("release-dart-ffi");
const nightly = await workflow("nightly");

function condition(
	expression: string,
	event: string,
	base: string,
	selected = true,
	action = "opened",
	draft = false,
): unknown {
	const source = expression.replace(/^\$\{\{\s*|\s*\}\}$/g, "");
	const github = {
		event_name: event,
		base_ref: base,
		event: { action, pull_request: { draft, base: { sha: "base-sha" } } },
	};
	const outputs = Object.fromEntries(
		["needed", "rs", "swift", "cpp", "obs", "moq_sh"].map((key) => [key, String(selected)]),
	);
	return new Function("github", "needs", `return (${source});`)(github, { scope: { outputs } });
}

// Check is release admission only: main PRs land through the queue. Release
// keeps its full gate, including on drafts, and never builds on a close event.
assert.equal(check.on.merge_group, undefined);
assert.equal(check.on.pull_request.paths, undefined, "Check must select through the dispatcher");
assert.deepEqual(check.on.pull_request.branches, ["release"], "Check runs only for release PRs");
for (const action of [
	"opened",
	"synchronize",
	"reopened",
	"edited",
	"ready_for_review",
	"converted_to_draft",
	"closed",
]) {
	assert.ok(check.on.pull_request.types.includes(action), `${action} must trigger Check or cancel its previous run`);
	for (const draft of [false, true]) {
		assert.equal(
			condition(check.jobs.check.if, "pull_request", "release", true, action, draft),
			action !== "closed",
			`${action}, draft=${draft}`,
		);
	}
}
// Release selects and runs every package.
assert.equal(check.jobs.check.env, undefined);
const checkRuns = check.jobs.check.steps.filter((step: { run?: string }) => step.run?.includes("just ci"));
assert.ok(checkRuns.length >= 2);
for (const step of checkRuns) assert.match(step.run, /just ci(-select)? --all\b/, `${step.name} must run --all`);
// Check runs the whole gate in one job.
for (const step of check.jobs.check.steps)
	assert.equal(step.env?.CHECK_MODULES, undefined, `${step.name} sets CHECK_MODULES`);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(check.concurrency.group, "check-${{ github.event.pull_request.number }}");
assert.equal(check.concurrency["cancel-in-progress"], true);
assert.deepEqual(check.permissions, { contents: "read" });
assert.equal(check.jobs.check.permissions, undefined);
assert.equal(check.jobs.check.environment, undefined, "PRs must not enter a write-credential Environment");
const checkCheckout = check.jobs.check.steps.find((step: { uses?: string }) =>
	step.uses?.startsWith("actions/checkout@"),
);
assert.equal(checkCheckout.with["persist-credentials"], false);

// No workflow lands around the merge queue.
assert.equal(
	await Bun.file(".github/workflows/land.yml").exists(),
	false,
	"no workflow may land around the merge queue",
);

// Queue is the one merge group build: main's ruleset requires the `Queue`
// context, which queue-pr.yml reports (skipped) on main PRs and queue-build.yml
// posts from the merge queue, on the host's runner, without secrets.
const queue = await workflow("queue");
// Inside the call, github.workflow is this name, which rust-cache's self-hosted guard requires.
assert.equal(queue.name, "Queue");
assert.deepEqual(Object.keys(queue.on), ["merge_group"], "a skipped job here would report on PRs and groups alike");
assert.deepEqual(queue.on.merge_group, { types: ["checks_requested"] });
assert.equal(queue.concurrency, undefined, "a cancelled group would report Queue cancelled");
assert.deepEqual(queue.permissions, { contents: "read" });
assert.deepEqual(Object.keys(queue.jobs), ["build"]);
assert.equal(queue.jobs.build.name, "Merge queue");
assert.equal(
	queue.jobs.build.uses,
	"moq-dev/moq/.github/workflows/queue-build.yml@main",
	"the runner group admits only main's queue-build.yml",
);
assert.deepEqual(
	queue.jobs.build.permissions,
	{ contents: "read", checks: "write" },
	"the call grants only what the report needs",
);
assert.equal(queue.jobs.build.secrets, undefined, "the merge queue build gets no secrets");
assert.ok(!JSON.stringify(queue).includes("secrets."), "the merge queue build gets no secrets");

// queue-pr.yml reports `Queue` and `Merge queue / CI` skipped on main PRs,
// and on a dispatched open main PR head, with nothing but `checks: write` and
// `pull-requests: read`. Both until main's ruleset moves from `Queue` to the
// build job's own context, so every open PR head carries it at the switch.
const queuePr = await workflow("queue-pr");
assert.deepEqual(Object.keys(queuePr.on).sort(), ["pull_request", "workflow_dispatch"]);
assert.deepEqual(queuePr.on.pull_request.branches, ["main"]);
assert.ok(queuePr.on.pull_request.types.includes("edited"), "retargeting to main must report the context");
assert.equal(queuePr.on.pull_request.paths, undefined, "the required context must always report");
assert.ok(queuePr.on.workflow_dispatch.inputs.sha.required);
assert.equal(queuePr.concurrency, undefined, "a cancelled pull request run would fail the required context");
assert.deepEqual(queuePr.permissions, { contents: "read" });
// A job's context is its name; queue.yml's call reports the build as `<caller> / <job>`.
const build = await workflow("queue-build");
const contexts = { queue: "Queue", "merge-queue": `${queue.jobs.build.name} / ${build.jobs.build.name}` };
assert.deepEqual(Object.keys(queuePr.jobs), Object.keys(contexts));
for (const [id, context] of Object.entries(contexts)) {
	const job = queuePr.jobs[id];
	assert.equal(job.name, context);
	assert.equal(job.if, "github.event_name == 'workflow_dispatch'", `${id} must skip on a pull request`);
	assert.deepEqual(job.permissions, { checks: "write", "pull-requests": "read" });
	assert.equal(job.steps.length, 1, "the report checks nothing out and runs no code from a PR");
	assert.equal(job.steps[0].env.CONTEXT, context);
	// The steps differ only in CONTEXT, so running Queue's below covers both.
	const { CONTEXT: _, ...env } = job.steps[0].env;
	const { CONTEXT: __, ...queueEnv } = queuePr.jobs.queue.steps[0].env;
	assert.deepEqual(
		{ ...job.steps[0], env },
		{ ...queuePr.jobs.queue.steps[0], env: queueEnv },
		`${id} must report as Queue does`,
	);
}
// A dispatch posts its context only on an open main PR's head, never on a merge group's commit.
const dispatchStub = mkdtempSync(join(tmpdir(), "moq-queue-dispatch-"));
try {
	const head = "a".repeat(40);
	const pulls = join(dispatchStub, "pulls.json");
	writeFileSync(pulls, JSON.stringify([{ number: 1, head: { sha: head } }]));
	// The stub answers the open-PR listing from the fixture through the step's own filter.
	writeFileSync(
		join(dispatchStub, "gh"),
		'#!/usr/bin/env bash\nprintf "%s\\n" "$@" >> "$GH_ARGS"\n[[ "$*" == *"/pulls?state=open&base=main&"* ]] || exit 0\nwhile [[ "$1" != --jq ]]; do shift; done\njq -r "$2" "$GH_PULLS"\n',
		{ mode: 0o755 },
	);
	for (const context of Object.values(contexts)) {
		for (const [sha, posts] of [
			[head, true],
			["b".repeat(40), false],
		] as const) {
			const args = join(dispatchStub, "args");
			rmSync(args, { force: true });
			const run = Bun.spawnSync(
				["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", queuePr.jobs.queue.steps[0].run],
				{
					env: {
						PATH: `${dispatchStub}:${process.env.PATH}`,
						GH_ARGS: args,
						GH_PULLS: pulls,
						REPO: "o/r",
						SHA: sha,
						CONTEXT: context,
					},
				},
			);
			assert.equal(run.exitCode === 0, posts, `${context} at ${sha} exit`);
			const posted = readFileSync(args, "utf8").split("\n");
			assert.equal(posted.includes("repos/o/r/check-runs"), posts, `${context} at ${sha} posts`);
			if (posts) {
				for (const arg of [`name=${context}`, `head_sha=${sha}`, "conclusion=skipped"])
					assert.ok(posted.includes(arg), `${context} posts ${arg}`);
			}
		}
	}
} finally {
	rmSync(dispatchStub, { recursive: true, force: true });
}

// queue-build.yml is the build queue.yml calls at main, which the moq-queue
// runner group admits beside Nightly. Only that call runs it, and it builds
// only in the merge queue, on the host's runner, read-only and without secrets.
assert.deepEqual(Object.keys(build.on), ["workflow_call"]);
assert.deepEqual(build.permissions, { contents: "read" });
assert.deepEqual(Object.keys(build.jobs), ["build", "report"]);
assert.equal(build.jobs.build.name, "CI");
assert.equal(build.jobs.build.if, "github.event_name == 'merge_group'");
assert.deepEqual(build.jobs.build["runs-on"], ["self-hosted", "moq-queue"]);
assert.equal(build.jobs.build.permissions, undefined, "the build keeps the workflow's read-only token");
assert.ok(build.jobs.build["timeout-minutes"] < 90, "a hung build must report before the queue's 90-minute timeout");
assert.ok(!JSON.stringify(build).includes("secrets."), "the merge queue build gets no secrets");
const buildCheckout = build.jobs.build.steps.find((step: { uses?: string }) =>
	step.uses?.startsWith("actions/checkout@"),
);
assert.equal(buildCheckout.with["persist-credentials"], false);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(build.jobs.build.env.BASE, "${{ github.event.merge_group.base_sha }}");
// The report posts `Queue` with the build's result, failed and cancelled builds
// included, and holds `checks: write` without running any of the group's code.
const report = build.jobs.report;
assert.equal(report.needs, "build");
assert.equal(report.if, "always() && github.event_name == 'merge_group'");
assert.deepEqual(report["runs-on"], ["self-hosted", "moq-queue"]);
assert.deepEqual(report.permissions, { checks: "write" });
assert.equal(report.steps.length, 1, "the report checks nothing out and runs no code from the group");
assert.equal(report.steps[0].uses, undefined);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(report.steps[0].env.RESULT, "${{ needs.build.result }}");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(report.steps[0].env.SHA, "${{ github.sha }}");
assert.match(report.steps[0].run, /-f name=Queue -f head_sha="\$SHA"/);
// Only a successful build posts a passing Queue; anything else fails the group.
const stub = mkdtempSync(join(tmpdir(), "moq-queue-report-"));
try {
	writeFileSync(join(stub, "gh"), '#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "$GH_ARGS"\n', { mode: 0o755 });
	for (const result of ["success", "failure", "cancelled", "skipped"]) {
		const args = join(stub, "args");
		rmSync(args, { force: true });
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", report.steps[0].run], {
			env: {
				PATH: `${stub}:${process.env.PATH}`,
				GH_ARGS: args,
				REPO: "o/r",
				SHA: "a".repeat(40),
				RESULT: result,
			},
		});
		assert.equal(run.exitCode === 0, result === "success", `${result} exit`);
		const posted = readFileSync(args, "utf8").split("\n");
		assert.ok(
			posted.includes(`conclusion=${result === "success" ? "success" : "failure"}`),
			`${result} conclusion`,
		);
	}
} finally {
	rmSync(stub, { recursive: true, force: true });
}

// A cancel or timeout signals only the step's process; exec makes that just, so
// the dispatcher hears it and prints what a hung lane waits on.
const gates = [build.jobs.build.steps, check.jobs.check.steps, nightly.jobs.gate.steps]
	.flat()
	.filter((step: { run?: string }) => /\bjust (ci|gate)\b(?!-)/.test(step.run ?? ""));
assert.equal(gates.length, 3);
for (const step of gates) assert.match(step.run, /^exec nix develop --command just (ci|gate)\b/m, step.name);

// Every other workflow stays out of main PRs and main's merge groups: optional
// checks run nightly on main, and on release PRs through the Release gate.
const files = (await readdir(".github/workflows")).filter((file) => file.endsWith(".yml"));
for (const file of files) {
	const name = file.replace(/\.yml$/, "");
	if (["check", "release-gate", "queue", "queue-pr"].includes(name)) continue;
	const config = await workflow(name);
	assert.equal(config.on.merge_group, undefined, `${file} must not run in the merge queue`);
	assert.equal(config.on.pull_request, undefined, `${file} must run on release PRs through release-gate.yml`);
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
const enqueue = request.steps.find((step: { name?: string }) => step.name === "Request checked landing");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(enqueue.env.PR_HEAD, "${{ github.event.pull_request.head.sha }}");
assert.ok(enqueue.run.includes('quest merge "$PR_URL" --land "$PR_HEAD"'));
// Requesting a landing only enqueues the pinned head; the queue and its watcher do the rest.
assert.ok(!enqueue.run.includes("quest land"), "Dependabot must not run the land daemons' commands");
assert.ok(!JSON.stringify(request).includes("gh pr merge"));

// Release PRs report one context for every optional workflow, retargeted PRs included.
assert.deepEqual(Object.keys(gate.on), ["pull_request"]);
assert.deepEqual(gate.on.pull_request.branches, ["release"]);
assert.equal(gate.on.pull_request.paths, undefined, "the required release PR context must always report");
assert.ok(gate.on.pull_request.types.includes("edited"), "retargeting to release must rerun");
assert.ok(gate.on.pull_request.types.includes("closed"), "closing must cancel an in-flight run");

const calls = Object.entries(gate.jobs).filter(([, job]) => (job as { uses?: string }).uses) as [
	string,
	{ uses: string; if: string },
][];
for (const [id, job] of calls) {
	const called = await workflow(job.uses.replace(/^\.\/\.github\/workflows\/|\.yml$/g, ""));
	assert.ok("workflow_call" in called.on, `${job.uses} must be callable`);
	assert.equal(
		id,
		job.uses.replace(/^\.\/\.github\/workflows\/|\.yml$/g, ""),
		`${id} must be named after its workflow`,
	);
}
// Every workflow that used to run on release PRs blocks a release now; the audio
// replays moved into `just ci`, which the release ruleset requires as Check.
assert.deepEqual(calls.map(([id]) => id).sort(), [
	"android",
	"api-diff",
	"c",
	"cpp",
	"features",
	"interop",
	"moq-sh",
	"obs",
	"oss-scanner",
	"platform",
	"release-dart",
	"release-dart-ffi",
	"release-go-ffi",
	"release-js",
	"release-kt-lib",
	"release-swift-lib",
	"runner-vm",
	"ts",
	"uring",
	"video",
	"x11",
]);

// Platform and Features select their own work; every other call runs when its filter matches.
const filters = Object.keys(Bun.YAML.parse(gate.jobs.scope.steps.at(-1).with.filters) as object);
const unfiltered = ["features", "platform"];
for (const [id, job] of calls) {
	if (unfiltered.includes(id)) {
		assert.equal(condition(job.if, "pull_request", "release"), true);
		assert.equal(condition(job.if, "pull_request", "release", true, "closed"), false);
		continue;
	}
	assert.equal(job.if, `needs.scope.outputs.${id} == 'true'`);
	assert.equal(gate.jobs.scope.outputs[id], `\${{ steps.filter.outputs.${id} }}`);
}
assert.deepEqual(
	filters.sort(),
	calls
		.map(([id]) => id)
		.filter((id) => !unfiltered.includes(id))
		.sort(),
);
assert.deepEqual(Object.keys(gate.jobs.scope.outputs).sort(), filters.sort());
// The REST file list stops at 3,000 files, so the filter diffs with git.
assert.equal(gate.jobs.scope.steps.at(-1).with.token, "");
assert.equal(gate.jobs.scope.steps[0].with["fetch-depth"], 0);

// The gate fails on any failure or cancellation, a failed scope included, and
// passes skipped workflows. It runs even in a cancelled run, so an `edited`
// rerun never leaves a skipped, passing context on the commit.
const release = gate.jobs.gate;
assert.equal(release.name, "Release gate");
assert.deepEqual(
	[...release.needs].sort(),
	Object.keys(gate.jobs)
		.filter((id) => id !== "gate")
		.sort(),
);
function verdict(expression: string, action: string, results: string[]): unknown {
	const source = expression
		.replace(/always\(\)/g, "true")
		.replace(/contains\(needs\.\*\.result, '(\w+)'\)/g, "results.includes('$1')");
	return new Function("github", "results", `return (${source});`)({ event: { action } }, results);
}
assert.equal(verdict(release.if, "synchronize", ["cancelled"]), true);
assert.equal(verdict(release.if, "closed", ["success"]), false);
const fail = release.steps.find((step: { run?: string }) => step.run === "exit 1");
for (const [results, failed] of [
	[["success", "skipped"], false],
	[["success", "failure"], true],
	[["skipped", "cancelled"], true],
] as const) {
	assert.equal(verdict(fail.if, "synchronize", [...results]), failed, `gate over ${results}`);
}

// Platform selects its native suites from the diff, and Nightly runs it on main.
assert.deepEqual(Object.keys(platform.jobs).sort(), ["macos", "scope", "windows"]);
// The selector runs before any toolchain, through the same query as Check.
assert.equal(platform.jobs.scope.steps.at(-1).run, 'just ci-select-platform "$CI_BASE" >> "$GITHUB_OUTPUT"');
for (const job of [platform.jobs.macos, platform.jobs.windows]) {
	assert.equal(condition(job.if, "pull_request", "release", false), false);
	assert.equal(condition(job.if, "pull_request", "release", true), true);
}
assert.equal(nightly.jobs.platform.uses, "./.github/workflows/platform.yml");
assert.deepEqual(platform.on.push.branches, ["release"]);

// Nightly covers what main PRs skip.
for (const name of ["x11", "android", "cpp", "audio-quality", "oss-scanner", "runner-vm", "features"]) {
	assert.ok(
		Object.values(nightly.jobs).some(
			(job) => (job as { uses?: string }).uses === `./.github/workflows/${name}.yml`,
		),
		`nightly must call ${name}.yml`,
	);
}
// The Kotlin wrapper stages inside release-shared-ffi's Kotlin package job.
for (const job of ["release-swift-lib", "release-shared-ffi", "release-dart", "release-js"]) {
	assert.ok(nightly.jobs[job], `nightly must dry-run ${job}`);
}

assert.deepEqual((await workflow("obs")).on.push.branches, ["release"]);

// Release Dart FFI only runs on release PRs and nightly, so it packages every platform.
const targets = JSON.parse(dart.jobs.plan.steps[0].env.ALL);
assert.ok(targets.some((target: string) => target.includes("-apple-")));
assert.ok(targets.some((target: string) => target.includes("-windows-")));

// The feature matrix shares none of the queue's default-feature test artifacts, but
// it must block a release.
const features = await workflow("features");
assert.deepEqual(features.jobs.features.strategy.matrix.recipe, ["rs features"]);
// Nightly runs the whole gate over every package on the queue's runners, on main's code alone.
// The exact command: `just gate -rs` would skip a module.
assert.match(nightly.jobs.gate.steps.at(-1).run, /^exec nix develop --command just gate$/m);
assert.deepEqual(nightly.jobs.gate["runs-on"], ["self-hosted", "moq-queue"]);
assert.equal(
	nightly.jobs.gate.if,
	"github.ref == 'refs/heads/main'",
	"gate runs only main's code on the queue's runners",
);
assert.ok(!/secrets\s*[.[]/.test(JSON.stringify(nightly.jobs.gate)), "a self-hosted Nightly job gets no secrets");
console.log("queue event policy passed");
