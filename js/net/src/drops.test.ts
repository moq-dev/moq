import { expect, test } from "bun:test";
import * as fc from "fast-check";
import { DropSet, Runs } from "./drops.ts";
import type { Run } from "./internal.ts";

type Tagged = Run & { tag: number };

function filled(): Runs<Tagged> {
	const runs = new Runs<Tagged>((a, b) => a.tag === b.tag);
	for (let i = 0n; i < 8n; i++) runs.set(i * 10n, i * 10n + 5n, { start: 0n, end: 0n, tag: Number(i % 2n) });
	return runs;
}

test("drops: clearing ranges in one pass matches clearing each", () => {
	// Whole runs, a run split in two, a prefix, a suffix, and a range spanning runs and gaps.
	const ranges: Run[] = [
		{ start: 0n, end: 5n },
		{ start: 11n, end: 13n },
		{ start: 20n, end: 22n },
		{ start: 24n, end: 31n },
		{ start: 42n, end: 65n },
	];
	const each = filled();
	for (const { start, end } of ranges) each.set(start, end);
	const bulk = filled();
	const { removed, added } = bulk.clear(ranges);
	expect(bulk.all).toEqual(each.all);
	expect(removed.map((run) => run.start)).toEqual([0n, 10n, 20n, 30n, 40n, 50n, 60n]);
	expect(added.map((run) => [run.start, run.end])).toEqual([
		[10n, 11n],
		[13n, 15n],
		[22n, 24n],
		[31n, 35n],
		[40n, 42n],
	]);
});

test("drops: what a change replaced or forgot is reported since its revision, until it is cleared", () => {
	const drops = new DropSet();
	const hole = { reason: "drop" as const };
	drops.set(0n, 10n, hole);
	const before = drops.revision;
	drops.set(4n, 6n);
	drops.set(20n, 30n, hole);
	const extents = (runs: Run[] | undefined) => runs?.map((run) => [run.start, run.end]);
	expect(extents(drops.removedSince(before))).toEqual([[0n, 10n]]);
	expect(drops.removedSince(drops.revision)).toEqual([]);
	// Removals far outnumbering the live runs are cleared, so an older revision rebuilds instead.
	const recent = drops.revision;
	for (let i = 0; i < 100; i++) {
		drops.set(40n, 41n, hole);
		drops.set(40n, 41n);
	}
	expect(drops.removedSince(recent)).toBeUndefined();
	expect(drops.removedSince(drops.revision)).toEqual([]);
});

test("drops: the keys given up, and those gone for good, from a key on stop where a walk of the runs stops", () => {
	const drops = new DropSet();
	let seed = 7;
	const random = (below: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		// The high bits: an LCG's low bits cycle.
		return (seed >>> 16) % below;
	};
	for (let step = 0; step < 400; step++) {
		const start = BigInt(random(64));
		const end = start + BigInt(1 + random(6));
		if (random(5) === 0) drops.clear([{ start, end }]);
		else if (random(4) === 0) drops.set(start, end);
		else
			drops.set(
				start,
				end,
				random(3) === 0
					? { reason: "skip" }
					: random(3) === 0
						? { reason: "old", maxAge: 100 }
						: { reason: random(2) === 0 ? "drop" : "old" },
			);
		for (let from = 0n; from < 72n; from++) {
			let at = from;
			for (const run of drops.overlapping(from, 1000n)) {
				if (run.start > at) break;
				at = run.end;
			}
			expect(drops.coveredFrom(from)).toBe(at);
			expect(drops.covers(from, at)).toBe(true);
			expect(drops.covers(from, at + 1n)).toBe(false);
			// A stale run is given up only within its budget.
			for (const budget of [50, 500]) {
				let gone = from;
				for (const run of drops.overlapping(from, 1000n)) {
					if (run.start > gone || (run.maxAge !== undefined && budget > run.maxAge)) break;
					gone = run.end;
				}
				expect(drops.givenUp(from, gone, budget)).toBe(true);
				expect(drops.givenUp(from, gone + 1n, budget)).toBe(false);
			}
		}
	}
});

test("drops: skips cover a span across adjacent skip runs, but stop at another reason", () => {
	const drops = new DropSet();
	drops.set(0n, 2n, { reason: "skip" });
	drops.set(2n, 4n, { reason: "drop" });
	expect(drops.skipsCover(0n, 4n)).toBe(false);
	drops.set(2n, 4n, { reason: "skip", received: true });
	expect(drops.size).toBe(2);
	expect(drops.skipsCover(0n, 4n)).toBe(true);
});

// Whether or not the set has room to remember a skip, `skippedSince` never misses one, and for a watched key
// it counts nothing but that key's first. Mirrors the Rust `a_watched_group_counts_only_its_own_first_skip`.
test.each([true, false])("drops: a watched key counts only its own first skip, forgotten: %p", (forgets) => {
	const run = fc.tuple(fc.nat(2), fc.bigInt(0n, 11n), fc.bigInt(1n, 3n));
	void fc.assert(
		fc.property(fc.array(run, { maxLength: 40 }), (ops) => {
			const drops = new DropSet();
			// What a range could be asked at: between the operations.
			const revisions = [drops.revision];
			// Each skip of each key that said something new, and when each watched key's watch began.
			const skips = new Map<bigint, number[]>();
			let watched = new Map<bigint, number>();
			for (const [op, start, length] of ops) {
				const keys = Array.from({ length: Number(length) }, (_, i) => start + BigInt(i));
				if (op === 0) {
					drops.watchSkips(keys);
					watched = new Map(keys.map((key) => [key, watched.get(key) ?? drops.revision]));
				} else {
					const fresh = keys.filter((key) => !drops.at(key));
					for (const key of fresh) drops.set(key, key + 1n, { reason: "skip" });
					for (const key of fresh) skips.set(key, [...(skips.get(key) ?? []), drops.revision]);
					if (forgets) drops.clear([{ start, end: start + length }]);
				}
				revisions.push(drops.revision);
				for (let key = 0n; key < 16n; key++) {
					const of = skips.get(key) ?? [];
					const from = watched.get(key);
					for (const revision of revisions) {
						const since = drops.skippedSince(key, revision);
						if (of.length > 0 && of[0] > revision && !since)
							throw new Error(`missed the skip of ${key} since ${revision}`);
						if (from === undefined || revision < from) continue;
						// One remembered as the watch began is already final.
						const known = !forgets && of.length > 0 && of[0] <= from;
						const first = known ? undefined : of.find((at) => at > from);
						expect(since).toBe(first !== undefined && first > revision);
					}
				}
			}
		}),
		{ numRuns: 200 },
	);
});
