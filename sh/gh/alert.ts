// `alert.sh check-coverage`: verify alert.yml watches every cron and publishing
// workflow. Ordinary CI stays on GitHub, avoiding both Discord noise and a
// skipped Alert run on every CI completion.
//
// This is the guard against the list going stale: adding a workflow, or adding
// a push/schedule trigger to a PR-only one, fails here until alert.yml matches.
import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

type Environment = Record<string, string | undefined>;

/** Run gh and return its standard output, failing the alert on any command error. */
export type GhRunner = (args: string[]) => string;

const runGh: GhRunner = (args) => {
	const result = Bun.spawnSync(["gh", ...args], { stdout: "pipe", stderr: "pipe" });
	if (result.exitCode !== 0) {
		const stderr = result.stderr.toString().trim();
		throw new Error(`gh ${args.join(" ")} failed${stderr ? `: ${stderr}` : ""}`);
	}
	return result.stdout.toString();
};

function required(env: Environment, name: string): string {
	const value = env[name];
	if (!value) throw new Error(`${name} is required`);
	return value;
}

function openIssue(repository: string, label: string, title: string, run: GhRunner): string | undefined {
	const found = run([
		"api",
		"--paginate",
		`repos/${repository}/issues?state=open&labels=${label}&per_page=100`,
		"--jq",
		'.[] | select(.pull_request == null) | "\\(.number)\\t\\(.title)"',
	]);
	for (const line of found.split(/\r?\n/)) {
		const [number, ...parts] = line.split("\t");
		if (parts.join("\t") === title) return number;
	}
	return;
}

/** File or update the issue for a failed publishing workflow. */
export function issue(env: Environment = process.env, run: GhRunner = runGh): void {
	required(env, "GH_TOKEN");
	const repository = required(env, "GITHUB_REPOSITORY");
	const name = required(env, "RUN_NAME");
	const event = required(env, "RUN_EVENT");
	const ref = required(env, "RUN_REF");
	if (event === "schedule" || name === "Shipping sizes") {
		console.log(`${name} is a cron run; no issue filed`);
		return;
	}

	const title = `${name} failed on ${ref}`;
	const line = `- [${env.RUN_CONCLUSION ?? "failed"}](${env.RUN_URL ?? ""})`;
	const open = openIssue(repository, "release-failure", title, run);
	if (open !== undefined) {
		run(["issue", "comment", open, "--repo", repository, "--body", line]);
		return;
	}

	const body = [
		`\`${name}\` failed on \`${ref}\`, so a release may be missing from its channel.`,
		"",
		line,
		"",
		"Rerun the failed jobs if the cause was transient. Otherwise fix it on `main`, backport it to `release`, and ship the next release: a tag's code cannot change.",
	].join("\n");
	run(["issue", "create", "--repo", repository, "--title", title, "--label", "release-failure", "--body", body]);
}

/** Keep Weekly release's Gate issue open while it fails, and close it on a pass. */
export function gate(env: Environment = process.env, run: GhRunner = runGh): void {
	required(env, "GH_TOKEN");
	const repository = required(env, "GITHUB_REPOSITORY");
	const url = required(env, "RUN_URL");
	const result = required(env, "GATE_RESULT");
	const title = "Weekly release's Gate is failing on main";
	const line = `- [${result}](${url})`;
	const open = openIssue(repository, "nightly-failure", title, run);

	if (result === "success") {
		if (open !== undefined) run(["issue", "close", open, "--repo", repository, "--comment", line]);
		return;
	}
	if (open !== undefined) {
		run(["issue", "comment", open, "--repo", repository, "--body", line]);
		return;
	}

	const body = [
		"`just gate` failed on x86-64, which the merge queue does not build for `main`.",
		"",
		line,
		"",
		"If it also fails on arm64, the queue's diff scope missed it. The next scheduled Weekly release whose Gate passes closes this.",
	].join("\n");
	run(["issue", "create", "--repo", repository, "--title", title, "--label", "nightly-failure", "--body", body]);
}

// PR and merge group events report their failure as a check on the PR itself, and
// workflow_call runs inside the run that called it, so a workflow triggered
// only by these needs no entry.
const UNWATCHED = new Set(["pull_request", "pull_request_target", "merge_group", "workflow_call"]);

// These workflows validate branches or run an agent on request; none publishes.
// Queue builds merge groups and the main candidate, reporting its verdict on the commit.
// A Queue (pull request) dispatch only reports the skipped merge queue context on a branch head.
// QUIC interop runs on a schedule only as a call from Weekly.
const CI_ONLY = new Set(["Platform", "QUIC interop", "Quest", "Queue", "Queue (pull request)", "Runner VM"]);

// Bun parses a bare `on:` key as boolean true (YAML 1.1), hence `true`.
type Workflow = { name?: unknown; on?: unknown; true?: unknown };

function load(file: string): Workflow {
	const text = readFileSync(file, "utf8");
	let doc: unknown;
	try {
		doc = Bun.YAML.parse(text);
	} catch (cause) {
		throw new Error(`cannot parse ${file}: ${cause}`, { cause });
	}
	if (doc === null || typeof doc !== "object" || Array.isArray(doc)) throw new Error(`${file} is not a YAML mapping`);
	return doc;
}

/**
 * The name alert.yml must list for a workflow, or undefined when it needs none.
 *
 * GitHub accepts `on:` as a mapping, sequence or bare scalar. Any other shape,
 * or a missing `name:`, is an error rather than a skip: GitHub falls back to the
 * file path, which alert.yml cannot reference, and skipping it would put the
 * workflow past this check unwatched.
 */
function alertable(file: string): string | undefined {
	const doc = load(file);
	const on = doc.on ?? doc.true;
	let triggers: unknown[];
	if (typeof on === "string") triggers = [on];
	else if (Array.isArray(on)) triggers = on;
	else if (on !== null && typeof on === "object") triggers = Object.keys(on);
	else throw new Error(`cannot read the on: value of ${file}`);
	if (triggers.every((trigger) => UNWATCHED.has(trigger as string))) return;

	if (typeof doc.name !== "string" || doc.name.trim() === "")
		throw new Error(`${file} has no top-level name:, so alert.yml cannot reference it`);
	const name = doc.name.trim();
	if (CI_ONLY.has(name) && !triggers.includes("schedule")) return;
	return name;
}

/** Names listed under alert.yml's `on.workflow_run.workflows:`. */
function watched(file: string): string[] {
	const doc = load(file);
	const on = (doc.on ?? doc.true) as { workflow_run?: { workflows?: unknown } } | null | undefined;
	const list = on?.workflow_run?.workflows;
	if (!Array.isArray(list)) throw new Error("alert.yml has no on.workflow_run.workflows list");
	// GitHub reads each entry as a glob, so a literal name like "C++" is an invalid
	// pattern and GitHub refuses to load alert.yml at all: every watched run then
	// spawns a startup failure instead of an alert. Name workflows without these.
	const glob = list.filter((name) => /[*?+[\]!]/.test(name));
	if (glob.length) throw new Error(`glob characters in alert.yml workflow names: ${glob.join(", ")}`);
	return list;
}

/** Compare alert.yml's list with the alertable workflows in a directory. */
export function coverage(directory: string) {
	const expected = new Set<string>();
	for (const entry of readdirSync(directory)) {
		// alert.yml watches the others; watching itself would be a trigger loop.
		if (!/^[^.].*\.ya?ml$/.test(entry) || /^alert\.ya?ml$/.test(entry)) continue;
		const name = alertable(join(directory, entry));
		if (name !== undefined) expected.add(name);
	}
	const actual = new Set(watched(join(directory, "alert.yml")));
	return {
		expected: [...expected].sort(),
		missing: [...expected.difference(actual)].sort(),
		stale: [...actual.difference(expected)].sort(),
	};
}

if (import.meta.main) {
	const command = process.argv[2] ?? "check-coverage";
	try {
		if (command === "issue") issue();
		else if (command === "gate") gate();
		else if (command === "check-coverage") {
			const { expected, missing, stale } = coverage(resolve(import.meta.dir, "../../.github/workflows"));
			if (missing.length || stale.length) {
				console.error("alert.yml's workflow list is out of sync with .github/workflows/");
				for (const name of missing) console.error(`  missing (add to alert.yml):  ${name}`);
				for (const name of stale) console.error(`  stale (remove, CI-only):    ${name}`);
				process.exit(1);
			}
			console.log(`alert.yml watches all ${expected.length} alertable workflows`);
		} else {
			console.error("Usage: alert.ts {issue|gate|check-coverage}");
			process.exit(1);
		}
	} catch (error) {
		console.error(`alert.sh: ${error instanceof Error ? error.message : error}`);
		process.exit(command === "check-coverage" ? 2 : 1);
	}
}
