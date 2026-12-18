import { expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = Bun.YAML.parse(await Bun.file(".github/workflows/alert.yml").text());
const evaluate = new Function("github", "contains", "fromJSON", `return (${workflow.jobs.alert.if});`);
const watched = workflow.on.workflow_run.workflows as string[];
const condition = (run: { name: string; event: string; conclusion: string }) =>
	watched.includes(run.name) &&
	evaluate({ event: { workflow_run: run } }, (values: string[], value: string) => values.includes(value), JSON.parse);

for (const event of ["pull_request", "pull_request_target", "push", "schedule", "workflow_dispatch", "workflow_run"]) {
	test(`Discord alert policy for ${event}`, () => {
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

test("cron workflows only alert on scheduled failures", async () => {
	for await (const file of new Bun.Glob(".github/workflows/*.yml").scan()) {
		const config = Bun.YAML.parse(await Bun.file(file).text());
		if (!config.on?.schedule) continue;
		for (const event of ["schedule", "workflow_dispatch", "pull_request"]) {
			for (const conclusion of ["failure", "timed_out", "success", "cancelled", "skipped"]) {
				expect(condition({ name: config.name, event, conclusion })).toBe(
					event === "schedule" && ["failure", "timed_out"].includes(conclusion),
				);
			}
		}
	}
});

test("ordinary CI never subscribes to Discord alerts", () => {
	for (const name of ["Check", "Platform", "Quest", "Queue"]) {
		expect(watched).not.toContain(name);
	}
});

test("post-land NVIDIA alerts Discord on failure or timeout without filing release issues", () => {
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
		mkdirSync(join(root, "sh/gh"), { recursive: true });
		mkdirSync(join(root, ".github/workflows"), { recursive: true });
		copyFileSync("sh/gh/alert.sh", join(root, "sh/gh/alert.sh"));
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
			writeFileSync(join(root, `.github/workflows/${name}.yml`), Bun.YAML.stringify(config));
		}
		const result = Bun.spawnSync(["bash", "sh/gh/alert.sh", "check-coverage"], { cwd: root });
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		expect(result.stdout.toString()).toContain("watches all 2");
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

// A stub `gh` that answers only the exact open-issue listing, logging every
// call. Any other read fails the run, so a changed query fails the test
// instead of silently matching.
const fileIssue = async (
	run: { name: string; event: string; ref: string },
	open: { number: number; title: string }[],
) => {
	const root = mkdtempSync(join(tmpdir(), "moq-alert-issue-"));
	try {
		const log = join(root, "calls");
		const listed = join(root, "open");
		writeFileSync(listed, open.map(({ number, title }) => `${number}\t${title}\n`).join(""));
		const issues =
			"api --paginate repos/moq-dev/moq/issues?state=open&labels=release-failure&per_page=100 " +
			'--jq .[] | select(.pull_request == null) | "\\(.number)\\t\\(.title)"';
		writeFileSync(
			join(root, "gh"),
			`#!/usr/bin/env bash
printf '%s\\n' "$*" >> ${JSON.stringify(log)}
case "$*" in
	${JSON.stringify(issues)}) cat ${JSON.stringify(listed)} ;;
	"issue create "* | "issue comment "*) ;;
	*) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
`,
			{ mode: 0o755 },
		);
		writeFileSync(log, "");
		const result = Bun.spawnSync(["bash", "sh/gh/alert.sh", "issue"], {
			env: {
				...process.env,
				PATH: `${root}:${process.env.PATH}`,
				GH_TOKEN: "token",
				GITHUB_REPOSITORY: "moq-dev/moq",
				RUN_NAME: run.name,
				RUN_EVENT: run.event,
				RUN_REF: run.ref,
				RUN_URL: "https://example.test/run",
				RUN_CONCLUSION: "failure",
			},
		});
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		return (await Bun.file(log).text()).split("\n").filter(Boolean);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
};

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
		{ name: "release-brew", event: "workflow_run", ref: "main" },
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

test("t3-alerts delivery skips Discord on success and falls back on failure", async () => {
	const root = mkdtempSync(join(tmpdir(), "moq-alert-t3-"));
	try {
		const log = join(root, "calls");
		writeFileSync(
			join(root, "curl"),
			`#!/usr/bin/env bash
url=""
if [[ "$*" == *"-K -"* ]]; then
	cfg=$(cat)
	url=$(printf '%s\\n' "$cfg" | sed -n 's/^url = "\\(.*\\)"$/\\1/p')
else
	url="\${!#}"
fi
printf '%s\\n' "$url" >> ${JSON.stringify(log)}
if [[ "\${FAIL_T3:-0}" == 1 && "$url" == *"/alerts" ]]; then
	exit 22
fi
`,
			{ mode: 0o755 },
		);
		const baseEnv = {
			...process.env,
			PATH: `${root}:${process.env.PATH}`,
			ALERT_TOKEN: "test-alert-token",
			DISCORD_WEBHOOK: "https://discord.invalid/hook",
			RUN_REPO: "moq-dev/moq",
			RUN_NAME: "Nightly",
			RUN_CONCLUSION: "failure",
			RUN_REF: "main",
			RUN_EVENT: "schedule",
			RUN_URL: "https://github.com/moq-dev/moq/actions/runs/1",
		};
		const ok = Bun.spawnSync(["bash", "sh/gh/alert.sh", "discord"], { env: baseEnv });
		expect(ok.exitCode).toBe(0);
		expect((await Bun.file(log).text()).trim().split("\n")).toEqual(["https://kixel.quest/alerts"]);

		writeFileSync(log, "");
		const fallback = Bun.spawnSync(["bash", "sh/gh/alert.sh", "discord"], { env: { ...baseEnv, FAIL_T3: "1" } });
		expect(fallback.exitCode).toBe(0);
		expect((await Bun.file(log).text()).trim().split("\n")).toEqual([
			"https://kixel.quest/alerts",
			"https://discord.invalid/hook",
		]);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});
