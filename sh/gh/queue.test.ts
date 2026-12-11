// Main and release PRs land through GitHub's merge queue (queue.yml); no workflow checks a pull request.
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const platform = await workflow("platform");
const dart = await workflow("release-dart-ffi");
const nightly = await workflow("nightly");

// No workflow lands around the merge queue.
assert.equal(
	await Bun.file(".github/workflows/land.yml").exists(),
	false,
	"no workflow may land around the merge queue",
);

// Queue is the one merge group build: the main and release rulesets require the
// `Merge queue / CI` context, which queue-pr.yml reports (skipped) on their PRs and the build below
// reports from the merge queue, on a `public` runner, without secrets.
const queue = await workflow("queue");
// Inside the call, github.workflow is this name, which rust-cache's self-hosted guard requires.
assert.equal(queue.name, "Queue");
assert.deepEqual(Object.keys(queue.on), ["merge_group"], "a skipped job here would report on PRs and groups alike");
assert.deepEqual(queue.on.merge_group, { types: ["checks_requested"] });
assert.equal(queue.concurrency, undefined, "a cancelled group would report Merge queue / CI cancelled");
assert.deepEqual(queue.permissions, { contents: "read" });
assert.deepEqual(Object.keys(queue.jobs), ["build"]);
assert.equal(queue.jobs.build.name, "Merge queue");
assert.equal(
	queue.jobs.build.uses,
	"moq-dev/moq/.github/workflows/queue-build.yml@main",
	"the `public` runner group admits this repository's queue-build.yml only at main",
);
assert.equal(queue.jobs.build.permissions, undefined, "the call inherits the read-only workflow token");
assert.equal(queue.jobs.build.secrets, undefined, "the merge queue build gets no secrets");
assert.ok(!JSON.stringify(queue).includes("secrets."), "the merge queue build gets no secrets");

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
assert.deepEqual(Object.keys(queuePr.jobs), ["merge-queue"]);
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
			},
		});
		assert.equal(run.exitCode === 0, posts, `at ${sha} exit`);
		const posted = readFileSync(args, "utf8").split("\n");
		assert.equal(posted.includes("repos/o/r/check-runs"), posts, `at ${sha} posts`);
		if (posts) {
			for (const arg of [`name=${context}`, `head_sha=${sha}`, "conclusion=skipped"])
				assert.ok(posted.includes(arg), `posts ${arg}`);
		}
	}
} finally {
	rmSync(dispatchStub, { recursive: true, force: true });
}

// queue-build.yml is the build queue.yml calls at main, the workflow the
// `public` runner group admits for this repository. Only that call runs it, and it builds
// only in the merge queue, on a `public` runner, read-only and without secrets.
assert.deepEqual(Object.keys(build.on), ["workflow_call"]);
assert.deepEqual(build.permissions, { contents: "read" });
assert.deepEqual(Object.keys(build.jobs), ["build"]);
assert.equal(build.jobs.build.name, "CI");
assert.equal(build.jobs.build.if, "github.repository == 'moq-dev/moq' && github.event_name == 'merge_group'");
assert.deepEqual(build.jobs.build["runs-on"], ["self-hosted", "public"]);
assert.equal(build.jobs.build.permissions, undefined, "the build keeps the workflow's read-only token");
// A hung build must report before the queue's timeout: 90 minutes on main, 240 on
// release, whose group runs every module and the API diff.
assert.equal(
	build.jobs.build["timeout-minutes"],
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	"${{ github.event.merge_group.base_ref == 'refs/heads/release' && 170 || 80 }}",
);
assert.ok(
	!JSON.stringify(build).includes("secrets."),
	"the merge queue build gets no secrets, only the read-only job token",
);
const buildCheckout = build.jobs.build.steps.find((step: { uses?: string }) =>
	step.uses?.startsWith("actions/checkout@"),
);
assert.equal(buildCheckout.with["persist-credentials"], false);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(build.jobs.build.env.BASE, "${{ github.event.merge_group.base_sha }}");
// A failed or cancelled build fails `Merge queue / CI` itself, so the group drops at once.
// A cancel or timeout signals only the step's process; exec makes that just, so
// the dispatcher hears it and prints what a hung lane waits on.
const gates = [build.jobs.build.steps, nightly.jobs.gate.steps]
	.flat()
	.filter((step: { run?: string }) => /\bjust (ci|gate|api-diff)\b(?!-)/.test(step.run ?? ""));
assert.equal(gates.length, 4);
for (const step of gates) assert.match(step.run, /^exec nix develop --command just (ci|gate|api-diff)\b/m, step.name);
// A main group checks its diff; a release group runs every module and refuses
// any break of the published API, unless it is a cut outside the additive phase.
const release = "github.event.merge_group.base_ref == 'refs/heads/release'";
const step = (name: string) => build.jobs.build.steps.find((s: { name?: string }) => s.name === name);
assert.equal(step("Check").if, release.replace("==", "!="));
assert.match(step("Check").run, /just ci "\$BASE"$/m);
assert.equal(step("Gate").if, release);
assert.match(step("Gate").run, /just gate$/m);
assert.equal(step("API diff").if, release);
assert.match(step("API diff").run, /^args=\(--deny\)$/m);
assert.match(step("API diff").run, /^exec nix develop --command just api-diff "\$\{args\[@\]\}"$/m);
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(step("API diff").env.API_DIFF_BASE, "${{ github.event.merge_group.base_sha }}");
// Run the step in a scratch repository: only a merge whose second parent is on
// main, outside the additive phase, drops --deny.
const apiRepo = mkdtempSync(join(tmpdir(), "moq-queue-api-diff-"));
try {
	const git = (...args: string[]) => {
		const run = Bun.spawnSync(
			["git", "-C", apiRepo, "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", ...args],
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
	const commit = (message: string, phase: string) => {
		writeFileSync(join(apiRepo, "version.json"), JSON.stringify({ phase, message }));
		git("add", "version.json");
		git("commit", "-q", "-m", message);
		return git("rev-parse", "HEAD");
	};
	git("init", "-q", "-b", "release");
	const base = commit("release", "breaking");
	git("checkout", "-q", "-b", "main");
	const mainBreaking = commit("main breaking", "breaking");
	git("checkout", "-q", "-b", "additive", base);
	const mainAdditive = commit("main additive", "additive");
	git("checkout", "-q", "-b", "backport", base);
	const backport = commit("backport", "breaking");
	git("update-ref", "refs/remotes/origin/main", mainBreaking);
	git("branch", "-f", "main", mainAdditive);
	const bin = join(apiRepo, ".bin");
	Bun.spawnSync(["mkdir", bin]);
	// `nix develop --command <cmd...>` runs the command; `just` prints its arguments.
	writeFileSync(join(bin, "nix"), '#!/usr/bin/env bash\nshift 2\nexec "$@"\n', { mode: 0o755 });
	writeFileSync(join(bin, "just"), '#!/usr/bin/env bash\necho "$*"\n', { mode: 0o755 });
	const diff = (merge: () => void) => {
		git("checkout", "-q", "--detach", base);
		merge();
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", step("API diff").run], {
			cwd: apiRepo,
			env: { PATH: `${bin}:${process.env.PATH}` },
		});
		assert.equal(run.exitCode, 0, run.stderr.toString());
		return run.stdout.toString().trim();
	};
	const merge = (head: string) => () => git("merge", "-q", "--no-ff", "-m", "merge", head);
	assert.equal(diff(merge(mainBreaking)), "api-diff", "a cut in the breaking phase only reports");
	git("update-ref", "refs/remotes/origin/main", mainAdditive);
	assert.equal(diff(merge(mainAdditive)), "api-diff --deny", "a cut in the additive phase denies");
	assert.equal(diff(merge(backport)), "api-diff --deny", "a backport denies");
	assert.equal(
		diff(() => git("cherry-pick", mainBreaking)),
		"api-diff --deny",
		"a single-parent group, even of main's change, denies",
	);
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
const classify = request.steps[0];
assert.equal(classify.id, "classify");
assert.equal(classify.name, "Classify pull request files");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(classify.env.GH_TOKEN, "${{ github.token }}");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(classify.env.PR_HEAD, "${{ github.event.pull_request.head.sha }}");
assert.ok(!classify.run.includes("gh pr view"), "classification must use pinned REST pagination, not gh pr view");
for (const later of request.steps.slice(1)) {
	assert.equal(
		later.if,
		"steps.classify.outputs.enqueue == 'true'",
		`${later.name ?? later.uses} must wait on classify`,
	);
}
const dependabotCheckout = request.steps.find((s: { uses?: string }) => s.uses?.startsWith("actions/checkout@"));
assert.equal(dependabotCheckout.with.ref, "main");
assert.equal(dependabotCheckout.with["persist-credentials"], false);
const enqueue = request.steps.find((step: { name?: string }) => step.name === "Request checked landing");
// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
assert.equal(enqueue.env.PR_HEAD, "${{ github.event.pull_request.head.sha }}");
assert.ok(enqueue.run.includes('quest merge "$PR_URL" --land "$PR_HEAD"'));
// Requesting a landing only enqueues the pinned head; the queue and its watcher do the rest.
assert.ok(!enqueue.run.includes("quest land"), "Dependabot must not run the land daemons' commands");
assert.ok(!JSON.stringify(request).includes("gh pr merge"));

// Exercise dependabot.yml's classification step across every branch with a stubbed `gh`.
const dependabotStub = mkdtempSync(join(tmpdir(), "moq-dependabot-classify-"));
try {
	const head = "d".repeat(40);
	const staleHead = "e".repeat(40);
	const prFile = join(dependabotStub, "pr.json");
	const pagesFile = join(dependabotStub, "pages.json");
	const outputFile = join(dependabotStub, "github-output");
	const argsFile = join(dependabotStub, "args");
	writeFileSync(
		join(dependabotStub, "gh"),
		[
			"#!/usr/bin/env bash",
			'printf "%s\\n" "$@" >> "$GH_ARGS"',
			'if [[ "$1" == "api" && "$2" == "repos/o/r/pulls/42" ]]; then',
			'  cat "$GH_PR"',
			"  exit 0",
			"fi",
			'if [[ "$1" == "api" && "$2" == "--paginate" && "$3" == "--slurp" && "$4" == "repos/o/r/pulls/42/files?per_page=100" ]]; then',
			'  cat "$GH_PAGES"',
			"  exit 0",
			"fi",
			'echo "unexpected gh args: $*" >&2',
			"exit 1",
		].join("\n"),
		{ mode: 0o755 },
	);
	const runClassify = (
		pr: { head: { sha: string }; changed_files: number },
		pages: Array<Array<{ filename: string; previous_filename?: string }>>,
	) => {
		writeFileSync(prFile, JSON.stringify(pr));
		writeFileSync(pagesFile, JSON.stringify(pages));
		writeFileSync(outputFile, "");
		rmSync(argsFile, { force: true });
		const run = Bun.spawnSync(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", classify.run], {
			env: {
				PATH: `${dependabotStub}:${process.env.PATH}`,
				GH_ARGS: argsFile,
				GH_PR: prFile,
				GH_PAGES: pagesFile,
				GITHUB_OUTPUT: outputFile,
				REPO: "o/r",
				PR_NUMBER: "42",
				PR_URL: "https://github.com/o/r/pull/42",
				PR_HEAD: head,
			},
		});
		return {
			exitCode: run.exitCode,
			stdout: run.stdout.toString(),
			stderr: run.stderr.toString(),
			output: readFileSync(outputFile, "utf8").trim(),
			args: readFileSync(argsFile, "utf8").split("\n"),
		};
	};

	// Normal multi-page update: enqueues.
	const normal = runClassify({ head: { sha: head }, changed_files: 3 }, [
		[{ filename: "Cargo.lock" }, { filename: "rs/Cargo.toml" }],
		[{ filename: "js/package.json" }],
	]);
	assert.equal(normal.exitCode, 0, normal.stderr);
	assert.equal(normal.output, "enqueue=true");

	// Workflow edit via filename: skips cleanly with writer-handoff notice.
	const workflowEdit = runClassify({ head: { sha: head }, changed_files: 1 }, [
		[{ filename: ".github/workflows/ci.yml" }],
	]);
	assert.equal(workflowEdit.exitCode, 0, workflowEdit.stderr);
	assert.equal(workflowEdit.output, "enqueue=false");
	assert.match(workflowEdit.stdout, /::notice::.*\.github\/workflows\//);
	assert.ok(workflowEdit.stdout.includes(`quest merge https://github.com/o/r/pull/42 --land ${head}`));

	// Workflow rename via previous_filename: also skips cleanly.
	const workflowRename = runClassify({ head: { sha: head }, changed_files: 1 }, [
		[{ filename: "docs/old.yml", previous_filename: ".github/workflows/old.yml" }],
	]);
	assert.equal(workflowRename.exitCode, 0, workflowRename.stderr);
	assert.equal(workflowRename.output, "enqueue=false");

	// Coupled smoke lock update via filename: fails closed.
	const smoke = runClassify({ head: { sha: head }, changed_files: 1 }, [[{ filename: "test/smoke/flake.lock" }]]);
	assert.notEqual(smoke.exitCode, 0);
	assert.equal(smoke.output, "");
	assert.match(smoke.stderr, /Smoke toolchain update workflow/);

	// Coupled smoke lock rename via previous_filename: fails closed.
	const smokeRename = runClassify({ head: { sha: head }, changed_files: 1 }, [
		[{ filename: "other.lock", previous_filename: "test/smoke/flake.lock" }],
	]);
	assert.notEqual(smokeRename.exitCode, 0);
	assert.equal(smokeRename.output, "");

	// Both smoke lock and workflow edit: smoke lock failure still wins.
	const smokeAndWorkflow = runClassify({ head: { sha: head }, changed_files: 2 }, [
		[{ filename: ".github/workflows/ci.yml" }, { filename: "test/smoke/flake.lock" }],
	]);
	assert.notEqual(smokeAndWorkflow.exitCode, 0);
	assert.equal(smokeAndWorkflow.output, "");

	// Stale PR head: fails closed before paginating files.
	const stale = runClassify({ head: { sha: staleHead }, changed_files: 1 }, [[{ filename: "Cargo.lock" }]]);
	assert.notEqual(stale.exitCode, 0);
	assert.equal(stale.output, "");
	assert.ok(!stale.args.includes("--paginate"), "stale head must fail before fetching files");

	// Truncated file list (returned count != changed_files): fails closed.
	const truncated = runClassify({ head: { sha: head }, changed_files: 3 }, [
		[{ filename: "Cargo.lock" }, { filename: "rs/Cargo.toml" }],
	]);
	assert.notEqual(truncated.exitCode, 0);
	assert.equal(truncated.output, "");
	assert.match(truncated.stderr, /changed file count mismatch/);
} finally {
	rmSync(dependabotStub, { recursive: true, force: true });
}

// Platform runs its native suites over every package, and Nightly runs it on main.
assert.deepEqual(Object.keys(platform.jobs).sort(), ["macos", "windows"]);
assert.equal(nightly.jobs.platform.uses, "./.github/workflows/platform.yml");
assert.deepEqual(platform.on.push.branches, ["release"]);

// Nightly covers what the merge queue skips.
for (const name of ["x11", "android", "cpp", "oss-scanner", "runner-vm", "features"]) {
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
assert.match(nightly.jobs.gate.steps.at(-1).run, /^exec nix develop --command just gate$/m);
// It reads the Rust cache only: a read-write build of every package overflows the runner's disk.
const gateCache = nightly.jobs.gate.steps.find((step: { name?: string }) => step.name === "Rust cache");
assert.equal(gateCache.with.write, false);
assert.equal(nightly.jobs.gate.environment, undefined, "the gate must not get the cache-write key");
// Public async work runs on GitHub's runners; only the merge queue is self-hosted.
for (const [id, job] of Object.entries(nightly.jobs)) {
	const runner = JSON.stringify((job as { "runs-on"?: unknown })["runs-on"] ?? "");
	assert.ok(!runner.includes("self-hosted"), `nightly ${id} must run on a GitHub-hosted runner`);
}
console.log("queue event policy passed");
