import { describe, expect, test } from "bun:test";
import { choose, definitions, prefetch, type Range, readConfig, reader, readWorkflow, records } from "./batch.ts";

const quest = process.env.QUEST_SOURCE;
if (!quest) throw new Error("QUEST_SOURCE is unset: run this in the dev shell");
const { select } = await import(`${quest}/scripts/nightly/batch.ts`);
const { matches, patternError } = await import(`${quest}/packages/core/src/core/paths.ts`);

const config = readConfig();
// biome-ignore lint/suspicious/noExplicitAny: a parsed workflow has no schema here.
const nightly = readWorkflow(".github/workflows/nightly.yml") as any;
const all = Object.keys(config.suites);

describe("nightly.yml and suites.toml", () => {
	const plumbing = ["batch", "verdict", "record"];

	test("every job is a declared suite that the batch step gates", () => {
		expect(Object.keys(nightly.jobs).filter((id) => !plumbing.includes(id))).toEqual(expect.arrayContaining(all));
		expect(Object.keys(nightly.jobs).length).toBe(all.length + plumbing.length);
		for (const suite of all) {
			const job = nightly.jobs[suite];
			expect(job.uses).toStartWith("./.github/workflows/");
			expect(job.if).toBe(`contains(fromJSON(needs.batch.outputs.suites), '${suite}')`);
			expect([job.needs].flat()).toContain("batch");
			// Alerts find a suite's jobs by this prefix.
			expect(job.name).toBeUndefined();
		}
		expect(nightly.jobs.verdict.needs).toEqual(expect.arrayContaining(["batch", ...all]));
	});

	test("every declaration is valid and names something that exists", () => {
		const tracked = Bun.spawnSync(["git", "ls-files", "-z"]).stdout.toString().split("\0");
		const patterns = [
			...Object.values(config.groups).flat(),
			...Object.values(config.suites).flatMap(({ paths = [], exclude = [] }) => [...paths, ...exclude]),
		];
		for (const { tier, groups = [] } of Object.values(config.suites)) {
			expect(tier.length).toBeGreaterThan(0);
			for (const each of tier) expect(["batch", "weekly"]).toContain(each);
			for (const name of groups) expect(Object.keys(config.groups)).toContain(name);
		}
		for (const pattern of patterns) {
			expect(patternError(pattern)).toBeNull();
			expect({ pattern, found: tracked.some((path) => matches(pattern, path)) }).toEqual({
				pattern,
				found: true,
			});
		}
	});

	test("each cron is the six-hour batch or the weekly tier", () => {
		const [batch, weekly, ...rest] = nightly.on.schedule.map(({ cron }: { cron: string }) => cron);
		expect(rest).toEqual([]);
		expect(batch).toBe("17 1,7,13,19 * * *");
		const step = nightly.jobs.batch.steps.find(({ id }: { id?: string }) => id === "select");
		expect(step.env.WEEKLY).toBe(`\${{ github.event.schedule == '${weekly}' }}`);
		expect(nightly["run-name"]).toBe(`Nightly\${{ github.event.schedule == '${weekly}' && ' (weekly)' || '' }}`);
	});

	// GitHub refuses to start a run that breaks either rule, so no suite would run at all.
	test("GitHub accepts the calls: enough permissions, and at most 50 workflows", () => {
		const level = { none: 0, read: 1, write: 2 } as Record<string, number>;
		const called = new Set<string>();
		const check = (path: string, granted: Record<string, string>, trail: string) => {
			called.add(path);
			// biome-ignore lint/suspicious/noExplicitAny: a parsed workflow has no schema here.
			const workflow = readWorkflow(path) as any;
			// biome-ignore lint/suspicious/noExplicitAny: as above.
			for (const [id, job] of Object.entries<any>(workflow.jobs)) {
				const wanted: Record<string, string> = job.permissions ?? workflow.permissions ?? granted;
				for (const [scope, access] of Object.entries(wanted)) {
					const enough = level[access] <= level[granted[scope] ?? "none"];
					expect({ job: `${trail} / ${id}`, scope, access, enough }).toMatchObject({ enough: true });
				}
				if (job.uses?.startsWith("./")) check(job.uses.slice(2), wanted, `${trail} / ${id}`);
			}
		};
		for (const suite of all) check(nightly.jobs[suite].uses.slice(2), nightly.jobs[suite].permissions, suite);
		expect(called.size).toBeLessThanOrEqual(50);
	});

	test("runs wait for each other", () => {
		expect(nightly.concurrency["cancel-in-progress"]).toBe(false);
		expect(nightly.concurrency.queue).toBe("max");
	});
});

test("a suite's workflows and their actions are its inputs", () => {
	const gate = definitions(nightly.jobs.gate);
	expect(gate).toEqual([".github/workflows/suite-gate.yml", ".github/actions/nix", ".github/actions/rust-cache"]);
	const nested = definitions(nightly.jobs["release-shared-ffi"]);
	expect(nested).toContain(".github/workflows/release-ffi.yml");
	const reads = reader(config, nightly, "video", matches);
	expect(reads(".github/workflows/video.yml")).toBe(true);
	expect(reads(".github/actions/nix/action.yml")).toBe(true);
	expect(reads(".github/workflows/nightly.yml")).toBe(true);
	expect(reads(".github/workflows/ts.yml")).toBe(false);
});

test("a suite reads what it builds from, and what the suites it needs read", () => {
	const reads = (suite: string, path: string) => reader(config, nightly, suite, matches)(path);
	expect(reads("sizes", "sh/py/package.sh")).toBe(true);
	expect(reads("sizes", ".github/workflows/release-py-ffi.yml")).toBe(true);
	expect(reads("sizes", "quest/README.md")).toBe(false);
	expect(reads("runner-vm", "nix/modules/github-runner-vm.nix")).toBe(true);
	expect(reads("interop", "sh/kt/generate.sh")).toBe(true);
	expect(reads("release-swift-lib", "rs/moq-ffi/Cargo.toml")).toBe(true);
});

/** A main branch whose commits each change `paths`, and the Nightly runs over it. */
class Main {
	commits: { sha: string; paths: string[] }[] = [];
	runs: { id: number; head_sha: string; event: string; conclusion: string; jobs: string[] }[] = [];

	land(...paths: string[]) {
		const sha = (this.commits.length + 1).toString(16).padStart(40, "0");
		this.commits.unshift({ sha, paths });
	}

	/** Run Nightly at main's head. `results` overrides a suite's success. */
	run(results: Record<string, string> = {}, weekly = false) {
		const head = this.commits[0].sha;
		const id = this.runs.length + 1;
		const api = (path: string) => {
			const jobs = /^actions\/runs\/(\d+)\/attempts\/1\/jobs/.exec(path);
			if (!jobs)
				return { workflow_runs: this.runs.map((run) => ({ ...run, run_attempt: 1, head_branch: "main" })) };
			const run = this.runs.find((each) => each.id === Number(jobs[1]));
			return { jobs: run?.jobs.map((name) => ({ name, conclusion: "success" })) };
		};
		const run = { id, run_attempt: 1, head_branch: "main", head_sha: head, event: "schedule", conclusion: null };
		const main = this.commits.map(({ sha }) => sha);
		const tested = select(api, { workflow: "nightly.yml", run, named: "", suites: all }, main);
		const changed = ({ suite, base }: { suite: string } & Range) =>
			this.commits
				.slice(0, main.indexOf(base))
				.some(({ paths }) => paths.some(reader(config, nightly, suite, matches)));
		const suites = choose(config, nightly, tested, weekly, changed);
		const ranges: Record<string, Range> = {};
		for (const { suite, base, head } of tested) if (suites.includes(suite)) ranges[suite] = { base, head };
		const needs = Object.fromEntries(all.map((suite) => [suite, { result: results[suite] ?? "success" }]));
		const names = records(ranges, needs, id);
		const failed = names.some((name) => !name.includes(" green "));
		const conclusion = !suites.length ? "cancelled" : failed ? "failure" : "success";
		this.runs.unshift({ id, head_sha: head, event: "schedule", conclusion, jobs: names });
		return { suites, ranges };
	}
}

describe("selection", () => {
	const started = () => {
		const main = new Main();
		main.land("README.md");
		return main;
	};
	const batch = all.filter((suite) => config.suites[suite].tier.includes("batch"));
	const weekly = all.filter((suite) => config.suites[suite].tier.includes("weekly"));

	test("the first run tests every batch suite, and a second with nothing landed tests none", () => {
		const main = started();
		expect(main.run().suites.sort()).toEqual([...batch].sort());
		expect(main.run().suites).toEqual([]);
	});

	test("a main that moved only by files no suite reads selects nothing", () => {
		const main = started();
		main.run();
		main.land("quest/0.22.0/ci/example.md");
		expect(main.run().suites).toEqual([]);
	});

	test("one suite's inputs run only it, and the gate, which reads everything", () => {
		const main = started();
		main.run();
		main.land("nix/runner/image.nix");
		expect(main.run().suites).toEqual(["gate", "runner-vm"]);
	});

	test("each suite covers the commits since its own newest run", () => {
		const main = started();
		main.run();
		const first = main.commits[0].sha;
		main.land("infra/moq-sh/install.sh");
		main.run();
		const second = main.commits[0].sha;
		main.land("nix/runner/image.nix");
		expect(main.run().ranges).toEqual({
			gate: { base: second, head: main.commits[0].sha },
			"runner-vm": { base: first, head: main.commits[0].sha },
		});
	});

	test("a red suite is tested, so it waits for its inputs to change", () => {
		const main = started();
		main.run({ "runner-vm": "failure" });
		main.land("infra/moq-sh/install.sh");
		expect(main.run().suites).not.toContain("runner-vm");
	});

	test("a suite that never finished is still due, with the same base", () => {
		const main = started();
		main.run();
		const base = main.commits[0].sha;
		main.land("nix/runner/image.nix");
		main.run({ "runner-vm": "cancelled" });
		expect(main.run()).toMatchObject({ suites: ["runner-vm"], ranges: { "runner-vm": { base } } });
	});

	test("the weekly tier runs whether or not main moved, twice at one commit too", () => {
		const main = started();
		main.run();
		expect(main.run({}, true).suites.sort()).toEqual([...weekly].sort());
		expect(main.run({}, true).suites.sort()).toEqual([...weekly].sort());
		expect(main.run().suites).toEqual([]);
		main.land("rs/kio/src/lib.rs");
		expect(main.run().suites).not.toContain("tla");
	});

	test("a suite brings those whose uploads it reads", () => {
		const main = started();
		main.run();
		main.land("sh/size/report.py");
		const { suites, ranges } = main.run();
		const producers = ["release-py-ffi", "release-shared-ffi", "release-libmoq", "release-c", "release-moq-relay"];
		expect(suites).toEqual(expect.arrayContaining(["sizes", ...producers]));
		expect(Object.keys(ranges).sort()).toEqual([...suites].sort());
	});
});

test("a suite skipped because one it needs failed is not recorded", () => {
	const base = "a".repeat(40);
	const range = { base, head: "b".repeat(40) };
	const results = { sizes: { result: "skipped" }, c: { result: "failure" }, tla: { result: "cancelled" } };
	expect(records({ sizes: range, c: range, tla: range }, results, 7)).toEqual([
		`quest-v1 schedule c ${range.base}..${range.head} red 7`,
		`unfinished tla ${range.base}..${range.head}`,
	]);
});

test("history reads only the newest 100 runs, and every page of the jobs that count", async () => {
	const run = { head_branch: "main", event: "schedule", conclusion: "failure", run_attempt: 1 };
	const runs = [
		{ ...run, id: 1, run_attempt: 2 },
		{ ...run, id: 2, conclusion: "cancelled" },
		{ ...run, id: 3, event: "workflow_dispatch" },
		...Array.from({ length: 97 }, (_, index) => ({ ...run, id: index + 4 })),
	];
	const read: string[] = [];
	const request = await prefetch(
		(path) => {
			throw new Error(`unexpected read: ${path}`);
		},
		"nightly.yml",
		async (path) => {
			read.push(path);
			if (path.startsWith("actions/workflows/")) return { workflow_runs: runs };
			const full = path === "actions/runs/1/attempts/2/jobs?per_page=100&page=1";
			return { jobs: Array(full ? 100 : 1).fill({ name: path }) };
		},
	);
	const jobs = (path: string) => (request(path) as { jobs: unknown[] }).jobs.length;
	expect(jobs("actions/runs/1/attempts/1/jobs?per_page=100&page=1")).toBe(1);
	expect(jobs("actions/runs/1/attempts/2/jobs?per_page=100&page=2")).toBe(1);
	expect(jobs("actions/runs/100/attempts/1/jobs?per_page=100&page=1")).toBe(1);
	expect(read.some((path) => /runs\/[23]\//.test(path))).toBe(false);
	expect(request("actions/workflows/nightly.yml/runs?per_page=100&page=2")).toEqual({ workflow_runs: [] });
	expect(() => request("actions/runs/2/attempts/1")).toThrow("unexpected read");
});
