import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Counts, Cover } from "./cover.ts";
import { Interval, Ranges, Times } from "./ranges.ts";
import type { Range, Start } from "./track.ts";
import { max, min, UNBOUNDED } from "./util/key.ts";
import { rangeKey, union } from "./window.ts";

// A seeded generator, so a failure reproduces.
function rng(seed: number): (below: number) => number {
	let state = seed >>> 0;
	return (below) => {
		state = (state + 0x6d2b79f5) >>> 0;
		let t = state;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return (((t ^ (t >>> 14)) >>> 0) / 2 ** 32) * below;
	};
}

// Each change reports exactly whether the union moved, and the union matches a full fold of what
// is held: time ranges, live joins, and ranges from the oldest group, each at a policy.
//
// Each round draws how many policies are asked and how many ranges are held, since one policy
// reports a class's own changes while several check them against higher policies, and few held
// ranges collide more.
// The seed catches every hand-made off-by-one in `Ranges` by step 5,000 of these 10,000 (most
// within 1,000), where a single round over all policies at a steady ~24 held missed a third of them
// in twice the steps.
test("the incremental union matches a full fold", () => {
	const random = rng(0x72616e67);
	const int = (below: number) => Math.floor(random(below));
	const start = (): Start | undefined => {
		const kind = int(10);
		if (kind === 0) return undefined;
		if (kind <= 2) return { live: { min: Duration.millis(int(3)), max: Duration.millis(int(3)) } };
		return BigInt(int(12));
	};
	const keys = (ranges: readonly Range[]) => ranges.map(rangeKey);
	for (let round = 0; round < 50; round++) {
		const policies = [0, 1, 2].flatMap((priority) => [
			{ priority, ascending: false },
			{ priority, ascending: true },
		]);
		for (let i = policies.length - 1; i > 0; i--) {
			const j = int(i + 1);
			[policies[i], policies[j]] = [policies[j], policies[i]];
		}
		policies.length = 1 + int(policies.length);
		const cap = 1 + int(16);
		const ranges = new Ranges();
		const held: Range[] = [];
		let before: string[] = [];
		for (let step = 0; step < 200; step++) {
			let changed: boolean;
			if (held.length === 0 || random(1) < (held.length < cap ? 0.65 : 0.35)) {
				const range: Range = {};
				const from = start();
				if (from !== undefined) range.start = from;
				if (random(1) < 0.6) range.end = BigInt(int(12));
				const { priority, ascending } = policies[int(policies.length)];
				if (priority !== 0) range.priority = priority;
				if (ascending) range.order = "ascending";
				held.push(range);
				changed = ranges.add(range);
			} else {
				const [range] = held.splice(int(held.length), 1);
				changed = ranges.remove(range);
			}
			const after = keys(union(held));
			// Read the union only some steps, so a change also lands on one never read.
			if (random(1) < 0.5) expect(keys(ranges.union())).toEqual(after);
			expect(changed).toBe(!Bun.deepEquals(before, after));
			before = after;
		}
	}
});

// A live join reaches back by its max age alone, so the history beside it stays asked, and the widest
// takes in the rest, unless a reader starts at the oldest group. Mirrors the Rust
// `combined_ranges_union`.
test("a live join covers only a narrower one", () => {
	const live = (max: number, min: number | null = null): Range => ({
		start: { live: { min: min === null ? null : Duration.secs(min), max: Duration.secs(max) } },
	});
	const history = { start: 2n, end: 4n };
	expect(union([history, live(2), live(5), live(0), live(2)])).toEqual([history, live(5)]);
	expect(union([history, live(2), {}])).toEqual([{}]);
	// What a caller still puts in `min` splits nothing.
	expect(union([live(2, 0), live(5, 1)])).toEqual([live(5)]);
	// A join with an end is a range of its own, its max measured from there.
	const bounded = { ...live(2), end: 9n };
	expect(union([live(2), bounded])).toEqual([live(2), bounded]);
});

// A range folds only into ranges at a policy covering its own: a higher priority, or the same one in
// its order or newest first. Mirrors the Rust `a_range_folds_only_into_a_covering_policy`.
test("a range folds only into a covering policy", () => {
	const at = (range: Range, priority: number, order: "ascending" | "descending"): Range => {
		const out: Range = { ...range };
		if (priority !== 0) out.priority = priority;
		if (order === "ascending") out.order = order;
		return out;
	};
	const wide = { start: 0n };
	const narrow = { start: 5n, end: 9n };
	// A higher priority covers a lower one in either order.
	expect(union([at(wide, 2, "ascending"), at(narrow, 1, "descending")])).toEqual([at(wide, 2, "ascending")]);
	// Newest first covers oldest first at one priority, never the other way around.
	expect(union([at(wide, 1, "descending"), at(narrow, 1, "ascending")])).toEqual([at(wide, 1, "descending")]);
	expect(union([at(wide, 1, "ascending"), at(narrow, 1, "descending")])).toEqual([
		at(wide, 1, "ascending"),
		at(narrow, 1, "descending"),
	]);
	// A lower priority never covers a higher one, and both stay asked.
	expect(union([at(wide, 0, "descending"), at(narrow, 3, "ascending")])).toEqual([
		at(wide, 0, "descending"),
		at(narrow, 3, "ascending"),
	]);
	// Changing one range's policy moves the union by that range alone.
	const ranges = new Ranges();
	expect(ranges.add(at(wide, 0, "descending"))).toBe(true);
	expect(ranges.add(at(narrow, 0, "descending"))).toBe(false);
	expect(ranges.add(at(narrow, 3, "descending"))).toBe(true);
	expect(ranges.remove(at(narrow, 0, "descending"))).toBe(false);
	expect(ranges.union()).toEqual([at(wide, 0, "descending"), at(narrow, 3, "descending")]);
});

// A range from the oldest group with an end takes in every one ending before it, so only the furthest
// end moves the union. Mirrors the Rust `ranges_from_the_oldest_keep_only_the_furthest_end`.
test("ranges from the oldest keep only the furthest end", () => {
	const oldest = (end: bigint): Range => ({ end });
	expect(union([oldest(5n), oldest(3n), oldest(5n)])).toEqual([oldest(5n)]);
	const ranges = new Ranges();
	expect(ranges.add(oldest(3n))).toBe(true);
	expect(ranges.add(oldest(5n))).toBe(true);
	expect(ranges.add(oldest(4n))).toBe(false);
	expect(ranges.add(oldest(5n))).toBe(false);
	expect(ranges.union()).toEqual([oldest(5n)]);
	expect(ranges.remove(oldest(5n))).toBe(false);
	expect(ranges.remove(oldest(3n))).toBe(false);
	expect(ranges.remove(oldest(5n))).toBe(true);
	expect(ranges.union()).toEqual([oldest(4n)]);
});

// A one-policy time range from `start` through `end`.
const time = (priority: number, start: bigint, end?: bigint): Range => {
	const range: Range = { start };
	if (end !== undefined) range.end = end;
	if (priority !== 0) range.priority = priority;
	return range;
};

// Higher policies hide a run only when together they cover all of it, before or after the edit.
// Mirrors the Rust `higher_policies_cover_the_whole_merged_run_together`.
test("higher policies cover the whole merged run together", () => {
	const ranges = new Ranges();
	expect(ranges.add(time(2, 0n, 3n))).toBe(true);
	expect(ranges.add(time(1, 4n, 7n))).toBe(true);
	const middle = time(0, 2n, 6n);
	expect(ranges.add(middle)).toBe(false);
	expect(ranges.remove(middle)).toBe(false);
	const tail = time(0, 7n, 8n);
	expect(ranges.add(tail)).toBe(true);
	// The visible tail now starts earlier, then shrinks back.
	expect(ranges.add(middle)).toBe(true);
	expect(ranges.remove(middle)).toBe(true);
	expect(ranges.remove(tail)).toBe(true);
	// Rejoining a policy must still see edits at the two remaining.
	expect(ranges.remove(time(1, 4n, 7n))).toBe(true);
	expect(ranges.add(time(1, 5n, 7n))).toBe(true);
	// There is now a hole at 4.
	expect(ranges.add(middle)).toBe(true);
});

// A run through the last start covers every group, as an open one does, and survives losing the
// range that opened it. Mirrors the Rust `overlapping_ranges_cover_through_the_last_start`.
test("overlapping ranges cover through the last start", () => {
	const ranges = new Ranges();
	const left = time(2, 0n, 8n);
	const right = time(2, 4n, UNBOUNDED - 1n);
	const all = time(0, 0n);
	expect(ranges.add(left)).toBe(true);
	expect(ranges.add(right)).toBe(true);
	expect(ranges.add(time(1, 1n, 3n))).toBe(false);
	expect(ranges.add(all)).toBe(false);
	expect(ranges.remove(left)).toBe(true);
	// Start zero is exposed.
	expect(ranges.remove(all)).toBe(true);
	expect(ranges.add(time(1, 0n, 0n))).toBe(true);
	expect(ranges.add(all)).toBe(false);
	expect(ranges.remove(right)).toBe(true);
	expect(ranges.remove(all)).toBe(true);
});

// Retuning one of thousands of disjoint ranges between policies, or adding and removing one range
// over all of them, folds nothing and walks only the paths to its boundaries. Mirrors the Rust
// `mixed_policy_edits_only_visit_boundary_paths`.
test("mixed-policy edits only visit boundary paths", () => {
	const n = 8192n;
	const ranges = new Ranges();
	for (let i = 0n; i < n; i++) ranges.add(time(0, 2n * i, 2n * i));
	const item = time(0, n, n);
	const retuned = time(1, n, n);
	const wide = time(1, 0n, 2n * n);
	// Two 64-level index paths per edit, and one query's.
	const limit = 4 * 65;
	const folds = [spyOn(Ranges.prototype, "union"), spyOn(Cover.prototype, "runs")];
	const visits = [spyOn(Interval.prototype, "shift"), spyOn(Interval.prototype, "covered")];
	const count = () => visits.reduce((total, spy) => total + spy.mock.calls.length, 0);
	const reset = () => {
		for (const spy of visits) spy.mockClear();
	};
	try {
		for (const policies of [2, 3]) {
			reset();
			expect(ranges.add(time(policies - 1, 2n * n + 2n, 2n * n + 2n))).toBe(true);
			expect(count()).toBeLessThan(limit);
			for (const [old, next] of [
				[item, retuned],
				[retuned, item],
			]) {
				reset();
				expect(ranges.remove(old)).toBe(true);
				expect(ranges.add(next)).toBe(true);
				expect(count()).toBeLessThan(2 * limit);
			}
			reset();
			expect(ranges.add(wide)).toBe(true);
			expect(ranges.remove(wide)).toBe(true);
			expect(count()).toBeLessThan(2 * limit);
		}
		for (const spy of folds) expect(spy).not.toHaveBeenCalled();
	} finally {
		for (const spy of [...folds, ...visits]) spy.mockRestore();
	}
});

// Mirrors the Rust `sparse_timestamps_only_store_points_and_branch_nodes`.
test("sparse time ranges only store their keys and branch points", () => {
	const times = new Times();
	const n = 8192;
	// Spread over the whole key space by reversing each index's bits.
	const keys = Array.from({ length: n }, (_, i) =>
		BigInt.asUintN(64, BigInt(`0b${i.toString(2).padStart(64, "0").split("").reverse().join("")}`)),
	);
	for (const key of keys) times.shift(1, key, key, 1);
	expect(times.size()).toBe(2 * n - 1);
	// Compressed edges leave gaps, which a wide range doesn't fill.
	expect(times.covered(0, 0n, UNBOUNDED - 1n)).toBe(false);
	times.shift(2, 0n, UNBOUNDED - 1n, 1);
	expect(times.covered(1, 0n, UNBOUNDED - 1n)).toBe(true);
	expect(times.covered(2, keys[1], keys[1])).toBe(false);
	times.shift(2, 0n, UNBOUNDED - 1n, -1);
	for (const key of keys) expect(times.covered(0, key, key)).toBe(true);
	// Removing half leaves no node with a single child behind.
	for (const key of keys.filter((_, i) => i % 2 === 1)) times.shift(1, key, key, -1);
	expect(times.size()).toBe(n - 1);
	for (const key of keys.filter((_, i) => i % 2 === 0)) times.shift(1, key, key, -1);
	expect(times.size()).toBe(0);
});

// Every query matches a count kept per key.
test("a cover answers as its counts do", () => {
	const random = rng(0x636f76);
	const int = (below: number) => Math.floor(random(below));
	const keys = 40;
	const cover = new Cover();
	const counts = new Array<number>(keys + 1).fill(0);
	const held: [number, number][] = [];
	for (let step = 0; step < 5_000; step++) {
		if (held.length === 0 || random(1) < 0.55) {
			const start = int(keys);
			// The last key stands for open.
			const end = start + 1 + int(keys - start);
			held.push([start, end]);
			for (let key = start; key < (end === keys ? keys + 1 : end); key++) counts[key]++;
			cover.add(BigInt(start), end === keys ? UNBOUNDED : BigInt(end), 1);
		} else {
			const [[start, end]] = held.splice(int(held.length), 1);
			for (let key = start; key < (end === keys ? keys + 1 : end); key++) counts[key]--;
			cover.add(BigInt(start), end === keys ? UNBOUNDED : BigInt(end), -1);
		}
		const key = (index: number) => (index >= keys ? UNBOUNDED : BigInt(index));
		const runs: { start: bigint; end: bigint }[] = [];
		for (let index = 0; index < keys; index++) {
			if (counts[index] === 0) continue;
			const last = runs.at(-1);
			if (last && last.end === BigInt(index)) last.end = key(index + 1);
			else runs.push({ start: BigInt(index), end: key(index + 1) });
		}
		const from = int(keys);
		const to = from + int(keys - from + 1);
		const clipped = runs
			.filter((run) => run.end > BigInt(from) && run.start < key(to))
			.map((run) => ({
				start: max(run.start, BigInt(from)),
				end: min(run.end, key(to)),
			}))
			.filter((run) => run.start < run.end);
		expect(cover.runs(BigInt(from), key(to))).toEqual(clipped);
		expect(cover.contains(BigInt(from))).toBe(counts[from] > 0);
		expect(cover.next(BigInt(from))).toEqual(
			runs.find((run) => run.end > BigInt(from)) &&
				(counts[from] > 0 ? BigInt(from) : runs.find((run) => run.start > BigInt(from))?.start),
		);
		const holding = runs.find((run) => run.start <= BigInt(from) && BigInt(from) < run.end);
		if (holding) expect(cover.run(BigInt(from))).toEqual(holding);
		else expect(() => cover.run(BigInt(from))).toThrow();
		expect(cover.lowest()).toEqual(runs[0]?.start);
		expect(cover.end()).toBe(runs.at(-1)?.end ?? 0n);
		expect(cover.openFrom()).toEqual(runs.at(-1)?.end === UNBOUNDED ? runs.at(-1)?.start : undefined);
		const least = Math.min(...counts.slice(from, Math.max(to, from + 1)));
		expect(cover.least(BigInt(from), key(Math.max(to, from + 1)))).toBe(least);
	}
});

test("counts track their lowest and highest key", () => {
	const counts = new Counts<number>();
	expect(counts.add(3)).toBe(true);
	expect(counts.add(3)).toBe(false);
	expect(counts.add(-1)).toBe(true);
	expect([counts.first(), counts.last()]).toEqual([-1, 3]);
	expect(counts.remove(3)).toBe(false);
	expect(counts.remove(3)).toBe(true);
	expect(counts.remove(3)).toBe(false);
	expect([counts.first(), counts.last()]).toEqual([-1, -1]);
});
