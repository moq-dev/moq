import { expect, test } from "bun:test";
import { Delivered, type Judged } from "./delivered.ts";
import { MAX_RUNS } from "./ledger.ts";
import { max, min } from "./util/key.ts";

test("add joins neighbouring runs", () => {
	const delivered = new Delivered();
	expect(delivered.add(5n)).toBe(true);
	expect(delivered.add(7n)).toBe(true);
	expect(delivered.runs).toBe(2);
	expect(delivered.add(6n)).toBe(true);
	expect(delivered.runs).toBe(1);
	expect(delivered.add(6n)).toBe(false);
	expect(delivered.add(4n)).toBe(true);
	expect(delivered.add(8n)).toBe(true);
	expect(delivered.runs).toBe(1);
	expect(delivered.has(4n) && delivered.has(8n)).toBe(true);
	expect(delivered.has(3n) || delivered.has(9n)).toBe(false);
	expect(delivered.covers(4n, 9n) && delivered.covers(9n, 9n)).toBe(true);
	expect(delivered.covers(3n, 5n) || delivered.covers(8n, 10n)).toBe(false);
});

test("the extremes are sequences too", () => {
	const delivered = new Delivered();
	const max = BigInt(Number.MAX_SAFE_INTEGER);
	expect(delivered.add(0n)).toBe(true);
	expect(delivered.add(max)).toBe(true);
	expect(delivered.add(max)).toBe(false);
	expect(delivered.runs).toBe(2);
	delivered.forgetBelow(max);
	expect(delivered.runs).toBe(1);
	expect(delivered.aboveGap()).toBeUndefined();
});

test("forgetBelow closes the gaps under the floor", () => {
	const delivered = new Delivered();
	for (const key of [3n, 5n, 6n, 9n, 12n]) delivered.add(key);
	expect(delivered.aboveGap()).toBe(3n);
	delivered.forgetBelow(0n);
	expect(delivered.runs).toBe(4);

	// A floor at a run's start takes the run along.
	delivered.forgetBelow(5n);
	expect(delivered.runs).toBe(3);
	expect(delivered.aboveGap()).toBe(9n);
	expect(delivered.has(4n)).toBe(true);
	expect(delivered.has(7n)).toBe(false);

	// A floor inside a gap keeps the run above it.
	delivered.forgetBelow(11n);
	expect(delivered.runs).toBe(2);
	expect(delivered.has(10n)).toBe(true);
	expect(delivered.aboveGap()).toBe(12n);
	delivered.forgetBelow(13n);
	expect(delivered.runs).toBe(1);
	expect(delivered.aboveGap()).toBeUndefined();
	expect(delivered.add(13n)).toBe(true);
	expect(delivered.runs).toBe(1);
});

test("a run joins every run it touches, leaving the gaps around it", () => {
	const delivered = new Delivered();
	for (const key of [2n, 5n, 9n]) delivered.add(key);
	delivered.addRun(4n, 9n);
	expect(delivered.runs).toBe(2);
	expect([...delivered.gaps(0n, 12n)]).toEqual([
		{ start: 0n, end: 2n },
		{ start: 3n, end: 4n },
		{ start: 10n, end: 12n },
	]);
	delivered.addRun(0n, 0n);
	delivered.addRun(11n, 12n);
	expect([...delivered.gaps(3n, 12n)]).toEqual([
		{ start: 3n, end: 4n },
		{ start: 10n, end: 11n },
	]);
	delivered.addRun(0n, 20n);
	expect(delivered.runs).toBe(1);
	expect([...delivered.gaps(0n, 20n)]).toEqual([]);
});

// The judged groups as a window places them, from `[start, end)` runs.
function judged(...runs: [bigint, bigint][]): Judged {
	return {
		placed: (from, end) =>
			runs
				.filter(([start, stop]) => start < end && stop > from)
				.map(([start, stop]) => ({ start: max(start, from), end: min(stop, end) })),
	};
}

test("a fold reopens only the gaps no range judged", () => {
	const delivered = new Delivered();
	for (const key of [4n, 9n]) delivered.add(key);
	// Ranges hold 2..5 and 6..8 as the fold closes every gap below 9.
	delivered.foldBelow(9n, judged([2n, 5n], [6n, 8n]));
	// A publisher lowering its start still checks the track's verdicts inside the fold.
	expect([...delivered.reportGaps(2n, 10n)]).toEqual([{ start: 2n, end: 9n }]);
	expect([...delivered.gaps(0n, 10n)]).toEqual([]);
	expect(delivered.runs).toBe(4);
	// A range added over 0..9 owes the gaps folded unjudged, never a hand-out nor what the budget judged.
	delivered.reopen(judged([0n, 9n]));
	expect([...delivered.gaps(0n, 10n)]).toEqual([
		{ start: 0n, end: 2n },
		{ start: 5n, end: 6n },
		{ start: 8n, end: 9n },
	]);
	expect(delivered.runs).toBe(3);
	// Folded while the ranges are still being placed, every gap is unjudged; one settled since is not reopened.
	delivered.foldBelow(10n, undefined);
	delivered.addRun(0n, 1n);
	delivered.reopen(judged([0n, 10n]));
	expect([...delivered.gaps(0n, 10n)]).toEqual([
		{ start: 1n, end: 2n },
		{ start: 5n, end: 6n },
		{ start: 8n, end: 9n },
	]);
});

test("a fold never reopens a group handed out", () => {
	const delivered = new Delivered();
	const handed: bigint[] = [];
	// Ranges moving to a fresh group each time, each handed out and folded past by ranges then
	// holding only the live edge.
	for (let key = 10n; key < 100n; key += 10n) {
		handed.push(key);
		delivered.add(key);
		delivered.foldBelow(key + 5n, judged([key + 5n, 1000n]));
	}
	// The floor and a gap around each hand-out.
	expect(delivered.runs).toBe(11);
	// A range added over all of them owes the gaps alone.
	delivered.reopen(judged([0n, 1000n]));
	expect(handed.every((key) => delivered.has(key))).toBe(true);
	expect([...delivered.gaps(0n, 91n)]).toEqual(
		handed.map((key) => ({ start: key === 10n ? 0n : key - 9n, end: key })),
	);
	// Folded again while one range holds only a middle gap, only the others come back.
	delivered.foldBelow(95n, judged([41n, 50n], [95n, 1000n]));
	delivered.reopen(judged([0n, 1000n]));
	expect(delivered.covers(40n, 51n)).toBe(true);
	expect(handed.every((key) => delivered.has(key))).toBe(true);
	expect(delivered.has(39n) || delivered.has(51n)).toBe(false);
});

test("a fold joins the lowest unjudged runs past the limit", () => {
	for (const placed of [true, false]) {
		const delivered = new Delivered();
		const edge = BigInt(3 * MAX_RUNS * 2);
		const most = { runs: 0 };
		for (let key = 1n; key < edge; key += 2n) {
			delivered.add(key);
			delivered.foldBelow(key + 1n, placed ? judged([key + 1n, 2n * edge]) : undefined);
			most.runs = Math.max(most.runs, delivered.runs);
		}
		// The floor beside them.
		expect(most.runs).toBe(MAX_RUNS + 1);
		// The newest stay exact; nothing never handed out is missed among the oldest.
		delivered.reopen(judged([0n, 2n * edge]));
		let exact = true;
		for (let key = edge - BigInt(MAX_RUNS / 2); key < edge; key++)
			exact &&= delivered.has(key) === (key % 2n === 1n);
		expect(exact).toBe(true);
		let missed = false;
		for (let key = 0n; key < edge; key += 2n) missed ||= delivered.has(key);
		expect(missed).toBe(false);
	}
});

test("a reopen closes the gaps no range holds any longer", () => {
	const delivered = new Delivered();
	delivered.add(100n);
	delivered.foldBelow(100n, judged([100n, 1000n]));
	// Lookbacks replaced one by one while none of their groups arrives leave one gap, not one each.
	for (let key = 10n; key < 90n; key += 10n) {
		delivered.reopen(judged([key, key + 1n], [100n, 1000n]));
		expect([...delivered.gaps(0n, 100n)]).toEqual([{ start: key, end: key + 1n }]);
	}
	expect(delivered.runs).toBe(4);
	// While a live join waits as well, which gets back what it holds once it places.
	delivered.reopen(judged([20n, 21n]));
	expect([...delivered.gaps(0n, 100n)]).toEqual([{ start: 20n, end: 21n }]);
	delivered.reopen(judged([20n, 21n], [80n, 81n]));
	expect([...delivered.gaps(0n, 100n)]).toEqual([
		{ start: 20n, end: 21n },
		{ start: 80n, end: 81n },
	]);
});

test("remove splits the runs it cuts", () => {
	const delivered = new Delivered();
	delivered.addRun(2n, 7n);
	for (const key of [9n, 12n]) delivered.add(key);
	delivered.remove(4n, 10n);
	expect([...delivered.gaps(0n, 13n)]).toEqual([
		{ start: 0n, end: 2n },
		{ start: 4n, end: 12n },
	]);
	delivered.addRun(2n, 12n);
	delivered.remove(5n, 6n);
	expect(delivered.has(4n) && !delivered.has(5n) && delivered.has(6n)).toBe(true);
	delivered.remove(13n, 20n);
	delivered.remove(8n, 8n);
	expect(delivered.runs).toBe(2);
});
