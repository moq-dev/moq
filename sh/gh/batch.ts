// Nightly's batch step: `just gh batch select|verdict|preview|release`.
//
// `select` picks the suites a run is due to test and the range each covers, and cancels a
// scheduled run that selects none. `verdict` names the records the next `select` reads.
// `preview` prints what the next scheduled run would select, and `release` the suites a
// release candidate must pass. .github/suites.toml declares the suites. The records keep
// kixel-ai/quest's format, so its batch.yml can replace this once it takes suite paths and
// returns ranges (https://github.com/kixel-ai/quest/issues/2317).
import { execFileSync } from "node:child_process";
import { appendFileSync, readFileSync } from "node:fs";

/** One suite's table in .github/suites.toml. */
export type Suite = {
	tier: ("batch" | "weekly")[];
	release?: boolean;
	groups?: string[];
	paths?: string[];
	exclude?: string[];
};
export type Config = { groups: Record<string, string[]>; suites: Record<string, Suite> };
type Job = { uses?: string; needs?: string | string[]; steps?: { uses?: string }[] };
export type Workflow = { jobs: Record<string, Job> };
/** What a suite covers: the commits after `base` (`root` when it never ran) up to `head`. */
export type Range = { base: string; head: string };
/** A suite's range, and whether a run already tested its `head`. */
export type Tested = Range & { suite: string; tested: boolean };
export type Verdict = Range & { suite: string; verdict: "green" | "red" | "unfinished" };

const NIGHTLY = ".github/workflows/nightly.yml";
export const readConfig = () => Bun.TOML.parse(readFileSync(".github/suites.toml", "utf8")) as Config;
export const readWorkflow = (path: string) => Bun.YAML.parse(readFileSync(path, "utf8")) as Workflow;

const needs = (job: Job) => [job.needs ?? []].flat().filter((id) => id !== "batch");

/** The workflows a job calls and the actions they use, which are its inputs too. */
export function definitions(job: Job, read = readWorkflow): string[] {
	const found = new Set<string>();
	const visit = ({ uses, steps = [] }: Job) => {
		for (const each of [uses, ...steps.map((step) => step.uses)]) {
			if (!each?.startsWith("./")) continue;
			const path = each.slice(2);
			if (found.has(path)) continue;
			found.add(path);
			if (path.endsWith(".yml")) Object.values(read(path).jobs).forEach(visit);
		}
	};
	visit(job);
	return [...found];
}

/** Whether a path matches `pattern` or lies under a directory it matches. */
export function matcher(pattern: string): (path: string) => boolean {
	const root = pattern.replace(/\/$/, "");
	const globs = [new Bun.Glob(root), new Bun.Glob(`${root}/**`)];
	return (path) => globs.some((glob) => glob.match(path));
}

/**
 * Whether `suite` reads a path, by its declared inputs and the workflow files that run it.
 * It reads what the suites it needs do, since their uploads are its inputs.
 */
export function reader(config: Config, workflow: Workflow, suite: string, read = readWorkflow) {
	const readers = withNeeds(workflow, [suite]).map((id) => {
		const { groups = [], paths = [], exclude = [] } = config.suites[id];
		const declared = [...groups.flatMap((name) => config.groups[name]), ...paths];
		const inputs = [NIGHTLY, ...definitions(workflow.jobs[id], read), ...(declared.length ? declared : ["**"])];
		const [included, excluded] = [inputs.map(matcher), exclude.map(matcher)];
		return (path: string) => included.some((has) => has(path)) && !excluded.some((has) => has(path));
	});
	return (path: string) => readers.some((reads) => reads(path));
}

/** The suites to run: those due, and every suite whose uploads one of them reads. */
export function choose(
	config: Config,
	workflow: Workflow,
	ranges: Tested[],
	weekly: boolean,
	changed: (range: Tested) => boolean,
): string[] {
	const due = ranges.filter((range) => {
		const { tier } = config.suites[range.suite];
		if (weekly && tier.includes("weekly")) return true;
		return tier.includes("batch") && !range.tested && (range.base === "root" || changed(range));
	});
	return withNeeds(
		workflow,
		due.map(({ suite }) => suite),
	);
}

/** `suites` and everything they need, in the workflow's order. */
export function withNeeds(workflow: Workflow, suites: string[]): string[] {
	const chosen = new Set(suites);
	// A set visits what is added while it iterates.
	for (const suite of chosen) for (const id of needs(workflow.jobs[suite])) chosen.add(id);
	return Object.keys(workflow.jobs).filter((id) => chosen.has(id));
}

/**
 * The names of a run's `record` jobs. A suite that never finished gets one no history
 * reads, so it stays untested and still alerts. One skipped because a suite it needs
 * failed gets none.
 */
export function records(ranges: Record<string, Range>, results: Record<string, { result: string }>, now: number) {
	return Object.entries(ranges).flatMap(([suite, { base, head }]) => {
		const { result } = results[suite];
		if (result === "skipped") return [];
		if (result === "cancelled") return [`unfinished ${suite} ${base}..${head}`];
		return [`quest-v1 schedule ${suite} ${base}..${head} ${result === "success" ? "green" : "red"} ${now}`];
	});
}

const marker =
	/^(?:quest-v1 schedule|(unfinished)) ([\w-]+) (root|[0-9a-f]{40})\.\.([0-9a-f]{40})(?: (green|red) \d+)?$/;

/** The records {@link records} named a run's jobs with. */
export function readRecords(jobs: { name: string }[]): Verdict[] {
	return jobs.flatMap(({ name }) => {
		const match = marker.exec(name);
		if (!match) return [];
		const [, unfinished, suite, base, head, verdict] = match;
		return [{ suite, base, head, verdict: unfinished ? "unfinished" : (verdict as "green" | "red") }];
	});
}

/** Nightly runs once a day, so any seven runs in a row hold a weekly one. */
const WEEK = 7;
type Run = { id: number; run_attempt: number; head_sha: string };
type RunJob = { name: string; conclusion: string | null };

/** How many jobs to list at a time: GitHub takes over its own 10 seconds, a 502, for 100 of a rerun's. */
export const jobsPerPage = (attempt: number) => (attempt > 1 ? 30 : 100);

/**
 * Each suite's range up to `head`, from its newest record in a scheduled run before `run`.
 * Runs are read a week at a time until every suite has one, and only the newest four weeks:
 * a suite last tested before that counts as untested.
 */
export async function history(
	get: (path: string) => Promise<unknown>,
	suites: string[],
	{ run, head }: { run: number; head: string },
): Promise<Tested[]> {
	const listing = `actions/workflows/nightly.yml/runs?event=schedule&branch=main&per_page=${4 * WEEK}`;
	const { workflow_runs } = (await get(listing)) as { workflow_runs: Run[] };
	// Runs wait for each other, so an older one has finished. A rerun ignores the newer ones.
	const runs = workflow_runs.filter(({ id }) => id < run).sort((a, b) => b.id - a.id);
	const newest = new Map<string, Verdict>();
	while (runs.length && suites.some((suite) => !newest.has(suite))) {
		const pages = await Promise.all(
			runs.splice(0, WEEK).map(async ({ id, run_attempt, head_sha }) => {
				const found: RunJob[] = [];
				const size = jobsPerPage(run_attempt);
				for (let page = 1; ; page++) {
					// The latest attempt's: rerunning a failed job reruns `record` for every suite.
					const path = `actions/runs/${id}/jobs?per_page=${size}&page=${page}`;
					const { jobs } = (await get(path)) as { jobs: RunJob[] };
					found.push(...jobs.filter(({ conclusion }) => conclusion === "success"));
					if (jobs.length < size) break;
				}
				return readRecords(found).filter((record) => record.head === head_sha);
			}),
		);
		for (const record of pages.flat())
			if (record.verdict !== "unfinished" && !newest.has(record.suite)) newest.set(record.suite, record);
	}
	return suites.map((suite) => {
		const record = newest.get(suite);
		const tested = record?.head === head;
		return { suite, base: (tested ? record.base : record?.head) ?? "root", head, tested };
	});
}

const git = (...args: string[]) =>
	execFileSync("git", ["-c", "core.quotePath=false", ...args], {
		encoding: "utf8",
		maxBuffer: 64 * 1024 * 1024,
	}).trim();

/** Call this repository's GitHub API. A read tries three times: one 502 would cost every suite its run. */
const github = async (path: string, args: string[] = [], tries = args.length ? 1 : 3): Promise<unknown> => {
	const child = Bun.spawn(["gh", "api", `repos/${required("GITHUB_REPOSITORY")}/${path}`, ...args], {
		stderr: "inherit",
	});
	const text = await new Response(child.stdout).text();
	if ((await child.exited) === 0) return text ? JSON.parse(text) : null;
	if (tries === 1) throw new Error(`gh api failed: ${path}`);
	return github(path, args, tries - 1);
};

const required = (name: string): string => {
	const value = process.env[name];
	if (!value) throw new Error(`${name} is unset`);
	return value;
};

/** Compute each key once. */
const once = <T>(compute: (key: string) => T) => {
	const known = new Map<string, T>();
	return (key: string): T => {
		const value = known.get(key) ?? compute(key);
		known.set(key, value);
		return value;
	};
};

/** Append one single-line step output. */
const output = (key: string, value: string) => appendFileSync(required("GITHUB_OUTPUT"), `${key}=${value}\n`);

const summary = (text: string) => {
	console.log(text);
	appendFileSync(required("GITHUB_STEP_SUMMARY"), `${text}\n`);
};

/** What landed on main in a range, oldest last: each landing's subject and the paths it changed. */
function landings(range: string) {
	const log = git(
		"log",
		"--first-parent",
		"--diff-merges=first-parent",
		"--no-renames",
		"--name-only",
		"--format=%x00%s",
		range,
	);
	return log
		.split("\0")
		.slice(1)
		.map((entry) => {
			const [subject, ...paths] = entry.split("\n").filter(Boolean);
			return { subject, paths };
		});
}

/** Pick what the run `at` tests, and cancel it when that is nothing. `preview` only prints it. */
async function select(at: { run: number; head: string }, weekly: boolean, preview = false) {
	const config = readConfig();
	const workflow = readWorkflow(NIGHTLY);
	const all = Object.keys(config.suites);
	const env = process.env;

	if (env.GITHUB_EVENT_NAME === "workflow_dispatch") {
		const named = (env.ONLY_SUITES ?? "").split(/\s+/).filter(Boolean);
		const unknown = named.filter((suite) => !config.suites[suite]);
		if (unknown.length) throw new Error(`Unknown suites: ${unknown.join(", ")}. Known: ${all.join(", ")}`);
		const wanted = named.length ? named : all.filter((suite) => config.suites[suite].tier.includes("batch"));
		const suites = withNeeds(workflow, wanted);
		output("suites", JSON.stringify(suites));
		output("ranges", "{}");
		summary(`Dispatched at \`${at.head}\`, recording nothing: ${suites.join(", ")}`);
		return;
	}

	// The weekly tier's last records are a week back, so an ordinary run does not look for them.
	const tiered = all.filter((suite) => weekly || config.suites[suite].tier.includes("batch"));
	const tested = await history(github, withNeeds(workflow, tiered), at);
	const reads = once((suite) => reader(config, workflow, suite));
	const diff = once((range) => git("diff", "--name-only", "--no-renames", ...range.split("..")).split("\n"));
	const landed = once(landings);
	const suites = choose(config, workflow, tested, weekly, ({ suite, base, head }) =>
		diff(`${base}..${head}`).some(reads(suite)),
	);

	const ranges: Record<string, Range> = {};
	summary("| Suite | Range | Landings that touched it |\n| --- | --- | --- |");
	for (const { suite, base, head } of tested) {
		if (!suites.includes(suite)) continue;
		ranges[suite] = { base, head };
		const range = `${base.slice(0, 12)}..${head.slice(0, 12)}`;
		if (base === "root") {
			summary(`| ${suite} | \`${range}\` | no tested run |`);
			continue;
		}
		const prs = landed(`${base}..${head}`)
			.filter(({ paths }) => paths.some(reads(suite)))
			.map(({ subject }) => /#\d+(?=\)$)/.exec(subject)?.[0] ?? subject);
		const link = `https://github.com/${env.GITHUB_REPOSITORY}/compare/${base}...${head}`;
		summary(`| ${suite} | [\`${range}\`](${link}) | ${prs.join(" ") || "none"} |`);
	}
	const idle = all.filter((suite) => !suites.includes(suite));
	summary(`\nNot due: ${idle.join(", ") || "none"}`);
	output("suites", JSON.stringify(suites));
	output("ranges", JSON.stringify(ranges));

	if (suites.length || preview) return;
	await github(`actions/runs/${at.run}/cancel`, ["-X", "POST"]);
	// Hold the job until the cancel arrives, so a run that tested nothing never ends as a success.
	await Bun.sleep(5 * 60_000);
	throw new Error("The run was not cancelled");
}

function verdict() {
	const names = records(JSON.parse(required("RANGES")), JSON.parse(required("NEEDS")), Date.now());
	output("records", JSON.stringify(names));
	for (const name of names) summary(`- \`${name}\``);
	const unfinished = names.filter((name) => name.startsWith("unfinished "));
	// Without this, a run whose only failure was a timeout would conclude `cancelled`, like one that tested nothing.
	if (unfinished.length) throw new Error(`Suites that timed out or were cancelled: ${unfinished.join("; ")}`);
}

if (import.meta.main) {
	const command = process.argv[2];
	if (command === "select") {
		const at = { run: Number(required("GITHUB_RUN_ID")), head: required("GITHUB_SHA") };
		await select(at, process.env.WEEKLY === "true");
	} else if (command === "verdict") verdict();
	else if (command === "preview") {
		process.env.GITHUB_REPOSITORY ??= "moq-dev/moq";
		Object.assign(process.env, { GITHUB_OUTPUT: "/dev/null", GITHUB_STEP_SUMMARY: "/dev/null" });
		const at = { run: Number.POSITIVE_INFINITY, head: git("rev-parse", "origin/main") };
		await select(at, process.argv[3] === "--weekly", true);
	} else if (command === "release") {
		const { suites } = readConfig();
		console.log(
			Object.keys(suites)
				.filter((suite) => suites[suite].release)
				.join(" "),
		);
	} else throw new Error("usage: just gh batch select|verdict|preview [--weekly]|release");
}
