import { expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const workflow = Bun.YAML.parse(await Bun.file(".github/workflows/alert.yml").text());
const evaluate = new Function("github", "contains", "fromJSON", `return (${workflow.jobs.discord.if});`);
const watched = workflow.on.workflow_run.workflows as string[];
const condition = (run: { name: string; event: string; conclusion: string }) =>
	watched.includes(run.name) &&
	evaluate({ event: { workflow_run: run } }, (values: string[], value: string) => values.includes(value), JSON.parse);

for (const event of ["pull_request", "pull_request_target", "push", "schedule", "workflow_dispatch", "workflow_run"]) {
	test(`Discord alert policy for ${event}`, () => {
		for (const conclusion of ["failure", "timed_out", "success", "cancelled", "skipped"]) {
			for (const name of ["Release JS", "moq.sh", "release-brew", "apt-repo", "rpm-repo"]) {
				// `queue: max` never cancels a package-repo publish, so a cancelled one is a dropped release.
				const queued = ["release-brew", "apt-repo", "rpm-repo"].includes(name);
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
	for (const name of ["Check", "OBS", "Platform", "Quest"]) {
		expect(watched).not.toContain(name);
	}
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
			obs: { name: "OBS", on: { push: { branches: ["main"] } } },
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

// A stub `gh` that answers the tag lookup and issue search, logging every call.
const fileIssue = async (env: { ref: string; tags: string[]; open: { number: number; title: string }[] }) => {
	const root = mkdtempSync(join(tmpdir(), "moq-alert-issue-"));
	try {
		const log = join(root, "calls");
		writeFileSync(join(root, "tags.json"), JSON.stringify(env.tags.map((tag) => `refs/tags/${tag}`).join("\n")));
		writeFileSync(join(root, "open.json"), JSON.stringify(env.open));
		writeFileSync(
			join(root, "gh"),
			`#!/usr/bin/env bash
printf '%s\\n' "$*" >> ${JSON.stringify(log)}
case "$1 $2" in
	"api "*) jq -r . ${JSON.stringify(join(root, "tags.json"))} ;;
	"issue list") cat ${JSON.stringify(join(root, "open.json"))} ;;
esac
`,
			{ mode: 0o755 },
		);
		const result = Bun.spawnSync(["bash", "sh/gh/alert.sh", "issue"], {
			env: {
				...process.env,
				PATH: `${root}:${process.env.PATH}`,
				GH_TOKEN: "token",
				GITHUB_REPOSITORY: "moq-dev/moq",
				RUN_NAME: "Docker",
				RUN_URL: "https://example.test/run",
				RUN_CONCLUSION: "failure",
				RUN_REF: env.ref,
			},
		});
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		return (await Bun.file(log).text()).split("\n").filter(Boolean);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
};

test("a failed run on a branch files no issue", async () => {
	const calls = await fileIssue({ ref: "main", tags: ["main-v1"], open: [] });
	expect(calls.filter((call) => call.startsWith("issue"))).toEqual([]);
});

test("the first failure on a tag opens an issue, matching the exact title", async () => {
	const calls = await fileIssue({
		ref: "moq-cli-v0.14.19",
		tags: ["moq-cli-v0.14.19", "moq-cli-v0.14.190"],
		open: [{ number: 7, title: "Publishing moq-cli-v0.14.190 failed" }],
	});
	const created = calls.filter((call) => call.startsWith("issue create"));
	expect(created).toHaveLength(1);
	expect(created[0]).toContain("--title Publishing moq-cli-v0.14.19 failed");
	expect(calls.some((call) => call.startsWith("issue comment"))).toBe(false);
});

test("a further failure on the same tag comments on its open issue", async () => {
	const calls = await fileIssue({
		ref: "moq-cli-v0.14.19",
		tags: ["moq-cli-v0.14.19"],
		open: [{ number: 42, title: "Publishing moq-cli-v0.14.19 failed" }],
	});
	expect(calls.filter((call) => call.startsWith("issue comment"))).toEqual([
		"issue comment 42 --repo moq-dev/moq --body - [Docker failure](https://example.test/run)",
	]);
	expect(calls.some((call) => call.startsWith("issue create"))).toBe(false);
});
