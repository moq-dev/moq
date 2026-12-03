// Main and release PRs land through GitHub's merge queue (queue.yml); no workflow checks a pull request.
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const platform = await workflow("platform");
const dart = await workflow("build-release-dart-ffi");
const nightly = await workflow("nightly");

function condition(expression: string, event: string, selected: boolean): unknown {
	const source = expression.replace(/^\$\{\{\s*|\s*\}\}$/g, "");
	const outputs = Object.fromEntries(
		["needed", "rs", "swift", "cpp", "obs", "moq_sh"].map((key) => [key, String(selected)]),
	);
	return new Function("github", "needs", `return (${source});`)({ event_name: event }, { scope: { outputs } });
}

// No workflow lands around the merge queue.
assert.equal(
	await Bun.file(".github/workflows/land.yml").exists(),
	false,
	"no workflow may land around the merge queue",
);

// Queue is the one merge group build: the main and release rulesets require the
// `Merge queue / CI` context, which queue-pr.yml reports (skipped) on their PRs and the build below
// reports from the merge queue, on the host's runner, without secrets.
const queue = await workflow("queue");
// Inside the call, github.workflow is this name, which rust-cache's self-hosted guard requires.
assert.equal(queue.name, "Queue");
assert.deepEqual(Object.keys(queue.on), ["merge_group"], "a skipped job here would report on PRs and groups alike");
assert.deepEqual(queue.on.merge_group, { types: ["checks_requested"] });
assert.equal(queue.concurrency, undefined, "a cancelled group would report Merge queue / CI cancelled");
assert.deepEqual(queue.permissions, { contents: "read", actions: "read", packages: "read", "pull-requests": "read" });
assert.deepEqual(Object.keys(queue.jobs), ["build", "kind", "release", "release-checks", "release-blockers"]);
assert.equal(queue.jobs.build.name, "Merge queue");
assert.equal(
	queue.jobs.build.uses,
	"moq-dev/moq/.github/workflows/queue-build.yml@main",
	"the runner group admits only main's queue-build.yml",
);
assert.deepEqual(queue.jobs.build.permissions, { contents: "read" });
assert.equal(queue.jobs.build.secrets, undefined, "the merge queue build gets no secrets");
assert.ok(!JSON.stringify(queue.jobs.build).includes("secrets."), "ordinary CI gets no secrets");

// queue-pr.yml reports `Merge queue / CI` skipped on main PRs, and on a dispatched
// open main PR head, with nothing but `checks: write` and `pull-requests: read`.
const queuePr = await workflow("queue-pr");
assert.deepEqual(Object.keys(queuePr.on).sort(), ["pull_request", "workflow_dispatch"]);
assert.deepEqual(queuePr.on.pull_request.branches, ["main", "release"]);
assert.ok(queuePr.on.pull_request.types.includes("edited"), "retargeting a PR must report the context");
assert.equal(queuePr.on.pull_request.paths, undefined, "the required context must always report");
assert.ok(queuePr.on.workflow_dispatch.inputs.sha.required);
assert.equal(queuePr.concurrency, undefined, "a cancelled pull request run would fail the required context");
assert.deepEqual(queuePr.permissions, { contents: "read" });
// A job's context is its name; queue.yml's call reports the build as `<caller> / <job>`.
const build = await workflow("queue-build");
const context = `${queue.jobs.build.name} / ${build.jobs.build.name}`;
assert.deepEqual(Object.keys(queuePr.jobs), ["merge-queue", "release-checks", "release-blockers"]);
const reportJob = queuePr.jobs["merge-queue"];
assert.equal(reportJob.name, context);
assert.equal(reportJob.if, "github.event_name == 'workflow_dispatch'", "it must skip on a pull request");
assert.deepEqual(reportJob.permissions, { checks: "write", "pull-requests": "read" });
assert.equal(reportJob.steps.length, 1, "the report checks nothing out and runs no code from a PR");
assert.equal(reportJob.steps[0].env.CONTEXT, context);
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
	for (const [sha, contexts] of [
		[mainHead, [context]],
		[releaseHead, [context, "Release checks", "Release blockers / Quest"]],
		["b".repeat(40), []],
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
			},
		});
		assert.equal(run.exitCode === 0, contexts.length > 0, `at ${sha} exit`);
		const posted = readFileSync(args, "utf8").split("\n");
		assert.deepEqual(
			posted.filter((arg) => arg.startsWith("name=")),
			contexts.map((name) => `name=${name}`),
		);
		assert.equal(posted.filter((arg) => arg === `head_sha=${sha}`).length, contexts.length);
		assert.equal(posted.filter((arg) => arg === "conclusion=skipped").length, contexts.length);
	}
} finally {
	rmSync(dispatchStub, { recursive: true, force: true });
}

// queue-build.yml is the build queue.yml calls at main. It builds
// only in the merge queue, on the host's runner, read-only and without secrets.
assert.deepEqual(Object.keys(build.on), ["workflow_call"]);
assert.deepEqual(build.permissions, { contents: "read" });
assert.deepEqual(Object.keys(build.jobs), ["build"]);
assert.equal(build.jobs.build.name, "CI");
assert.equal(build.jobs.build.if, "github.event_name == 'merge_group'");
assert.deepEqual(build.jobs.build["runs-on"], ["self-hosted", "moq-queue"]);
assert.equal(build.jobs.build.permissions, undefined, "the build keeps the workflow's read-only token");
assert.equal(build.jobs.build["timeout-minutes"], 80);
assert.ok(!JSON.stringify(build).includes("secrets."), "the host receives only the read-only job token");
const buildCheckout = build.jobs.build.steps.find((step: { uses?: string }) =>
	step.uses?.startsWith("actions/checkout@"),
);
assert.equal(buildCheckout.with["persist-credentials"], false);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(build.jobs.build.env.BASE, "${{ github.event.merge_group.base_sha }}");
const ci = build.jobs.build.steps.find((step: { name?: string }) => step.name === "Check");
assert.equal(ci.if, undefined, "release runs ordinary CI too");
assert.match(ci.run, /^exec nix develop --command just ci "\$BASE"$/m);
const gate = await workflow("suite-gate");
assert.match(gate.jobs.gate.steps.at(-1).run, /^exec nix develop --command just gate$/m);
assert.equal(gate.on.workflow_call.inputs.release.default, false);
assert.equal(gate.jobs.authorize.if, "inputs.release");
assert.equal(gate.jobs.authorize["runs-on"], "ubuntu-latest");
assert.equal(gate.jobs.gate.needs, "authorize");
assert.ok(gate.jobs.gate.if.includes("needs.authorize.result == 'success'"));
assert.ok(gate.jobs.gate["runs-on"].includes('["self-hosted","moq-queue"]'));
assert.ok(gate.jobs.gate["runs-on"].includes('["ubuntu-24.04-arm"]'));
assert.equal(
	gate.jobs.gate.steps.find((step: { uses?: string }) => step.uses === "./.github/actions/nix").if,
	"runner.environment == 'github-hosted'",
);

const release = "github.event.merge_group.base_ref == 'refs/heads/release'";
assert.equal(queue.jobs.kind.if, release);
assert.equal(queue.jobs.release.needs, "kind");
assert.equal(queue.jobs.release.uses, "moq-dev/moq/.github/workflows/release-checks.yml@main");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(queue.jobs.release.with.sha, "${{ github.event.merge_group.head_sha }}");
assert.equal(queue.jobs["release-checks"].name, queuePr.jobs["release-checks"].name);
assert.equal(queue.jobs["release-checks"].needs, "release");
assert.ok(queue.jobs["release-checks"].if.includes(release));
assert.ok(queue.jobs["release-checks"].if.includes("always()"));
assert.equal(queue.jobs["release-checks"].steps[0].run, 'test "$RESULT" = success');
assert.deepEqual(queue.jobs["release-blockers"].needs, ["build", "release-checks"]);
assert.equal(queue.jobs["release-blockers"].if, release);
const blockers = await workflow("release-blockers");
assert.equal(
	`${queue.jobs["release-blockers"].name} / ${blockers.jobs.check.name}`,
	queuePr.jobs["release-blockers"].name,
);
assert.match(blockers.jobs.check.steps.at(-1).run, /quest -- check --release$/);

const api = await workflow("api-diff");
const mode = api.jobs.diff.steps.find((step: { id?: string }) => step.id === "mode");
const apiRepo = mkdtempSync(join(tmpdir(), "moq-release-api-diff-"));
try {
	for (const [kind, phase, options] of [
		["nightly", "api", ["skip=1", "deny=--deny"]],
		["nightly", "additive", ["deny=--deny"]],
		["promotion", "api", []],
		["promotion", "additive", ["deny=--deny"]],
		["backport", "api", ["deny=--deny"]],
		["release-plz", "wire", ["deny=--deny"]],
		["unexpected", "api", null],
	] as const) {
		writeFileSync(join(apiRepo, "version.json"), JSON.stringify({ phase }));
		const output = join(apiRepo, "output");
		writeFileSync(output, "");
		const run = Bun.spawnSync(["bash", "-euo", "pipefail", "-c", mode.run], {
			cwd: apiRepo,
			env: { ...process.env, KIND: kind, GITHUB_OUTPUT: output },
		});
		assert.equal(run.exitCode === 0, options !== null, `${kind}/${phase}`);
		if (options) assert.deepEqual(readFileSync(output, "utf8").trim().split("\n").filter(Boolean), [...options]);
	}
} finally {
	rmSync(apiRepo, { recursive: true, force: true });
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
const enqueue = request.steps.find((step: { name?: string }) => step.name === "Request checked landing");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(enqueue.env.PR_HEAD, "${{ github.event.pull_request.head.sha }}");
assert.ok(enqueue.run.includes('quest merge "$PR_URL" --land "$PR_HEAD"'));
// Requesting a landing only enqueues the pinned head; the queue and its watcher do the rest.
assert.ok(!enqueue.run.includes("quest land"), "Dependabot must not run the land daemons' commands");
assert.ok(!JSON.stringify(request).includes("gh pr merge"));

// Platform runs its native suites over every package, and Nightly runs it on main.
assert.deepEqual(Object.keys(platform.jobs).sort(), ["macos", "scope", "windows"]);
// The selector runs before any toolchain, through the same query as the merge queue.
assert.equal(platform.jobs.scope.steps.at(-1).run, 'just ci-select-platform --all >> "$GITHUB_OUTPUT"');
for (const job of [platform.jobs.macos, platform.jobs.windows]) {
	assert.equal(condition(job.if, "schedule", false), false);
	assert.equal(condition(job.if, "schedule", true), true);
}
assert.equal(nightly.jobs.platform.uses, "./.github/workflows/platform.yml");
assert.deepEqual(platform.on.push.branches, ["release"]);

// Nightly covers what the merge queue skips.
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

// Release Dart FFI only runs nightly and on tags, so it packages every platform.
const targets = JSON.parse(dart.jobs.ffi.with.targets);
assert.ok(targets.some((target: string) => target.includes("-apple-")));
assert.ok(targets.some((target: string) => target.includes("-windows-")));

// The feature matrix shares none of the queue's default-feature test artifacts, so
// it runs nightly.
const features = await workflow("features");
// One job per shard of `just rs features`, so none is left out of CI.
const shards = /^\s*all=\(([^)]*)\)$/m.exec(readFileSync("rs/justfile", "utf8"))?.[1].split(" ");
assert.ok(shards, "rs/justfile's features recipe must list its shards as all=(...)");
assert.deepEqual(
	features.jobs.features.strategy.matrix.recipe,
	shards.map((shard) => `rs features ${shard}`),
);
// Nightly runs the whole gate over every package on a GitHub-hosted runner.
// The exact command: `just gate -rs` would skip a module.
assert.equal(nightly.jobs.gate.uses, "./.github/workflows/suite-gate.yml");
// It reads the Rust cache only: a read-write build of every package overflows the runner's disk.
const gateCache = gate.jobs.gate.steps.find((step: { name?: string }) => step.name === "Rust cache");
assert.equal(gateCache.with.write, false);
assert.equal(gate.jobs.gate.environment, undefined, "the gate must not get the cache-write key");
// Public async work runs on GitHub's runners; only the merge queue is self-hosted.
for (const [id, job] of Object.entries(nightly.jobs)) {
	const runner = JSON.stringify((job as { "runs-on"?: unknown })["runs-on"] ?? "");
	assert.ok(!runner.includes("self-hosted"), `nightly ${id} must run on a GitHub-hosted runner`);
}

// The candidate call graph carries the authorized SHA to every checkout, contains
// only read permissions, and never names an interop or publishing workflow.
const suites = await workflow("release-checks");
assert.equal(suites.on.workflow_call.inputs.sha.required, true);
assert.equal(suites.jobs.gate.uses, "moq-dev/moq/.github/workflows/suite-gate.yml@main");
assert.equal(suites.jobs.gate.with.release, true);
assert.equal(suites.jobs.gate.secrets, undefined);
assert.equal(suites.jobs.android.with.emulator, false);
assert.equal(suites.jobs.tests.with.signal, undefined);
assert.equal(suites.jobs["wire-compat"].uses, "./.github/workflows/suite-wire-compat.yml");
for (const name of ["tests", "media-firefox", "native", "proofs", "features", "platform", "wire-compat"]) {
	assert.equal(suites.jobs[name].uses, nightly.jobs[name].uses, name);
}
const checked = new Set<string>();
async function checkCallGraph(name: string, ancestors: string[]) {
	assert.ok(!ancestors.includes(name), `reusable workflow cycle at ${name}`);
	if (checked.has(name)) return;
	checked.add(name);
	assert.ok(!/(interop|^publish-)/.test(name), name);
	const config = await workflow(name);
	assert.ok(!Object.values(config.permissions ?? {}).includes("write"), name);
	for (const job of Object.values(config.jobs) as {
		uses?: string;
		with?: { sha?: string };
		permissions?: Record<string, string>;
		steps?: { uses?: string; with?: { ref?: string } }[];
	}[]) {
		assert.ok(!Object.values(job.permissions ?? {}).includes("write"), name);
		if (job.uses) {
			const child =
				/^(?:\.\/\.github\/workflows\/(.+)\.yml|moq-dev\/moq\/\.github\/workflows\/(.+)\.yml@main)$/.exec(
					job.uses,
				);
			assert.ok(child, job.uses);
			assert.ok(job.with?.sha?.includes("inputs.sha"), name);
			await checkCallGraph(child[1] ?? child[2], [...ancestors, name]);
		}
		for (const step of job.steps ?? []) {
			if (step.uses?.startsWith("actions/checkout@")) assert.ok(step.with?.ref?.includes("inputs.sha"), name);
		}
	}
}
await checkCallGraph("release-checks", []);
assert.ok(checked.size < 50, "GitHub limits the number of reusable workflows per run");
const publishGate = await workflow("release-publish-gate");
assert.equal(publishGate.jobs.fresh.if, "needs.evidence.outputs.checked == 'false'");
assert.equal(publishGate.jobs.fresh.uses, "moq-dev/moq/.github/workflows/release-checks.yml@main");
assert.deepEqual(publishGate.jobs.blockers.needs, ["evidence", "fresh"]);
assert.ok(publishGate.jobs.blockers.if.includes("needs.fresh.result == 'success'"));
assert.ok(publishGate.jobs.blockers.if.includes("needs.evidence.outputs.checked == 'true'"));

// Run the publisher's authorization step against protected refs with real
// ancestry and fixture check results from the GitHub API.
mkdirSync(".tmp", { recursive: true });
const evidenceRepo = mkdtempSync(".tmp/release-evidence-");
try {
	const root = join(process.cwd(), evidenceRepo);
	const remote = join(root, "moq-dev", "moq");
	mkdirSync(remote, { recursive: true });
	const git = (...args: string[]) => {
		const result = Bun.spawnSync([
			"git",
			"-C",
			remote,
			"-c",
			"core.hooksPath=/dev/null",
			"-c",
			"commit.gpgsign=false",
			"-c",
			"user.name=Fixture",
			"-c",
			"user.email=fixture@example.com",
			...args,
		]);
		assert.equal(result.exitCode, 0, result.stderr.toString());
		return result.stdout.toString().trim();
	};
	const commit = (name: string) => {
		git("commit", "--allow-empty", "-qm", name);
		return git("rev-parse", "HEAD");
	};
	git("init", "-qb", "main");
	const shared = commit("old release and main");
	git("branch", "release");
	const main = commit("main-only direct cut");
	git("checkout", "-q", "release");
	const releaseOnly = commit("landed queue candidate");
	git("checkout", "-qb", "candidate");
	const dropped = commit("discarded queue candidate");

	const cache = Bun.YAML.parse(await Bun.file(".github/actions/rust-cache/action.yml").text());
	const cacheGuard = cache.runs.steps[0].run;
	git("update-ref", "refs/remotes/origin/main", main);
	for (const [sha, releaseGate, event, expected] of [
		[main, "true", "workflow_dispatch", true],
		[main, "false", "workflow_dispatch", false],
		[releaseOnly, "true", "workflow_dispatch", false],
		[main, "true", "merge_group", false],
	] as const) {
		git("checkout", "-q", "--detach", sha);
		const result = Bun.spawnSync(["bash", "-euo", "pipefail", "-c", cacheGuard], {
			cwd: remote,
			env: {
				...process.env,
				BASH_ENV: "",
				GITHUB_REPOSITORY: "moq-dev/moq",
				GITHUB_EVENT_NAME: event,
				RELEASE_GATE: releaseGate,
			},
		});
		assert.equal(result.exitCode === 0, expected, result.stderr.toString());
	}

	const gateScript = gate.jobs.authorize.steps[0].run;
	for (const [event, repository, base, ref, sha, head, expected] of [
		["workflow_dispatch", "moq-dev/moq", "", "refs/tags/v1", main, dropped, true],
		["workflow_dispatch", "moq-dev/moq", "", "refs/tags/v1", releaseOnly, releaseOnly, false],
		["workflow_dispatch", "moq-dev/moq", "", "refs/tags/v1", dropped, dropped, false],
		["workflow_dispatch", "fork/moq", "", "refs/tags/v1", main, main, false],
		[
			"merge_group",
			"moq-dev/moq",
			"refs/heads/release",
			"refs/heads/gh-readonly-queue/release/pr-1",
			dropped,
			dropped,
			true,
		],
		[
			"merge_group",
			"moq-dev/moq",
			"refs/heads/release",
			"refs/heads/gh-readonly-queue/release/pr-1",
			main,
			dropped,
			false,
		],
		["merge_group", "moq-dev/moq", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-1", main, main, false],
	] as const) {
		const result = Bun.spawnSync(["bash", "-euo", "pipefail", "-c", gateScript], {
			env: {
				...process.env,
				BASH_ENV: "",
				GITHUB_SERVER_URL: root,
				GITHUB_REPOSITORY: repository,
				GITHUB_EVENT_NAME: event,
				GITHUB_REF: ref,
				GITHUB_SHA: head,
				RUNNER_TEMP: mkdtempSync(join(root, "gate-")),
				QUEUE_BASE: base,
				QUEUE_HEAD: head,
				SHA: sha,
			},
		});
		assert.equal(result.exitCode === 0, expected, result.stderr.toString());
	}

	const bin = join(root, "bin");
	mkdirSync(bin);
	writeFileSync(
		join(bin, "gh"),
		`#!/usr/bin/env bash
set -euo pipefail
test "$1" = api
metric=checks
if [[ "$2" == *'/actions/runs/'* ]]; then metric=run; fi
while [[ "$1" != --jq ]]; do shift; done
jq -r "$2" "$FIXTURE/$metric.json"
`,
		{ mode: 0o755 },
	);

	for (const [sha, conclusion, branch, app, expected] of [
		[releaseOnly, "success", "release", "github-actions", "true"],
		[releaseOnly, "failure", "release", "github-actions", null],
		[releaseOnly, "cancelled", "release", "github-actions", null],
		[releaseOnly, "success", "main", "github-actions", null],
		[releaseOnly, "success", "release", "another-app", null],
		[dropped, "success", "release", "github-actions", null],
		[main, "success", "release", "github-actions", "false"],
		[shared, "skipped", "release", "github-actions", "false"],
	] as const) {
		writeFileSync(
			join(root, "checks.json"),
			JSON.stringify({
				check_runs: [
					{
						name: "Release checks",
						conclusion,
						head_sha: sha,
						app: { slug: app },
						details_url: "https://github.com/o/r/actions/runs/12/job/34",
					},
				],
			}),
		);
		writeFileSync(
			join(root, "run.json"),
			JSON.stringify({
				event: "merge_group",
				path: ".github/workflows/queue.yml",
				head_sha: sha,
				head_branch: `gh-readonly-queue/${branch}/pr-1`,
				repository: { full_name: "moq-dev/moq" },
			}),
		);
		const temp = mkdtempSync(join(root, "runner-"));
		const output = join(temp, "output");
		writeFileSync(output, "");
		const result = Bun.spawnSync(["bash", "-euo", "pipefail", "-c", publishGate.jobs.evidence.steps[0].run], {
			env: {
				...process.env,
				PATH: `${bin}:${process.env.PATH}`,
				BASH_ENV: "",
				GITHUB_SERVER_URL: root,
				GITHUB_REPOSITORY: "moq-dev/moq",
				GITHUB_OUTPUT: output,
				RUNNER_TEMP: temp,
				FIXTURE: root,
				SHA: sha,
			},
		});
		assert.equal(result.exitCode === 0, expected !== null, result.stderr.toString());
		const values = readFileSync(output, "utf8");
		if (expected !== null) assert.equal(values, `sha=${sha}\nchecked=${expected}\n`);
		else assert.ok(!values.includes("checked="), values);
	}
} finally {
	rmSync(evidenceRepo, { recursive: true, force: true });
}

console.log("queue event policy passed");
