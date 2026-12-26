import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { coverage } from "./alert";

const workflow = Bun.YAML.parse(await Bun.file(".github/workflows/alert.yml").text());
const evaluate = new Function("github", "contains", "fromJSON", `return (${workflow.jobs.alert.if});`);
const watched = workflow.on.workflow_run.workflows as string[];
const condition = (run: { name: string; event: string; conclusion: string }) =>
	watched.includes(run.name) &&
	evaluate({ event: { workflow_run: run } }, (values: string[], value: string) => values.includes(value), JSON.parse);

for (const event of ["pull_request", "pull_request_target", "push", "schedule", "workflow_dispatch", "workflow_run"]) {
	test(`alert policy for ${event}`, () => {
		for (const conclusion of ["failure", "timed_out", "success", "cancelled", "skipped"]) {
			const publishers = [
				"Release FFI",
				"Release Go",
				"Release Swift Lib",
				"release-brew",
				"apt-repo",
				"rpm-repo",
			];
			for (const name of ["Release JS", "moq.sh", ...publishers]) {
				// A cancelled tag coordinator or package publisher means a dropped release.
				const queued =
					publishers.includes(name) && !(name === "Release Swift Lib" && event === "workflow_dispatch");
				const expected =
					!["pull_request", "pull_request_target"].includes(event) &&
					(["failure", "timed_out"].includes(conclusion) || (queued && conclusion === "cancelled"));
				expect(condition({ name, event, conclusion })).toBe(expected);
			}
		}
	});
}

test("cron workflows only alert on scheduled failures, or a job left queued on public-async", async () => {
	const routed = ["Nightly", "Nightly signal", "Video", "Weekly release"];
	for await (const file of new Bun.Glob(".github/workflows/*.yml").scan()) {
		const config = Bun.YAML.parse(await Bun.file(file).text());
		if (!config.on?.schedule) continue;
		for (const event of ["schedule", "workflow_dispatch", "pull_request"]) {
			for (const conclusion of ["failure", "timed_out", "success", "cancelled", "skipped"]) {
				expect(condition({ name: config.name, event, conclusion })).toBe(
					event === "schedule" &&
						(["failure", "timed_out"].includes(conclusion) ||
							(conclusion === "cancelled" && routed.includes(config.name))),
				);
			}
		}
	}
});

test("the receiver takes failed runs of main, and Discord the rest", () => {
	const expression = workflow.jobs.alert.env.FORWARD.replace(/^\$\{\{|\}\}$/g, "");
	const forwarded = new Function("github", `return (${expression});`);
	const run = { head_branch: "main", conclusion: "failure", head_repository: { full_name: "moq-dev/moq" } };
	for (const [change, expected] of [
		[{}, true],
		[{ conclusion: "timed_out" }, true],
		[{ conclusion: "cancelled" }, false],
		[{ head_branch: "release" }, false],
		[{ head_branch: "moq-relay-v0.1.0" }, false],
		[{ head_repository: { full_name: "fork/moq" } }, false],
	] as const) {
		const event = { workflow_run: { ...run, ...change } };
		expect(forwarded({ event, repository: "moq-dev/moq" })).toBe(expected);
	}
	const discord = workflow.jobs.alert.steps.find((step: { name?: string }) => step.name === "Post to Discord");
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	expect(discord.if).toBe("${{ env.FORWARD == 'false' }}");
	expect(workflow.jobs.forward.if).toContain("needs.alert.outputs.forward == 'true'");
});

test("ordinary CI never subscribes to alerts", () => {
	for (const name of ["Check", "Platform", "Quest", "Queue"]) {
		expect(watched).not.toContain(name);
	}
});

test("post-land NVIDIA alerts on failure or timeout without filing release issues", () => {
	expect(watched).toContain("NVIDIA");
	for (const conclusion of ["failure", "timed_out"]) {
		expect(condition({ name: "NVIDIA", event: "push", conclusion })).toBe(true);
	}
	for (const conclusion of ["success", "cancelled", "skipped"]) {
		expect(condition({ name: "NVIDIA", event: "push", conclusion })).toBe(false);
	}
	const fileIssueStep = workflow.jobs.alert.steps.find((step: { name?: string }) => step.name === "File an issue");
	expect(fileIssueStep.if).toContain("github.event.workflow_run.name != 'NVIDIA'");
});

test("alert coverage excludes CI-only workflows and retains release and nightly workflows", () => {
	const root = mkdtempSync(join(tmpdir(), "moq-alert-"));
	try {
		const configs = {
			alert: { name: "Alert", on: { workflow_run: { workflows: ["Release", "Nightly"] } } },
			check: { name: "Check", on: { pull_request: null } },
			quest: { name: "Quest", on: { push: { branches: ["quest/**"] } } },
			queue: {
				name: "Queue",
				on: {
					merge_group: { types: ["checks_requested"] },
					push: { branches: ["quest-queue/main/candidate"] },
				},
			},
			platform: { name: "Platform", on: { push: { branches: ["release"] } } },
			release: { name: "Release", on: { pull_request: null, push: null } },
			nightly: { name: "Nightly", on: "schedule" },
		};
		for (const [name, config] of Object.entries(configs)) {
			writeFileSync(join(root, `${name}.yml`), Bun.YAML.stringify(config));
		}
		expect(coverage(root)).toEqual({ expected: ["Nightly", "Release"], missing: [], stale: [] });

		writeFileSync(
			join(root, "alert.yml"),
			Bun.YAML.stringify({ name: "Alert", on: { workflow_run: { workflows: ["Release", "Quest"] } } }),
		);
		expect(coverage(root)).toEqual({ expected: ["Nightly", "Release"], missing: ["Nightly"], stale: ["Quest"] });
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

// A stub `gh` that answers only the exact open-issue listing, logging every
// call. Any other read fails the run, so a changed query fails the test
// instead of silently matching.
const runAlert = async (
	command: "issue" | "gate",
	label: string,
	env: Record<string, string>,
	open: { number: number; title: string }[],
) => {
	const root = mkdtempSync(join(tmpdir(), "moq-alert-issue-"));
	try {
		const log = join(root, "calls");
		const listed = join(root, "open");
		writeFileSync(listed, open.map(({ number, title }) => `${number}\t${title}\n`).join(""));
		const issues =
			`api --paginate repos/moq-dev/moq/issues?state=open&labels=${label}&per_page=100 ` +
			'--jq .[] | select(.pull_request == null) | "\\(.number)\\t\\(.title)"';
		writeFileSync(
			join(root, "gh"),
			`#!/usr/bin/env bash
printf '%s\\n' "$*" >> ${JSON.stringify(log)}
case "$*" in
	${JSON.stringify(issues)}) cat ${JSON.stringify(listed)} ;;
	"issue create "* | "issue comment "* | "issue close "*) ;;
	*) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
`,
			{ mode: 0o755 },
		);
		writeFileSync(log, "");
		const result = Bun.spawnSync(["bash", "sh/gh/alert.sh", command], {
			env: {
				...process.env,
				PATH: `${root}:${process.env.PATH}`,
				GH_TOKEN: "token",
				GITHUB_REPOSITORY: "moq-dev/moq",
				RUN_URL: "https://example.test/run",
				...env,
			},
		});
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		return (await Bun.file(log).text()).split("\n").filter(Boolean);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
};

const fileIssue = (run: { name: string; event: string; ref: string }, open: { number: number; title: string }[]) =>
	runAlert(
		"issue",
		"release-failure",
		{ RUN_NAME: run.name, RUN_EVENT: run.event, RUN_REF: run.ref, RUN_CONCLUSION: "failure" },
		open,
	);

test("only chained shipping size failures alert", () => {
	expect(condition({ name: "Shipping sizes", event: "workflow_run", conclusion: "failure" })).toBe(true);
	expect(condition({ name: "Shipping sizes", event: "workflow_dispatch", conclusion: "failure" })).toBe(false);
});

test("a failed cron run files no issue", async () => {
	expect(await fileIssue({ name: "Shipping sizes", event: "workflow_run", ref: "main" }, [])).toEqual([]);
	expect(await fileIssue({ name: "Nightly", event: "schedule", ref: "main" }, [])).toEqual([]);
});

test("a failed publish opens an issue per workflow and ref, matching the exact title", async () => {
	// A chained publisher reports `main`, not the tag it was publishing.
	for (const run of [
		{ name: "Docker", event: "push", ref: "moq-cli-v0.14.19" },
		{ name: "Release Py", event: "workflow_run", ref: "main" },
	]) {
		const calls = await fileIssue(run, [
			{ number: 7, title: `${run.name} failed on ${run.ref}0` },
			{ number: 8, title: `Release Nix failed on ${run.ref}` },
		]);
		const created = calls.filter((call) => call.startsWith("issue create"));
		expect(created).toHaveLength(1);
		expect(created[0]).toContain(`--title ${run.name} failed on ${run.ref} --label release-failure`);
		expect(calls.some((call) => call.startsWith("issue comment"))).toBe(false);
	}
});

test("a further failure on the same workflow and ref comments on its open issue", async () => {
	const calls = await fileIssue({ name: "apt-repo", event: "workflow_dispatch", ref: "release" }, [
		{ number: 42, title: "apt-repo failed on release" },
	]);
	expect(calls.filter((call) => call.startsWith("issue comment"))).toEqual([
		"issue comment 42 --repo moq-dev/moq --body - [failure](https://example.test/run)",
	]);
	expect(calls.some((call) => call.startsWith("issue create"))).toBe(false);
});

test("Weekly release's Gate keeps one issue open while it fails, and closes it on a pass", async () => {
	const gate = async (result: string, open: { number: number; title: string }[]) =>
		(await runAlert("gate", "nightly-failure", { GATE_RESULT: result }, open)).filter(
			(call) => !call.startsWith("api "),
		);
	const other = { number: 6, title: "Weekly release's Gate is failing on main again" };
	const ours = { number: 7, title: "Weekly release's Gate is failing on main" };

	// A job that times out reports `cancelled`.
	for (const result of ["failure", "cancelled"]) {
		const created = await gate(result, [other]);
		expect(created[0]).toStartWith(
			"issue create --repo moq-dev/moq --title Weekly release's Gate is failing on main --label nightly-failure",
		);
		expect(created.filter((call) => call.startsWith("issue "))).toHaveLength(1);
		expect(created).toContain(`- [${result}](https://example.test/run)`);
		expect(await gate(result, [other, ours])).toEqual([
			`issue comment 7 --repo moq-dev/moq --body - [${result}](https://example.test/run)`,
		]);
	}
	expect(await gate("success", [other])).toEqual([]);
	expect(await gate("success", [other, ours])).toEqual([
		"issue close 7 --repo moq-dev/moq --comment - [success](https://example.test/run)",
	]);
});

test("Weekly release reports Gate's result, passing or not, for scheduled runs alone", async () => {
	const weekly = Bun.YAML.parse(await Bun.file(".github/workflows/weekly-release.yml").text());
	const job = weekly.jobs["gate-issue"];
	expect(job.needs).toBe("gate");
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	expect(job.if).toBe("${{ !cancelled() && github.event_name == 'schedule' }}");
	expect(job.permissions).toEqual({ contents: "read", issues: "write" });
	const step = job.steps.at(-1);
	expect(step.run).toBe("just gh alert gate");
	// biome-ignore lint/suspicious/noTemplateCurlyInString: GitHub expression is literal YAML.
	expect(step.env.GATE_RESULT).toBe("${{ needs.gate.result }}");
});
