// Keep one issue per failing Nightly suite: `just gh alert suites`, run by alert.yml after each
// scheduled Nightly.
//
// A run's `record` jobs name every suite it tested and the verdict (see batch.ts). A red or
// unfinished suite opens its incident or updates the open one, and only a later run that ran the
// suite and passed closes it. A suite the run skipped has no record, so its incident stays as it
// is. A run that failed before recording anything is an incident of its own.
import { readConfig } from "./batch.ts";

export type Job = { name: string; html_url: string; conclusion: string | null };
type Record = { suite: string; base: string; head: string; verdict: "green" | "red" | "unfinished" };
export type Issue = { number: number; title: string; body: string | null; state: "open" | "closed"; html_url: string };
export type Run = { id: number; url: string };
/** What to do about one suite. */
export type Change =
	| { action: "open"; suite: string; title: string; body: string }
	| { action: "update"; suite: string; issue: Issue; body: string }
	| { action: "close"; suite: string; issue: Issue; body: string; comment: string };

const LABEL = "nightly-failure";
/** The suite name standing for a run that failed before it recorded any. */
const RUN = "batch";
const marker =
	/^(?:quest-v1 schedule|(unfinished)) ([\w-]+) (root|[0-9a-f]{40})\.\.([0-9a-f]{40})(?: (green|red) \d+)?$/;

export function readRecords(jobs: Job[]): Record[] {
	return jobs.flatMap(({ name }) => {
		const match = marker.exec(name);
		if (!match) return [];
		const [, unfinished, suite, base, head, verdict] = match;
		return [{ suite, base, head, verdict: unfinished ? "unfinished" : (verdict as "green" | "red") }];
	});
}

const titleOf = (suite: string) =>
	suite === RUN ? "Nightly failed before testing anything" : `Nightly suite ${suite} is failing`;
/** The run an issue last heard from, so rerunning an old run never overrides a newer verdict. */
const lastRun = (issue: Issue) => Number(/<!-- nightly-run (\d+) -->/.exec(issue.body ?? "")?.[1] ?? 0);

/** Decide each incident's change from a completed run. `issues` are newest first, closed ones included. */
export function changes(repository: string, run: Run, jobs: Job[], issues: Issue[], release: Set<string>): Change[] {
	const tested = readRecords(jobs);
	const verdicts = tested.length
		? [{ suite: RUN, base: "", head: "", verdict: "green" as const }, ...tested]
		: [{ suite: RUN, base: "", head: "", verdict: "red" as const }];
	return verdicts.flatMap(({ suite, base, head, verdict }): Change[] => {
		const title = titleOf(suite);
		const issue = issues.find((each) => each.title === title);
		if (issue && lastRun(issue) > run.id) return [];
		const open = issue?.state === "open";
		const stamp = `<!-- nightly-run ${run.id} -->`;
		if (verdict === "green") {
			if (!issue || !open) return [];
			const body = (issue.body ?? "").replace(/<!-- nightly-run \d+ -->/, stamp);
			const at = head && ` at ${head}`;
			return [{ action: "close", suite, issue, body, comment: `[Passed](${run.url})${at}.` }];
		}
		const failed = jobs.filter(
			({ name, conclusion }) =>
				(suite === RUN || name.startsWith(`${suite} / `)) &&
				["failure", "timed_out", "cancelled"].includes(conclusion ?? ""),
		);
		const range =
			base === "root" ? `${head} (its first run)` : `https://github.com/${repository}/compare/${base}...${head}`;
		const body = [
			verdict === "unfinished"
				? `The \`${suite}\` suite [timed out or was cancelled](${run.url}).`
				: `[The newest failing run](${run.url}).`,
			...(head ? [`Range: ${range}`] : []),
			...failed.map(({ name, html_url }) => `- [${name.replace(`${suite} / `, "")}](${html_url})`),
			"",
			suite === RUN
				? "The next run that tests a suite closes this."
				: [
						release.has(suite)
							? "A release runs this suite too, so its fix belongs in the questline's `0`."
							: "Signal only: no release waits on this suite.",
						"The next run that tests the suite and passes closes this. If the cause was transient, rerun the failed jobs.",
					].join(" "),
			"",
			stamp,
		].join("\n");
		return open ? [{ action: "update", suite, issue, body }] : [{ action: "open", suite, title, body }];
	});
}

async function main() {
	const { GITHUB_REPOSITORY: repository, RUN_ID, RUN_ATTEMPT, RUN_URL } = process.env;
	if (!repository || !RUN_ID || !RUN_ATTEMPT || !RUN_URL) throw new Error("Expected a run's RUN_* variables");
	const gh = async <T>(path: string, args: string[] = [], body?: object): Promise<T> => {
		const child = Bun.spawn(
			["gh", "api", `repos/${repository}/${path}`, ...args, ...(body ? ["--input", "-"] : [])],
			{
				stdin: body ? new Blob([JSON.stringify(body)]) : "ignore",
				stderr: "inherit",
			},
		);
		const text = await new Response(child.stdout).text();
		if ((await child.exited) !== 0) throw new Error(`gh api failed: ${path}`);
		return JSON.parse(text);
	};
	const all = ["--paginate", "--slurp"];
	const [jobs, issues] = await Promise.all([
		gh<{ jobs: Job[] }[]>(`actions/runs/${RUN_ID}/attempts/${RUN_ATTEMPT}/jobs?per_page=100`, all),
		gh<(Issue & { pull_request?: object })[][]>(`issues?state=all&labels=${LABEL}&per_page=100`, all),
	]);
	const release = new Set(
		Object.entries(readConfig().suites)
			.filter(([, suite]) => suite.release)
			.map(([id]) => id),
	);
	const posts: string[] = [];
	const found = changes(
		repository,
		{ id: Number(RUN_ID), url: RUN_URL },
		jobs.flatMap((page) => page.jobs),
		issues.flat().filter((issue) => !issue.pull_request),
		release,
	);
	for (const change of found) {
		if (change.action === "open") {
			const { title, body } = change;
			const issue = await gh<Issue>("issues", [], { title, body, labels: [LABEL] });
			posts.push(`Failing: [${change.suite}](${issue.html_url})`);
			continue;
		}
		const { issue, body } = change;
		if (change.action === "close") {
			await gh(`issues/${issue.number}/comments`, [], { body: change.comment });
			posts.push(`Passing again: [${change.suite}](${issue.html_url})`);
		}
		const state = change.action === "close" ? "closed" : "open";
		await gh(`issues/${issue.number}`, ["-X", "PATCH"], { body, state });
	}
	console.log(found.map(({ action, suite }) => `${action} ${suite}`).join("\n") || "No incident changed");
	if (!posts.length) return;
	// One post per run, after the issues, so a dead webhook drops none of them.
	const opened = posts.some((post) => post.startsWith("Failing"));
	const post = Bun.spawnSync(["bash", `${import.meta.dir}/alert.sh`, "discord"], {
		env: { ...process.env, RUN_CONCLUSION: opened ? "failure" : "success", RUN_TITLE: posts.join("\n") },
		stdio: ["ignore", "inherit", "inherit"],
	});
	if (!post.success) throw new Error("Discord refused the post");
}

if (import.meta.main) await main();
