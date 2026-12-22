import { describe, expect, test } from "bun:test";
import {
	choose,
	definitions,
	history,
	matcher,
	type Range,
	readConfig,
	reader,
	readWorkflow,
	records,
	type Tested,
} from "./batch.ts";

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
			expect({ pattern, found: tracked.some(matcher(pattern)) }).toEqual({
				pattern,
				found: true,
			});
		}
	});

	test("one run a day, and Sunday's is the weekly tier", () => {
		const [batch, weekly, ...rest] = nightly.on.schedule.map(({ cron }: { cron: string }) => cron);
		expect(rest).toEqual([]);
		expect(batch).toBe("17 7 * * 1-6");
		expect(weekly).toBe("17 7 * * 0");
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
	const reads = reader(config, nightly, "video");
	expect(reads(".github/workflows/video.yml")).toBe(true);
	expect(reads(".github/actions/nix/action.yml")).toBe(true);
	expect(reads(".github/workflows/nightly.yml")).toBe(true);
	expect(reads(".github/workflows/ts.yml")).toBe(false);
});

test("a suite reads what it builds from, and what the suites it needs read", () => {
	const reads = (suite: string, path: string) => reader(config, nightly, suite)(path);
	expect(reads("sizes", "sh/py/package.sh")).toBe(true);
	expect(reads("sizes", ".github/workflows/release-py-ffi.yml")).toBe(true);
	expect(reads("sizes", "quest/README.md")).toBe(false);
	expect(reads("runner-vm", "nix/modules/github-runner-vm.nix")).toBe(true);
	expect(reads("interop", "sh/kt/generate.sh")).toBe(true);
	expect(reads("release-swift-lib", "rs/moq-ffi/Cargo.toml")).toBe(true);
});

test("a pattern covers a path or everything under it", () => {
	const cases: [string, string, boolean][] = [
		["rs/", "rs/kio/src/lib.rs", true],
		["rs/", "rsx/lib.rs", false],
		["sh/*.*", "sh/check.sh", true],
		["sh/*.*", "sh/gh/batch.ts", false],
		["rs/**/verify/", "rs/a/b/verify/x.tla", true],
		["**", ".github/workflows/nightly.yml", true],
	];
	for (const [pattern, path, covers] of cases)
		expect([pattern, path, matcher(pattern)(path)]).toEqual([pattern, path, covers]);
});

/** A main branch whose commits each change `paths`, and the Nightly runs over it. */
class Main {
	commits: { sha: string; paths: string[] }[] = [];
	runs: { id: number; head_sha: string; jobs: string[] }[] = [];

	land(...paths: string[]) {
		const sha = (this.commits.length + 1).toString(16).padStart(40, "0");
		this.commits.unshift({ sha, paths });
	}

	/** Run Nightly at main's head. `results` overrides a suite's success. */
	async run(results: Record<string, string> = {}, weekly = false) {
		const head = this.commits[0].sha;
		const id = this.runs.length + 1;
		const api = async (path: string) => {
			const jobs = /^actions\/runs\/(\d+)\/jobs/.exec(path);
			if (!jobs) return { workflow_runs: this.runs };
			const run = this.runs.find((each) => each.id === Number(jobs[1]));
			return { jobs: run?.jobs.map((name) => ({ name, conclusion: "success" })) };
		};
		const main = this.commits.map(({ sha }) => sha);
		const tested = await history(api, all, { run: id, head });
		const changed = ({ suite, base }: Tested) =>
			this.commits.slice(0, main.indexOf(base)).some(({ paths }) => paths.some(reader(config, nightly, suite)));
		const suites = choose(config, nightly, tested, weekly, changed);
		const ranges: Record<string, Range> = {};
		for (const { suite, base, head } of tested) if (suites.includes(suite)) ranges[suite] = { base, head };
		const needs = Object.fromEntries(all.map((suite) => [suite, { result: results[suite] ?? "success" }]));
		const names = records(ranges, needs, id);
		this.runs.unshift({ id, head_sha: head, jobs: names });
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

	test("the first run tests every batch suite, and a second with nothing landed tests none", async () => {
		const main = started();
		expect((await main.run()).suites.sort()).toEqual([...batch].sort());
		expect((await main.run()).suites).toEqual([]);
	});

	test("a main that moved only by files no suite reads selects nothing", async () => {
		const main = started();
		await main.run();
		main.land("quest/0.22.0/ci/example.md");
		expect((await main.run()).suites).toEqual([]);
	});

	test("one suite's inputs run only it, and the gate, which reads everything", async () => {
		const main = started();
		await main.run();
		main.land("nix/runner/image.nix");
		expect((await main.run()).suites).toEqual(["gate", "runner-vm"]);
	});

	test("each suite covers the commits since its own newest run", async () => {
		const main = started();
		await main.run();
		const first = main.commits[0].sha;
		main.land("infra/moq-sh/install.sh");
		await main.run();
		const second = main.commits[0].sha;
		main.land("nix/runner/image.nix");
		expect((await main.run()).ranges).toEqual({
			gate: { base: second, head: main.commits[0].sha },
			"runner-vm": { base: first, head: main.commits[0].sha },
		});
	});

	test("a red suite is tested, so it waits for its inputs to change", async () => {
		const main = started();
		await main.run({ "runner-vm": "failure" });
		main.land("infra/moq-sh/install.sh");
		expect((await main.run()).suites).not.toContain("runner-vm");
	});

	test("a suite that never finished is still due, with the same base", async () => {
		const main = started();
		await main.run();
		const base = main.commits[0].sha;
		main.land("nix/runner/image.nix");
		await main.run({ "runner-vm": "cancelled" });
		expect(await main.run()).toMatchObject({ suites: ["runner-vm"], ranges: { "runner-vm": { base } } });
	});

	test("the weekly run also tests what landed, so that day needs no other", async () => {
		const main = started();
		await main.run();
		main.land("nix/runner/image.nix");
		expect((await main.run({}, true)).suites.sort()).toEqual([...weekly, "gate", "runner-vm"].sort());
		expect((await main.run()).suites).toEqual([]);
	});

	test("the weekly tier runs whether or not main moved, twice at one commit too", async () => {
		const main = started();
		await main.run();
		expect((await main.run({}, true)).suites.sort()).toEqual([...weekly].sort());
		expect((await main.run({}, true)).suites.sort()).toEqual([...weekly].sort());
		expect((await main.run()).suites).toEqual([]);
		main.land("rs/kio/src/lib.rs");
		expect((await main.run()).suites).not.toContain("tla");
	});

	test("a suite brings those whose uploads it reads", async () => {
		const main = started();
		await main.run();
		main.land("sh/size/report.py");
		const { suites, ranges } = await main.run();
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

describe("history", () => {
	const [old, sha, head] = ["a", "b", "c"].map((digit) => digit.repeat(40));
	const mark = (suite: string, verdict = "green", at = sha) =>
		`quest-v1 schedule ${suite} ${old}..${at} ${verdict} 1`;
	/** Runs newest first, each its record jobs, or its pages of them. */
	const read = async (
		runs: { id: number; run_attempt?: number; head_sha?: string; jobs: (string | object)[] }[],
		suites = ["gate"],
		run = 1000,
	) => {
		const paths: string[] = [];
		const ranges = await history(
			async (path) => {
				paths.push(path);
				const [, id, size, page] = /^actions\/runs\/(\d+)\/jobs\?per_page=(\d+)&page=(\d+)$/.exec(path) ?? [];
				if (!id) return { workflow_runs: runs.map((each) => ({ head_sha: sha, ...each })) };
				const jobs = runs.find((each) => each.id === Number(id))?.jobs ?? [];
				return {
					jobs: jobs
						.slice((Number(page) - 1) * Number(size), Number(page) * Number(size))
						.map((job) => (typeof job === "string" ? { name: job, conclusion: "success" } : job)),
				};
			},
			suites,
			{ run, head },
		);
		return { ranges, paths: paths.slice(1) };
	};

	test("a suite's base is the head of its newest record, and untested without one", async () => {
		const { ranges } = await read(
			[
				{ id: 3, jobs: ["gate / Gate", "unfinished gate x"] },
				{ id: 2, jobs: [mark("gate", "red")] },
				{ id: 1, head_sha: old, jobs: [mark("gate", "green", old), mark("c", "green", old)] },
			],
			["gate", "c", "tla"],
		);
		expect(ranges).toEqual([
			{ suite: "gate", base: sha, head, tested: false },
			{ suite: "c", base: old, head, tested: false },
			{ suite: "tla", base: "root", head, tested: false },
		]);
	});

	test("a suite already tested at the head keeps that run's range", async () => {
		const { ranges } = await read([{ id: 1, head_sha: head, jobs: [mark("gate", "green", head)] }]);
		expect(ranges).toEqual([{ suite: "gate", base: old, head, tested: true }]);
	});

	test("records past the first page count, and forged, failed or unfinished ones do not", async () => {
		const filler = Array(100).fill("gate / Gate");
		const base = async (jobs: (string | object)[]) => (await read([{ id: 1, jobs }])).ranges[0].base;
		expect(await base([...filler, mark("gate")])).toBe(sha);
		const rerun = await read([{ id: 1, run_attempt: 2, jobs: [...filler, mark("gate")] }]);
		expect(rerun).toMatchObject({ ranges: [{ base: sha }], paths: { length: 4 } });
		expect(await base([mark("gate", "green", head)])).toBe("root");
		expect(await base([{ name: mark("gate"), conclusion: "cancelled" }])).toBe("root");
		expect(await base([`unfinished gate ${old}..${sha}`])).toBe("root");
	});

	test("a rerun ignores its own first attempt and later runs", async () => {
		const runs = [7, 6, 5].map((id) => ({
			id,
			head_sha: `${id}`.repeat(40),
			jobs: [mark("gate", "green", `${id}`.repeat(40))],
		}));
		const { ranges, paths } = await read(runs, ["gate"], 6);
		expect(ranges[0].base).toBe("5".repeat(40));
		expect(paths).toHaveLength(1);
	});

	test("reading stops once every suite has a record, a week of runs at a time", async () => {
		const runs = Array.from({ length: 28 }, (_, index) => ({
			id: 28 - index,
			jobs: index === 6 ? [mark("gate"), mark("tla")] : index === 7 ? [mark("c")] : [],
		}));
		// The last weekly run is the seventh back, so the first read reaches it.
		expect((await read(runs, ["gate", "tla"])).paths).toHaveLength(7);
		expect((await read(runs, ["c"])).paths).toHaveLength(14);
		expect((await read(runs, ["mesh"])).paths).toHaveLength(28);
	});

	test("only the newest four weeks of runs are listed", async () => {
		const listed: string[] = [];
		await history(
			async (path) => {
				listed.push(path);
				return { workflow_runs: [] };
			},
			["gate"],
			{ run: 1, head },
		);
		expect(listed).toEqual(["actions/workflows/nightly.yml/runs?event=schedule&branch=main&per_page=28"]);
	});
});
