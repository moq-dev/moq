import { expect, test } from "bun:test";
import { readRecords } from "./batch.ts";
import { changes, type Issue, type Job } from "./incidents.ts";

const [base, head] = ["a".repeat(40), "b".repeat(40)];
const job = (name: string, conclusion = "success"): Job => ({ name, conclusion, html_url: `https://job/${name}` });
const red = (suite: string) => job(`quest-v1 schedule ${suite} ${base}..${head} red 1`);
const green = (suite: string) => job(`quest-v1 schedule ${suite} ${base}..${head} green 1`);
const run = (id: number) => ({ id, url: `https://run/${id}` });
const issue = (suite: string, last: number, state: "open" | "closed" = "open"): Issue => ({
	number: last,
	title: `Nightly suite ${suite} is failing`,
	body: `text\n<!-- nightly-run ${last} -->`,
	state,
	html_url: "https://issue",
});
const apply = (id: number, jobs: Job[], issues: Issue[] = []) =>
	changes("moq-dev/moq", run(id), jobs, issues, new Set(["gate"]));

test("a red suite opens an incident naming its range and its failing jobs", () => {
	const jobs = [
		red("gate"),
		green("ts"),
		job("gate / Gate", "failure"),
		job("gate / Other"),
		job("ts / TS", "failure"),
	];
	const [change, ...rest] = apply(5, jobs);
	expect(rest).toEqual([]);
	if (change.action !== "open") throw new Error(change.action);
	expect(change.title).toBe("Nightly suite gate is failing");
	expect(change.body).toContain(`https://github.com/moq-dev/moq/compare/${base}...${head}`);
	expect(change.body).toContain("- [Gate](https://job/gate / Gate)");
	expect(change.body).not.toContain("Other");
	expect(change.body).not.toContain("TS");
	expect(change.body).toContain("questline's `0`");
	expect(change.body).toContain("<!-- nightly-run 5 -->");
});

test("a signal-only suite's incident says no release waits on it", () => {
	const [change] = apply(5, [red("interop")]);
	expect(change).toMatchObject({ action: "open", body: expect.stringContaining("Signal only") });
});

test("a suite failing again updates its open incident", () => {
	expect(apply(6, [red("gate")], [issue("gate", 5)])).toMatchObject([{ action: "update", issue: { number: 5 } }]);
});

test("a batch that skipped a suite leaves its incident alone", () => {
	expect(apply(6, [green("ts"), job("gate / Gate", "skipped")], [issue("gate", 5)])).toEqual([]);
});

test("only a run that ran the suite and passed closes its incident", () => {
	const [change] = apply(6, [green("gate")], [issue("gate", 5), issue("ts", 5)]);
	expect(change).toMatchObject({ action: "close", suite: "gate", body: "text\n<!-- nightly-run 6 -->" });
	expect(apply(6, [green("gate")], [issue("gate", 5, "closed")])).toEqual([]);
	// Quieter than closing: a timeout says nothing about the suite.
	const late = apply(6, [job(`unfinished gate ${base}..${head}`)], [issue("gate", 5)]);
	expect(late).toMatchObject([{ action: "update", body: expect.stringContaining("timed out") }]);
});

test("rerunning an old run never overrides a newer verdict", () => {
	expect(apply(5, [green("gate")], [issue("gate", 6)])).toEqual([]);
	expect(apply(5, [red("gate")], [issue("gate", 6, "closed")])).toEqual([]);
	// The same run's rerun does.
	expect(apply(6, [green("gate")], [issue("gate", 6)])).toMatchObject([{ action: "close" }]);
	// A new failure after a resolved one is a new incident.
	expect(apply(7, [red("gate")], [issue("gate", 6, "closed")])).toMatchObject([{ action: "open" }]);
});

test("a run that failed before recording anything is an incident until one records", () => {
	const [change] = apply(5, [job("Batch", "failure")]);
	expect(change).toMatchObject({ action: "open", title: "Nightly failed before testing anything" });
	const open = { ...issue("gate", 5), title: "Nightly failed before testing anything" };
	expect(apply(6, [red("ts")], [open]).map(({ action, suite }) => `${action} ${suite}`)).toEqual([
		"close batch",
		"open ts",
	]);
});

test("only a whole record name counts", () => {
	const names = [`x quest-v1 schedule gate ${base}..${head} red 1`, "$" + "{{ matrix.record }}", "gate / Gate"];
	expect(readRecords(names.map((name) => job(name)))).toEqual([]);
	expect(readRecords([job(`quest-v1 schedule gate root..${head} green 1`)])).toEqual([
		{ suite: "gate", base: "root", head, verdict: "green" },
	]);
});
