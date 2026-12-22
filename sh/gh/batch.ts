// Nightly's batch step: `just gh batch select|verdict|preview|release`.
//
// `select` picks the suites a run is due to test and the range each covers, and cancels a
// scheduled run that selects none. `verdict` names the records the next `select` reads.
// `preview` prints what the next scheduled run would select, and `release` the suites a
// release candidate must pass. .github/suites.toml declares
// the suites; kixel-ai/quest owns the history format and the range arithmetic, imported from
// the revision flake.lock pins.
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
/** Quest's answer for a suite: `pending` until a run tested `head`. */
type Tested = Range & { suite: string; verdict: "green" | "red" | "pending" };
type Request = (path: string, body?: object, method?: string) => unknown;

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

/**
 * Whether `suite` reads a path, by its declared inputs and the workflow files that run it.
 * It reads what the suites it needs do, since their uploads are its inputs.
 */
export function reader(
	config: Config,
	workflow: Workflow,
	suite: string,
	matches: (pattern: string, path: string) => boolean,
	read = readWorkflow,
) {
	const readers = withNeeds(workflow, [suite]).map((id) => {
		const { groups = [], paths = [], exclude = [] } = config.suites[id];
		const declared = [...groups.flatMap((name) => config.groups[name]), ...paths];
		const inputs = [NIGHTLY, ...definitions(workflow.jobs[id], read), ...(declared.length ? declared : ["**"])];
		return (path: string) =>
			inputs.some((pattern) => matches(pattern, path)) && !exclude.some((pattern) => matches(pattern, path));
	});
	return (path: string) => readers.some((reads) => reads(path));
}

/** The suites to run: those due, and every suite whose uploads one of them reads. */
export function choose(
	config: Config,
	workflow: Workflow,
	tested: Tested[],
	weekly: boolean,
	changed: (range: Tested) => boolean,
): string[] {
	const due = tested.filter(({ suite, base, verdict }, index) => {
		const { tier } = config.suites[suite];
		if (weekly && tier.includes("weekly")) return true;
		return tier.includes("batch") && verdict === "pending" && (base === "root" || changed(tested[index]));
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
function landings(git: (...args: string[]) => string, { base, head }: Range) {
	const log = git(
		"-c",
		"core.quotePath=false",
		"log",
		"--first-parent",
		"--diff-merges=first-parent",
		"--no-renames",
		"--name-only",
		"--format=%x00%s",
		`${base}..${head}`,
	);
	return log
		.split("\0")
		.slice(1)
		.map((entry) => {
			const [subject, ...paths] = entry.split("\n").filter(Boolean);
			return { subject, paths };
		});
}

async function select(preview: boolean) {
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
		summary(`Dispatched at \`${env.GITHUB_SHA}\`, recording nothing: ${suites.join(", ")}`);
		return;
	}

	const quest = env.QUEST_SOURCE;
	if (!quest) throw new Error("QUEST_SOURCE is unset: run this in the dev shell");
	const history = await import(`${quest}/scripts/nightly/batch.ts`);
	const { api, git } = await import(`${quest}/scripts/nightly/github.ts`);
	const { matches } = await import(`${quest}/packages/core/src/core/paths.ts`);

	env.SUITES = JSON.stringify(all);
	const run = history.source();
	const tested: Tested[] = history.select(await prefetch(api, run.workflow, get), run, history.ancestry());
	const reads = once((suite) => reader(config, workflow, suite, matches));
	const diff = once((range) =>
		git("-c", "core.quotePath=false", "diff", "--name-only", "--no-renames", ...range.split("..")).split("\n"),
	);
	const landed = once((range) => {
		const [base, head] = range.split("..");
		return landings(git, { base, head });
	});
	const suites = choose(config, workflow, tested, env.WEEKLY === "true", ({ suite, base, head }) =>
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
	api(`actions/runs/${env.GITHUB_RUN_ID}/cancel`, {});
	// Hold the job until the cancel arrives, so a run that tested nothing never ends as a success.
	await Bun.sleep(5 * 60_000);
	throw new Error("The run was not cancelled");
}

type Run = { id: number; run_attempt: number; head_branch: string; event: string; conclusion: string | null };

/**
 * Serve Quest's requests from pages read ahead, ten at a time, since it asks for each in
 * turn: a minute against four. Only a workflow's newest 100 runs, about three weeks, are
 * read, so a suite that has not run lately cannot page through years of jobs; one whose
 * last run is older counts as untested. A page not read ahead still goes to `request`.
 */
export async function prefetch(
	request: Request,
	workflow: string,
	get: (path: string) => Promise<unknown>,
): Promise<Request> {
	const listing = `actions/workflows/${workflow}/runs?per_page=100&page=`;
	const pages = new Map<string, unknown>();
	const read = async (path: string) => {
		const page = await get(path);
		pages.set(path, page);
		return page;
	};
	const { workflow_runs: runs } = (await read(`${listing}1`)) as { workflow_runs: Run[] };
	pages.set(`${listing}2`, { workflow_runs: [] });
	const attempts = runs
		.filter(
			({ head_branch, event, conclusion }) =>
				head_branch === "main" && event === "schedule" && ["success", "failure"].includes(conclusion ?? ""),
		)
		.flatMap(({ id, run_attempt }) =>
			Array.from({ length: run_attempt }, (_, index) => `actions/runs/${id}/attempts/${index + 1}/jobs`),
		);
	const worker = async () => {
		for (let path = attempts.pop(); path; path = attempts.pop()) {
			for (let page = 1; ; page++) {
				const { jobs } = (await read(`${path}?per_page=100&page=${page}`)) as { jobs: unknown[] };
				if (jobs.length < 100) break;
			}
		}
	};
	await Promise.all(Array.from({ length: 10 }, worker));
	return (path, body, method) => (!body && pages.has(path) ? pages.get(path) : request(path, body, method));
}

const get = async (path: string) => {
	const child = Bun.spawn(["gh", "api", `repos/${process.env.GITHUB_REPOSITORY}/${path}`], { stderr: "inherit" });
	const text = await new Response(child.stdout).text();
	if ((await child.exited) !== 0) throw new Error(`Cannot read ${path}`);
	return JSON.parse(text);
};

function verdict() {
	const names = records(JSON.parse(required("RANGES")), JSON.parse(required("NEEDS")), Date.now());
	output("records", JSON.stringify(names));
	for (const name of names) summary(`- \`${name}\``);
	const unfinished = names.filter((name) => name.startsWith("unfinished "));
	// A run that only timed out would conclude `cancelled`, and history skips those with every record in them.
	if (unfinished.length) throw new Error(`Suites that timed out or were cancelled: ${unfinished.join("; ")}`);
}

if (import.meta.main) {
	const command = process.argv[2];
	if (command === "select") await select(false);
	else if (command === "verdict") verdict();
	else if (command === "preview") {
		const head = Bun.spawnSync(["git", "rev-parse", "origin/main"]).stdout.toString().trim();
		Object.assign(process.env, {
			GITHUB_REPOSITORY: process.env.GITHUB_REPOSITORY ?? "moq-dev/moq",
			GITHUB_EVENT_NAME: "schedule",
			GITHUB_REF: "refs/heads/main",
			GITHUB_SHA: head,
			GITHUB_RUN_ID: "0",
			GITHUB_RUN_ATTEMPT: "1",
			GITHUB_WORKFLOW_REF: `moq-dev/moq/${NIGHTLY}@refs/heads/main`,
			GITHUB_OUTPUT: "/dev/null",
			GITHUB_STEP_SUMMARY: "/dev/null",
			WEEKLY: String(process.argv[3] === "--weekly"),
		});
		await select(true);
	} else if (command === "release") {
		const { suites } = readConfig();
		console.log(
			Object.keys(suites)
				.filter((suite) => suites[suite].release)
				.join(" "),
		);
	} else throw new Error("usage: just gh batch select|verdict|preview [--weekly]|release");
}
