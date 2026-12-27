import { describe, expect, test } from "bun:test";
import { cpSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Duration } from "@moq/clock";
import { NO_MAX_DELAY } from "./internal.ts";
import type { Live, Range } from "./track.ts";
import { UNBOUNDED } from "./util/key.ts";
import {
	AT_KEYS,
	asked,
	type Containing,
	clamped,
	EMPTY,
	type Found,
	type Holdings,
	isEmpty,
	isLatest,
	isLive,
	joinsLive,
	liveStart,
	type Reach,
	type Run,
	rangeKey,
	rangesEnd,
	rangesOf,
	rangesStart,
	span,
	UNHELD,
	type Unplaced,
	union,
	Window,
	wireRanges,
	wireSpan,
} from "./window.ts";

const time = (start: bigint): bigint => start;

/** A range from `start` through `end`, an omitted start being the oldest group, and an omitted end open. */
const range = (start: bigint | undefined, end?: bigint): Range => {
	const out: Range = {};
	if (start !== undefined) out.start = start;
	if (end !== undefined) out.end = end;
	return out;
};

/** Groups from `start` up to the exclusive `end`, or onward for undefined. */
const groups = (start: bigint, end?: bigint): Range =>
	range(time(start), end === undefined ? undefined : time(end - 1n));

/** A live join under a max of `ms`, or no limit for null, through `end` or onward for undefined. */
const live = (ms: number | null, end?: bigint): Range => {
	const out: Range = { start: liveStart(ms ?? NO_MAX_DELAY) };
	if (end !== undefined) out.end = end;
	return out;
};

const ascending = (a: bigint, b: bigint) => (a < b ? -1 : a > b ? 1 : 0);

/**
 * The group starts a hop holds, the key runs its producer skipped, whether a handler serves its
 * history, where the dropped prefix ends, which places a time below it before every group, and how
 * far back a live join reaches.
 */
class Keys implements Holdings {
	held: Set<bigint>;
	// Where the whole groups among them ended.
	ended = new Map<bigint, bigint>();
	skipped: Run[] = [];
	done = false;
	looks = false;
	dropped = 0n;
	// Undefined for every group held.
	back?: Reach;
	// Where a finite live join's cutoff falls, if a handler can look it up.
	cutoffAt?: bigint;
	// Whether an upstream has yet to say which group is the latest.
	awaits = false;

	constructor(held: Iterable<bigint> = []) {
		this.held = new Set(held);
	}

	#sorted(): bigint[] {
		return [...this.held].sort(ascending);
	}

	resolves(): boolean {
		return true;
	}

	containing(at: bigint): Containing {
		const sorted = this.#sorted();
		const group = sorted.filter((key) => key <= at).at(-1);
		if (group !== undefined) {
			const end = this.ended.get(group);
			return { at: end !== undefined && at > group && end <= at ? end : group };
		}
		return sorted.length === 0 && at >= this.dropped ? "unknown" : "before";
	}

	unplaced(): Unplaced {
		return { runs: this.held.size === 0 ? [{ start: this.dropped, end: UNBOUNDED }] : [], mark: 0 };
	}

	nextStart(from: bigint): bigint | undefined {
		return this.#sorted().find((key) => key >= from);
	}

	reach(): Reach {
		return this.back ?? { held: "oldest" };
	}

	cutoff(): bigint | undefined {
		return this.cutoffAt;
	}

	awaitsLatest(): boolean {
		return this.awaits;
	}

	complete(): boolean {
		return this.done;
	}

	looksUp(): boolean {
		return this.looks;
	}

	gone(start: bigint, end: bigint): boolean {
		return this.neverProduced(start, end);
	}

	neverProduced(start: bigint, end: bigint): boolean {
		return end <= start || this.skipped.some((run) => run.start <= start && end <= run.end);
	}
}

/** A hop holding every group from 0 through the latest, as contiguous starts do. */
const CONTIGUOUS: Holdings = {
	resolves: () => true,
	containing: (at) => ({ at }),
	nextStart: (from) => from,
	complete: () => false,
};

const keys = (from: bigint, to: bigint): bigint[] => {
	const out: bigint[] = [];
	for (let key = from; key < to; key++) out.push(key);
	return out;
};

const covered = (window: Window, of: Iterable<bigint>): bigint[] => [...of].filter((key) => window.contains(key));

describe("Window", () => {
	test("disjoint ranges cover only their groups; the gap between them is out", () => {
		const held = new Keys(keys(0n, 10n));
		const window = new Window([groups(2n, 4n), groups(7n)], 9n, held);
		expect(covered(window, keys(0n, 10n))).toEqual([2n, 3n, 7n, 8n, 9n]);
		expect(window.floor()).toBe(2n);
		expect(window.end()).toBeUndefined();
		expect(window.runs(3n)).toEqual([
			{ start: 3n, end: 4n },
			{ start: 7n, end: UNBOUNDED },
		]);
		expect(window.runs(0n, 10n)).toEqual([
			{ start: 2n, end: 4n },
			{ start: 7n, end: 10n },
		]);
		expect(window.runs(4n, 7n)).toEqual([]);
		expect(window.next(4n)).toBe(7n);
		expect(window.resolved()).toEqual([
			{ start: 2n, end: 4n, floored: true },
			{ start: 7n, end: undefined, floored: true },
		]);
		// Delivery starting inside a range raises its start; past its end leaves it none.
		expect(window.starts(3n)).toEqual([3n, 7n]);
		expect(window.starts(5n)).toEqual([undefined, 7n]);

		// Nothing asked for is nothing in range, floored nowhere.
		const empty = new Window([], undefined, held);
		expect(covered(empty, keys(0n, 4n))).toEqual([]);
		expect([empty.floor(), empty.end()]).toEqual([0n, 0n]);
	});

	test("time anchors name groups by their starts", () => {
		let held = new Keys([0n, 33n, 66n, 99n]);
		let window = new Window([range(time(50n), time(70n))], 99n, held);
		expect(covered(window, held.held)).toEqual([33n, 66n]);
		expect(window.settled).toBe(true);
		expect(window.resolved()).toEqual([{ start: 33n, end: 71n, floored: true }]);

		// A start exactly on a group names that group, and an end on one includes it.
		window = new Window([range(time(33n), time(66n))], 99n, held);
		expect(covered(window, held.held)).toEqual([33n, 66n]);

		// An end before its start is empty.
		window = new Window([range(time(66n), time(33n))], 99n, held);
		expect(covered(window, held.held)).toEqual([]);

		// Before every start held: reach back to the group containing it, naming no floor.
		held = new Keys([10n, 20n]);
		window = new Window([range(time(5n))], 20n, held);
		expect(covered(window, held.held)).toEqual([10n, 20n]);
		expect([window.floor(), window.start()]).toEqual([0n, undefined]);
		// Nothing below its time.
		expect(window.missable(0n)[0]).toEqual({ start: 5n, end: UNBOUNDED });
	});

	// Mirrors the Rust `a_live_join_with_no_max_age_starts_at_the_latest_group`.
	test("a live join with no max age starts at the latest group", () => {
		const held = new Keys([0n, 33n, 66n, 99n]);
		// The oldest group, naming no floor, needing no latest group.
		const oldest = new Window([{}], undefined, held);
		expect([oldest.floor(), oldest.start(), oldest.settled]).toEqual([0n, undefined, true]);
		const window = new Window([live(0)], 99n, held);
		expect([covered(window, held.held), window.start()]).toEqual([[99n], 99n]);
	});

	// Any other live join reaches back over every group held, whatever its max, which alone gives them
	// up; the deprecated `min` says nothing. Mirrors the Rust
	// `a_live_join_reaches_back_whatever_its_max_age`.
	test("a live join reaches back whatever its max age", () => {
		const held = new Keys([33n, 66n, 99n]);
		for (const min of [null, Duration.ZERO, Duration.millis(40)]) {
			for (const max of [null, Duration.millis(40)]) {
				const window = new Window([{ start: { live: { min, max } } }], 99n, held);
				expect(covered(window, [0n, 33n, 66n, 99n])).toEqual([0n, 33n, 66n, 99n]);
				expect([window.start(), window.budget().at(33n)]).toEqual([
					undefined,
					max === null ? NO_MAX_DELAY : 40,
				]);
			}
			const latest = new Window([{ start: { live: { min, max: Duration.ZERO } } }], 99n, held);
			expect(covered(latest, [0n, 33n, 66n, 99n])).toEqual([99n]);
		}
	});

	test("a finite live join uses a local time cutoff for history", () => {
		const held = new Keys([0n, 90_000n]);
		held.looks = true;
		held.cutoffAt = 70_000n;
		const window = new Window([live(30_000)], 100_000n, held);
		expect(window.lookups()).toEqual([{ time: 70_000n, floor: 1n }]);
	});

	// Mirrors the Rust `a_live_join_passes_the_pause_its_cutoff_lies_in`.
	test("a live join passes the pause its cutoff lies in", () => {
		const cold = () => {
			const held = new Keys([0n, 90_000n]);
			held.looks = true;
			held.cutoffAt = 70_000n;
			return held;
		};
		const ranges = [live(30_000), { start: 70_000n }];
		const starts = (window: Window) => window.resolved().map((resolved) => resolved?.start);
		for (const end of [2000n, 69_999n, 70_000n]) {
			// Answered, whatever the cache holds of that group.
			const answered = new Window(ranges, 90_000n, cold());
			expect(answered.found(70_000n, { kind: "ended", end }, cold())).toBe(true);
			expect(starts(answered)).toEqual([70_000n, end]);

			// Held, with the pause skipped.
			const held = cold();
			held.ended.set(0n, end);
			held.skipped.push({ start: end, end: 90_000n });
			const window = new Window(ranges, 90_000n, held);
			expect(window.lookups()).toEqual([]);
			expect(starts(window)).toEqual([70_000n, end]);
		}

		// Ending past the cutoff, the group contains it.
		const spanning = cold();
		spanning.ended.set(0n, 70_001n);
		spanning.skipped.push({ start: 1n, end: 90_000n });
		expect(starts(new Window(ranges, 90_000n, spanning))).toEqual([0n, 0n]);

		// Until its End says which, only it is held back.
		const probing = new Window(ranges, 90_000n, cold());
		expect(probing.holdBack(70_000n, 1000n)).toBe(true);
		expect(covered(probing, [0n, 1000n, 1001n, 90_000n])).toEqual([1001n, 90_000n]);
		expect(probing.missable(0n)[0]?.start).toBe(70_000n);
		expect(probing.found(70_000n, { kind: "group", group: 1000n }, cold())).toBe(true);
		expect(starts(probing)).toEqual([1000n, 1000n]);

		// One the feed brought since the history was asked may contain it too.
		const fed = cold();
		const window = new Window([live(30_000)], 90_000n, fed);
		fed.held.add(69_000n);
		expect(window.found(70_000n, { kind: "ended", end: 2000n }, fed)).toBe(true);
		expect(starts(window)).toEqual([69_000n]);

		// Given up, what lands in the pause is read without asking for it.
		const refused = cold();
		refused.ended.set(0n, 2000n);
		const given = new Window([live(30_000)], 90_000n, refused);
		expect(given.lookups()).toEqual([{ time: 70_000n, floor: 2000n }]);
		expect(given.found(70_000n, { kind: "gaveUp" }, refused)).toBe(true);
		expect([0n, 1000n, 69_000n].map((key) => given.contains(key))).toEqual([false, false, true]);
		expect(given.missable(0n)[0]?.start).toBe(70_000n);
	});

	test("a live join does not retry a lookup after giving up on an empty cache", () => {
		const empty = new Keys();
		empty.looks = true;
		empty.cutoffAt = 70_000n;
		const window = new Window([live(30_000)], 90_000n, empty);
		expect(window.found(70_000n, { kind: "gaveUp" }, empty)).toBe(true);
		expect(window.lookups()).toEqual([]);
		empty.held.add(90_000n);
		expect(window.settle(90_000n, empty)).toBe(true);
		expect(window.lookups()).toEqual([]);
	});

	// On a copy whose upstream says how far back it reaches, a live join starts at the oldest group it
	// named, reading nothing until it does. Mirrors the Rust `a_copy_reaches_back_as_far_as_its_upstream`.
	test("a copy reaches back as far as its upstream", () => {
		const held = new Keys([66n, 99n]);
		held.back = "unknown";
		const window = new Window([live(40)], 99n, held);
		expect([window.reaching, window.contains(99n), window.resolved()]).toEqual([true, false, [undefined]]);
		expect(window.unsettled()).toEqual(new Set([0n]));
		expect(window.settle(99n, held)).toBe(false);
		// The latest group alone needs no answer once the copy knows which it is.
		expect(new Window([live(0)], 99n, held).start()).toBe(99n);

		held.back = { upstream: 33n };
		expect(window.settle(99n, held)).toBe(true);
		expect([window.reaching, window.start()]).toEqual([false, 33n]);
		// Resolved once: a later answer never moves it.
		held.back = { upstream: 0n };
		expect(window.settle(99n, held)).toBe(false);
		expect(window.start()).toBe(33n);

		// Which group that is may be unknown too: a group held is no reason to join at it.
		held.awaits = true;
		const latest = new Window([live(0)], 99n, held);
		expect([latest.reaching, latest.contains(99n)]).toEqual([true, false]);
		held.awaits = false;
		expect(latest.settle(99n, held)).toBe(true);
		expect(latest.start()).toBe(99n);
	});

	// An ended copy no feed brought a group asks which one was the last, whatever the join's max: a join
	// left pending would wait on a first group that never comes. Mirrors the Rust
	// `a_join_on_an_ended_empty_copy_asks_for_the_final_group`.
	test("a join on an ended empty copy asks for the final group", () => {
		for (const max of [0, 40, null]) {
			const held = new Keys([]);
			expect([new Window([live(max)], undefined, held).pending, max]).toEqual([true, max]);
			held.awaits = true;
			const window = new Window([live(max)], undefined, held);
			expect([window.reaching, window.pending, max]).toEqual([true, false, max]);
			held.awaits = false;
			expect(window.settle(99n, held)).toBe(true);
			expect(window.start()).toBe(max === 0 ? 99n : undefined);
		}
	});

	// A live join keeps where it started under another max, except that one at the latest group alone
	// starts over once it widens, reaching the groups below. Mirrors the Rust
	// `a_join_at_the_latest_group_reaches_back_once_it_widens`.
	test("a join at the latest group reaches back once it widens", () => {
		const held = new Keys([0n, 33n, 66n]);
		const all = [0n, 33n, 66n, 99n];
		const window = new Window([live(0)], 66n, held);
		const latest = new Window([live(0)], 66n, held);
		held.held.add(99n);
		window.edit([0n], [[0n, live(1000)]], 99n, held);
		expect(covered(window, all)).toEqual(all);

		// Narrowed again it stays, its max alone giving up the rest, as does a policy change.
		window.edit([0n], [[0n, live(0)]], 99n, held);
		expect(covered(window, all)).toEqual(all);
		expect(window.budget().widest()).toBe(0);
		latest.edit([0n], [[0n, { ...live(0), priority: 3 }]], 99n, held);
		expect(latest.start()).toBe(66n);
	});

	// A live join already placed starts at that group on any hop, asking nothing and waiting on
	// nothing, and its groups still go stale past its max. Mirrors the Rust
	// `a_placed_join_starts_where_it_was_placed`.
	test("a placed join starts where it was placed", () => {
		const held = new Keys([0n, 33n, 66n, 99n]);
		held.back = "unknown";
		held.awaits = true;
		const join = live(2000);
		const placed = () => 33n;
		for (const window of [
			Window.keyed([[0n, join]], 99n, held, placed),
			Window.keyed([[0n, join]], undefined, UNHELD, placed),
		]) {
			expect(window.settled).toBe(true);
			expect(window.start()).toBe(33n);
			const budget = window.budget();
			expect([budget.at(66n), budget.widest()]).toEqual([2000, 2000]);
		}
		expect(covered(Window.keyed([[0n, join]], 99n, held, placed), held.held)).toEqual([33n, 66n, 99n]);

		// Placed elsewhere by an edit, it moves there; retuned in place, it stays, even from the latest
		// group alone.
		const window = Window.keyed([[0n, join]], 99n, held, placed);
		window.edit([0n], [[0n, live(0)]], 99n, held, () => 66n);
		expect(window.start()).toBe(66n);
		window.edit([0n], [[0n, live(null)]], 99n, held, () => 66n);
		expect([window.start(), window.budget().at(66n)]).toEqual([66n, NO_MAX_DELAY]);
	});

	// A group takes the widest budget among the ranges covering it, not among every range: a finite
	// live join alone keeps its max beside an unlimited one placed later, and a join still reaching
	// may cover any group up to its end. Mirrors the Rust `a_group_takes_the_widest_budget_covering_it`.
	test("a group takes the widest budget covering it", () => {
		const held = new Keys(keys(0n, 100n));
		held.back = "unknown";
		const ranges = new Map<bigint, Range>([
			[0n, live(100)],
			[1n, live(null, 59n)],
			[2n, range(80n, 89n)],
			[3n, live(500, 20n)],
		]);
		const placed = (key: bigint) => (key === 0n ? 10n : key === 1n ? 50n : undefined);
		const window = Window.keyed(ranges, 99n, held, placed);
		expect(window.reaching).toBe(true);
		for (const budget of [window.budget(), window.budgetOf(ranges)]) {
			expect(budget.runs(0n, 100n)).toEqual([
				[{ start: 0n, end: 21n }, 500],
				[{ start: 21n, end: 50n }, 100],
				[{ start: 50n, end: 60n }, NO_MAX_DELAY],
				[{ start: 60n, end: 80n }, 100],
				[{ start: 80n, end: 90n }, NO_MAX_DELAY],
				[{ start: 90n, end: 100n }, 100],
			]);
			expect(budget.stretch(30n)).toEqual([100, 50n]);
			expect([budget.widest(), budget.isUniform()]).toEqual([NO_MAX_DELAY, false]);
			const clamped = budget.clamped(200);
			expect([clamped.at(55n), clamped.at(30n)]).toEqual([200, 100]);
		}
	});

	// A group no range covers, such as one handed out before the ranges moved off it, takes the widest
	// budget any range asks: none beside a history range, and the widest max beside live joins alone.
	// Mirrors the Rust `a_group_none_covers_takes_the_widest_budget`.
	test("a group none covers takes the widest budget", () => {
		const held = new Keys(keys(0n, 10n));
		const join = live(30);
		const history = range(3n, 3n);
		for (const [ranges, rest] of [
			[[history], NO_MAX_DELAY],
			[[history, join], NO_MAX_DELAY],
			[[join], 30],
		] as const) {
			const keyed = new Map(ranges.map((range, i) => [BigInt(i), range] as const));
			// Placed at the latest group, 9.
			const window = Window.keyed(keyed, 9n, held, (key) => (keyed.get(key) === join ? 9n : undefined));
			expect([window.settled, window.contains(1n)]).toEqual([true, false]);
			for (const budget of [window.budget(), window.budgetOf(keyed)]) {
				expect([budget.at(1n), budget.widest()]).toEqual([rest, rest]);
			}
		}
	});

	// A history range a hop holding nothing leaves to its copies keeps every group it may cover from
	// going stale before they place it, beside a live join judged by its max. Mirrors the Rust
	// `a_pending_history_range_keeps_what_it_may_cover`.
	test("a pending history range keeps what it may cover", () => {
		const history = range(5001n, 8999n);
		const join = live(1000);
		const window = new Window([history, join], undefined, UNHELD);
		expect(window.pending).toBe(true);
		for (const budget of [
			window.budget(),
			window.budgetOf(
				new Map([
					[0n, history],
					[1n, join],
				]),
			),
		]) {
			expect(budget.at(8000n)).toBe(NO_MAX_DELAY);
			// The copies may place it at any group.
			expect(budget.at(0n)).toBe(NO_MAX_DELAY);
			expect(budget.at(9000n)).toBe(1000);
		}
	});

	// A history range still looking its time start up keeps every group the answer may place it at
	// through its end from going stale beside an overlapping live join judged by its max: any from the
	// floor it asked, or the one held just below it, which a lookup finding none from the floor starts
	// at. The reader must not pass them first. Mirrors the Rust
	// `a_pending_history_lookup_keeps_what_it_may_answer`.
	test("a pending history lookup keeps what it may answer", () => {
		const held = new Keys([4000n, 9000n]);
		held.looks = true;
		const join = live(100);
		const history = range(time(8500n), time(8800n));
		const ranges = new Map<bigint, Range>([
			[0n, join],
			[1n, history],
		]);
		const window = Window.keyed(ranges, 9000n, held);
		expect(window.lookups()).toEqual([{ time: 8500n, floor: 4001n }]);
		for (const budget of [window.budget(), window.budgetOf(ranges)]) {
			expect(budget.runs(4000n, 9001n)).toEqual([
				[{ start: 4000n, end: 8801n }, NO_MAX_DELAY],
				[{ start: 8801n, end: 9001n }, 100],
			]);
		}
		// Its pending lookup ranks no group, as the Rust `Window::coverage` reads none during one.
		expect(window.covering(6000n).map(([key]) => key)).toEqual([0n]);
		// Answered, it keeps only the groups it reads.
		expect(window.found(8500n, { kind: "group", group: 8000n }, held)).toBe(true);
		expect(window.budget().runs(4000n, 9001n)).toEqual([
			[{ start: 4000n, end: 8000n }, 100],
			[{ start: 8000n, end: 8801n }, NO_MAX_DELAY],
			[{ start: 8801n, end: 9001n }, 100],
		]);
	});

	test("a live join with no max age waits for a first group", () => {
		const held = new Keys(keys(0n, 8n));
		const window = new Window([live(0)], undefined, held);
		expect(window.pending).toBe(true);
		expect(window.settle(7n, held)).toBe(true);
		expect(window.start()).toBe(7n);
	});

	test("a hop that leaves its ranges to the copies it follows reaches a live join back", () => {
		// The copy it follows placed the join already, so every group it delivers is in range.
		const window = new Window([live(500)], 7n, AT_KEYS);
		expect([window.pending, window.floor(), window.contains(0n), window.contains(7n)]).toEqual([
			false,
			0n,
			true,
			true,
		]);
	});

	test("the named start is the lowest unless one reaches back", () => {
		const held = new Keys(keys(0n, 10n));
		const start = (ranges: Range[], latest: bigint | undefined) => new Window(ranges, latest, held).start();
		expect(start([groups(4n), live(0)], 9n)).toBe(4n);
		held.back = { upstream: 2n };
		expect(start([groups(4n), live(1)], 9n)).toBe(2n);
		// Time 0 names group 0 whatever is held.
		expect(start([groups(0n)], undefined)).toBe(0n);
		// Waiting on a first group.
		expect(start([groups(4n), live(0)], undefined)).toBeUndefined();
		// The oldest group names no start.
		expect(new Window([groups(4n), {}], 9n, held).start()).toBeUndefined();
	});

	test("a time start waits for a group", () => {
		let held = new Keys();
		const ranges = [range(time(2500n)), range(time(0n), time(9n))];
		let window = new Window(ranges, 9n, held);
		expect([window.pending, window.settled]).toEqual([false, false]);
		// Only the other range reads below it.
		expect(covered(window, keys(0n, 22n))).toEqual(keys(0n, 10n));
		// The groups from the time are in range whatever contains it.
		expect(covered(window, keys(2498n, 2502n))).toEqual([2500n, 2501n]);
		expect([window.floor(), window.start(), window.end()]).toEqual([undefined, undefined, undefined]);
		expect(window.resolved()).toEqual([undefined, { start: 0n, end: 10n, floored: true }]);
		expect(window.settle(9n, held)).toBe(false);

		// 3000 starts past it.
		held.held.add(3000n);
		expect(window.settle(3000n, held)).toBe(true);
		expect(window.resolved()[0]).toEqual({ start: 0n, end: undefined, floored: false });
		held.held.add(2000n);
		window = new Window(ranges, 3000n, held);
		expect(window.resolved()[0]).toEqual({ start: 2000n, end: undefined, floored: true });
		expect(window.settled).toBe(true);

		// Nothing can arrive any more: it reaches back to the oldest.
		held = new Keys();
		held.done = true;
		window = new Window(ranges, 9n, held);
		expect(window.resolved()[0]).toEqual({ start: 0n, end: undefined, floored: false });
	});

	test("a waiting time start keeps its time end", () => {
		const held = new Keys();
		const window = new Window([range(time(2500n), time(3500n))], undefined, held);
		expect(window.pending).toBe(false);
		held.held.add(2000n);
		held.held.add(3000n);
		expect(window.settle(3000n, held)).toBe(true);
		held.held.add(4000n);
		// Resolved already.
		expect(window.settle(4000n, held)).toBe(false);
		expect(window.resolved()[0]).toEqual({ start: 2000n, end: 3501n, floored: true });
	});

	test("a time start the groups can't place is looked up", () => {
		const held = new Keys([4000n, 9000n]);
		held.looks = true;
		let window = new Window([range(time(8500n))], 9000n, held);
		expect(window.lookups()).toEqual([{ time: 8500n, floor: 4001n }]);
		expect([window.settled, window.contains(9000n), window.resolved()]).toEqual([false, false, [undefined]]);
		held.held.add(8000n);
		expect(window.found(8500n, { kind: "group", group: 8000n }, held)).toBe(true);
		expect(window.resolved()).toEqual([{ start: 8000n, end: undefined, floored: true }]);
		expect(window.settled).toBe(true);

		// Something may start between 8000 and 8500.
		expect(new Window([range(time(8500n))], 9000n, held).lookups()).toHaveLength(1);
		// 8000 starts exactly there.
		expect(new Window([range(time(8000n))], 9000n, held).lookups()).toHaveLength(0);

		window = new Window([range(time(500n))], 9000n, held);
		expect(window.lookups()).toEqual([{ time: 500n, floor: 0n }]);
		// A drop from 0 says no group starts at or before it, so it reads from the time on.
		expect(window.found(500n, { kind: "dropped", floor: 0n }, held)).toBe(true);
		expect(window.resolved()).toEqual([{ start: 500n, end: undefined, floored: true }]);
		expect(window.contains(4000n)).toBe(true);
		expect(window.missable(0n).some((run) => run.start < 500n)).toBe(false);
		// A group below the time held since is none of the answer's.
		held.held.add(200n);
		expect(window.contains(200n)).toBe(false);
		held.held.delete(200n);

		// A lookup nobody asked for is ignored.
		expect(window.found(500n, { kind: "unanswered" }, held)).toBe(false);
	});

	test("a dropped lookup starts below its floor", () => {
		const history = (keys: bigint[]) => {
			const held = new Keys(keys);
			held.looks = true;
			return held;
		};
		// 4000 evicted while the lookup was out, or 8000 arrived between, as another reader's fill
		// brings it.
		for (const held of [[9000n], [4000n, 8000n, 9000n]]) {
			const window = new Window([range(time(8500n))], 9000n, history([4000n, 9000n]));
			expect(window.lookups()).toEqual([{ time: 8500n, floor: 4001n }]);
			expect(window.found(8500n, { kind: "dropped", floor: 4001n }, history(held))).toBe(true);
			// Answered, not looked up again.
			expect(window.lookups()).toHaveLength(0);
			expect(window.resolved()).toEqual([{ start: 4000n, end: undefined, floored: true }]);
		}
	});

	test("an eviction during an unanswered lookup looks it up again", () => {
		const held = new Keys([4000n, 9000n]);
		held.looks = true;
		let window = new Window([range(time(8500n))], 9000n, held);
		expect(window.lookups()).toEqual([{ time: 8500n, floor: 4001n }]);
		held.held.delete(4000n);
		expect(window.found(8500n, { kind: "unanswered" }, held)).toBe(true);
		// Looked up from below, reading nothing meanwhile.
		expect(window.lookups()).toEqual([{ time: 8500n, floor: 0n }]);
		expect(window.contains(9000n)).toBe(false);
		held.held.add(4000n);
		expect(window.found(8500n, { kind: "group", group: 4000n }, held)).toBe(true);
		expect(window.resolved()[0]?.start).toBe(4000n);

		// Even with the cache emptied.
		window = new Window([range(time(8500n))], 9000n, held);
		const all = held.held;
		held.held = new Set();
		expect(window.found(8500n, { kind: "unanswered" }, held)).toBe(true);
		expect(window.lookups()).toEqual([{ time: 8500n, floor: 0n }]);
		held.held = all;

		// With nothing evicted, it starts where the groups held say.
		window = new Window([range(time(8500n))], 9000n, held);
		expect(window.found(8500n, { kind: "unanswered" }, held)).toBe(true);
		expect(window.lookups()).toHaveLength(0);
		expect(window.resolved()[0]?.start).toBe(4000n);
	});

	test("a time start before any group looks up while it waits", () => {
		for (const abandoned of [false, true]) {
			const held = new Keys([]);
			held.looks = true;
			const window = new Window([range(time(500n))], undefined, held);
			expect(window.lookups()).toEqual([{ time: 500n, floor: 0n }]);
			if (abandoned) {
				expect(window.found(500n, { kind: "unanswered" }, held)).toBe(true);
				expect(window.lookups()).toHaveLength(0);
			}
			// The first group arriving places it, and a lower one arriving later does not.
			held.held.add(400n);
			expect(window.settle(400n, held)).toBe(abandoned);
			if (!abandoned) expect(window.foundLive(500n, 400n, 400n, held)).toBe(true);
			expect(window.lookups()).toHaveLength(0);
			held.held.add(300n);
			window.settle(400n, held);
			expect(window.resolved()).toEqual([{ start: 400n, end: undefined, floored: true }]);
		}
	});

	test("a skipped gap needs no lookup", () => {
		const held = new Keys([0n, 33n, 66n]);
		held.looks = true;
		held.skipped = [
			{ start: 1n, end: 33n },
			{ start: 34n, end: 66n },
		];
		const window = new Window([range(time(50n))], 66n, held);
		expect(window.lookups()).toHaveLength(0);
		expect(window.resolved()[0]?.start).toBe(33n);
	});

	test("time 0 names group 0 without a lookup", () => {
		const held = new Keys([5n]);
		held.looks = true;
		const window = new Window([range(time(0n))], 5n, held);
		expect(window.lookups()).toEqual([]);
		expect(window.resolved()).toEqual([{ start: 0n, end: undefined, floored: true }]);
	});

	test("an unanswered lookup settles with its time end", () => {
		const held = new Keys([4000n, 9000n]);
		held.looks = true;
		const window = new Window([range(time(500n), time(3000n))], 9000n, held);
		expect(window.lookups()).toEqual([{ time: 500n, floor: 0n }]);
		expect(window.found(500n, { kind: "unanswered" }, held)).toBe(true);
		expect(window.settled).toBe(true);
		expect(window.resolved()).toEqual([{ start: 0n, end: 3001n, floored: false }]);
	});

	test("a time start is not looked up without a history", () => {
		const held = new Keys([4000n, 9000n]);
		const window = new Window([range(time(8500n)), range(time(500n))], 9000n, held);
		expect(window.lookups()).toHaveLength(0);
		expect(window.resolved()).toEqual([
			{ start: 4000n, end: undefined, floored: true },
			{ start: 0n, end: undefined, floored: false },
		]);
	});

	test("live joins resolve where the holdings start them", () => {
		const joining: Holdings = { ...CONTIGUOUS, reach: () => ({ upstream: 3n }) };
		const floor = (ranges: Range[], latest: bigint | undefined) => new Window(ranges, latest, joining).floor();

		expect(floor([live(0)], 7n)).toBe(7n);
		expect(floor([live(30)], 7n)).toBe(3n);
		expect(floor([live(null)], 7n)).toBe(3n);

		expect(new Window([{}], undefined, CONTIGUOUS).floor()).toBe(0n);

		// The lowest range wins.
		expect(floor([groups(4n), live(4)], 7n)).toBe(3n);
		expect(floor([groups(4n), live(0)], 9n)).toBe(4n);

		// Nothing asked for floors nowhere, and an empty range asks for nothing.
		expect(floor([], undefined)).toBe(0n);
		expect(floor([groups(5n, 5n), groups(10n)], undefined)).toBe(10n);
	});

	test("a hop holding no groups leaves time starts to the copies, and one at keys names them", () => {
		// Before any group, as a live join waits.
		expect(new Window([groups(4n)], undefined, UNHELD).pending).toBe(true);
		expect(new Window([groups(4n)], undefined).pending).toBe(true);

		// A bounded window ends past its last group, and nothing in range ends at 0.
		expect(new Window([groups(2n, 4n), groups(6n, 9n)], undefined, AT_KEYS).end()).toBe(9n);
		expect(new Window([], undefined, AT_KEYS).end()).toBe(0n);
		// The oldest start names no floor.
		expect(new Window([range(undefined, time(4n))], undefined, AT_KEYS).start()).toBeUndefined();
	});
});

describe("ranges", () => {
	test("legacy spans become inclusive time ranges", () => {
		expect(span(2n, 6n)).toEqual(range(time(2n), time(5n)));
		expect(span(undefined, 6n)).toEqual(range(undefined, time(5n)));
		expect(span(2n, undefined)).toEqual(range(time(2n)));
		expect(span(undefined, undefined)).toEqual({});
		expect(span(0n, 0n)).toBeUndefined();
		expect(span(undefined, 0n)).toBeUndefined();
		expect(span(5n, 5n)).toBeUndefined();
		expect(span(0n, 1n)).toEqual(range(time(0n), time(0n)));
		expect(isEmpty(EMPTY)).toBe(true);
	});

	test("bounds project the ranges for older wires", () => {
		const bounds = (ranges: Range[]) => [rangesStart(ranges), rangesEnd(ranges)];
		expect(bounds([{}])).toEqual([undefined, undefined]);
		expect(bounds([groups(2n, 4n), groups(7n, 9n)])).toEqual([2n, 9n]);
		// An explicit start at 0 is a floor, unlike the oldest.
		expect(bounds([groups(0n)])).toEqual([0n, undefined]);
		expect(bounds([groups(2n, 4n), {}])).toEqual([undefined, undefined]);
		expect(bounds([range(undefined, time(6n))])).toEqual([undefined, 7n]);
		// Nothing asked for is the empty range.
		expect(rangesEnd([])).toBe(0n);
	});

	test("the union merges time ranges and drops what an open range covers", () => {
		expect(union([groups(2n, 5n), groups(4n, 8n)])).toEqual([groups(2n, 8n)]);
		// Adjacent ranges merge.
		expect(union([groups(2n, 5n), groups(5n, 8n)])).toEqual([groups(2n, 8n)]);
		// A gap stays a gap.
		expect(union([groups(2n, 5n), groups(6n, 8n)])).toEqual([groups(2n, 5n), groups(6n, 8n)]);
		expect(union([groups(2n, 5n), groups(9n), groups(4n)])).toEqual([groups(2n)]);
		expect(union([groups(4n, 6n), groups(0n, 2n), groups(2n, 3n), groups(5n, 9n)])).toEqual([
			groups(0n, 3n),
			groups(4n, 9n),
		]);
		// The oldest start covers everything.
		expect(union([groups(2n, 5n), {}, range(undefined, time(3n))])).toEqual([{}]);

		// A live join's max gives up groups, so time ranges stay beside it, joins last, each end a range
		// of its own.
		expect(union([live(2), groups(4n), live(2), live(2, 3n)])).toEqual([groups(4n), live(2), live(2, 3n)]);
		// A range from the oldest group with an end is kept as it is, beside the time ranges.
		expect(union([groups(4n), range(undefined, time(3n))])).toEqual([range(undefined, time(3n)), groups(4n)]);

		// Joins of one end merge under the widest max, and no limit is the widest of all, whatever their
		// deprecated `min`. Mirrors the Rust `combined_ranges_are_the_union`.
		expect(union([live(5), live(0)])).toEqual([live(5)]);
		expect(union([live(5), live(null)])).toEqual([live(null)]);
		const lagging: Range = { start: { live: { min: Duration.millis(2), max: Duration.millis(5) } } };
		expect(union([lagging, live(2)])).toEqual([live(5)]);
		// A join's end keeps it apart from an open one.
		expect(union([live(5, 9n), live(2)])).toEqual([live(2), live(5, 9n)]);

		// Empty ranges ask for nothing.
		expect(union([groups(5n, 5n)])).toEqual([]);
		expect(union([groups(1n, 2n)])).toEqual([groups(1n, 2n)]);
		expect(union([groups(4n, 4n), range(time(3n), time(1n))])).toEqual([]);
	});

	test("the union is order-independent and settles", () => {
		const a = [groups(2n, 5n), live(3)];
		const b = [groups(4n, 9n), live(1, 7n)];
		const combined = union([...a, ...b]);
		expect(union([...b, ...a])).toEqual(combined);
		// A subset adds nothing.
		expect(union([...combined, ...a])).toEqual(combined);
	});

	test("a wire without ranges carries one span covering them all", () => {
		expect(wireSpan([groups(4n, 6n), groups(2n, 3n)])).toEqual({ start: 2n, end: 6n });
		expect(wireSpan([{}])).toEqual({ start: undefined, end: undefined });
		// No single start covers both a time and none.
		expect(wireSpan([{}, groups(5n, 6n)])).toEqual({ start: 0n, end: undefined });
	});

	test("wire ranges drop empty ones", () => {
		expect(wireRanges([groups(5n, 6n)])).toEqual([groups(5n, 6n)]);
		expect(wireRanges([range(time(5n), time(9n))])).toEqual([range(time(5n), time(9n))]);
		// An end before its start asks for nothing.
		expect(wireRanges([range(time(5n), time(4n)), {}])).toEqual([{}]);
	});

	test("clamping raises starts to the floor and caps ends without widening", () => {
		const ranges: Range[] = [groups(1n, 9n), {}, range(undefined, time(12n))];
		expect(clamped(ranges, 4n, 6n, [undefined, undefined, { start: 8n, end: 11n, floored: true }])).toEqual([
			groups(4n, 6n),
			// The oldest start keeps none: the floor may lie before it.
			range(undefined, time(5n)),
			range(time(8n), time(5n)),
		]);
		// Resolved starts become their groups; an unresolved time end is capped apart.
		expect(clamped([range(time(1n), time(5n))], 2n, 9n, [{ start: 3n, end: 7n, floored: true }])).toEqual([
			range(time(3n), time(6n)),
		]);
		expect(clamped([range(time(1n), time(5n))], 2n, 9n, [])).toEqual([range(time(2n), time(5n))]);
		// A cap of 0, or a resolved end of 0, holds nothing.
		expect(clamped([groups(1n)], undefined, 0n, [])).toEqual([EMPTY]);
		expect(clamped([range(undefined, time(4n))], 0n, undefined, [{ start: 0n, end: 0n, floored: false }])).toEqual([
			EMPTY,
		]);
		// Nothing to clamp to returns the ranges as given.
		expect(clamped(ranges, undefined, undefined, [])).toEqual(ranges);
	});

	// A copy asked from a floor gets a resolved live join with a max as that join, placed at the
	// group it resolved to, raised to the floor, so its groups still go stale there; one with no
	// max, and history, are asked from where they resolved. Mirrors the Rust
	// `a_resolved_live_join_is_asked_placed_with_its_max`.
	test("a resolved live join is asked placed with its max", () => {
		const [join, max] = [live, 2000];
		const at = (start: bigint, end?: bigint) => [{ start, end, floored: true }];
		const placed = (group?: bigint) => new Map(group === undefined ? [] : [[0, group]]);
		// Placed at the floor it is raised to, still the join it was.
		expect(asked([join(max)], 10n, undefined, at(8n))).toEqual({ ranges: [join(max)], placed: placed(10n) });
		expect(asked([join(max)], 6n, undefined, at(8n))).toEqual({ ranges: [join(max)], placed: placed(8n) });
		// Its end where it resolved, as a placed one's.
		expect(asked([join(max, 500n)], 10n, undefined, at(8n, 12n))).toEqual({
			ranges: [join(max, 11n)],
			placed: placed(10n),
		});
		// With no max too.
		expect(asked([join(null)], 10n, undefined, at(8n))).toEqual({ ranges: [join(null)], placed: placed(10n) });
		expect(asked([groups(8n)], 10n, undefined, at(8n))).toEqual({ ranges: [groups(10n)], placed: placed() });
		// Not yet resolved: asked as it is, for the copy to place.
		expect(asked([join(max)], 10n, undefined, [])).toEqual({ ranges: [join(max)], placed: placed() });
		// Capped at where it resolved: nothing, whatever its max.
		expect(isEmpty(asked([join(max)], undefined, 8n, at(8n)).ranges[0])).toBe(true);
		// Placed already: no lower than where it was, whatever the floor, and placed still.
		expect(asked([join(max)], 4n, undefined, [], placed(6n))).toEqual({ ranges: [join(max)], placed: placed(6n) });
		expect(asked([join(max)], undefined, undefined, [], placed(6n))).toEqual({
			ranges: [join(max)],
			placed: placed(6n),
		});
	});

	test("ranges are checked rather than served widened", () => {
		expect(rangesOf([range(time(1n))])).toEqual([range(time(1n))]);
		expect(() => rangesOf([{ start: -1n }])).toThrow(TypeError);
		// The anchors an earlier API took are refused, not served as a range with no start.
		expect(() => rangesOf([{ start: { time: 1n } as unknown as bigint }])).toThrow(TypeError);
		expect(() => rangesOf([{ start: { relative: 0n } as unknown as bigint }])).toThrow(TypeError);
		expect(() => rangesOf([{ end: 5 as unknown as bigint }])).toThrow(TypeError);
		expect(() => rangesOf({} as unknown as Range[])).toThrow(TypeError);
		expect(() => rangesOf([null as unknown as Range])).toThrow(TypeError);
	});

	test("an open range with no time start joins live", () => {
		expect(joinsLive([live(0)])).toBe(true);
		expect(joinsLive([groups(3n), live(500)])).toBe(true);
		// From the oldest group, it follows the live edge too.
		expect(joinsLive([{}])).toBe(true);
		// A time start, or any range with an end, doesn't.
		expect(joinsLive([groups(3n)])).toBe(false);
		expect(joinsLive([range(undefined, time(2n))])).toBe(false);
		expect(joinsLive([live(0, 2n)])).toBe(false);
	});

	test("a live join's max is checked and rounded up to whole milliseconds", () => {
		expect(rangesOf([live(5)])).toEqual([live(5)]);
		expect(() => rangesOf([{ start: { live: 5 as unknown as Live } }])).toThrow(TypeError);
		expect(() => rangesOf([{ start: { live: Duration.millis(5) as unknown as Live } }])).toThrow(TypeError);
		const sub = { start: { live: { min: null, max: Duration.micros(1500) } } };
		expect(rangeKey(sub)).toBe(rangeKey(live(2)));
	});

	test("a duration from another copy of @moq/clock is accepted like one from this copy", async () => {
		const Other = await otherClock();
		const sub = { start: { live: { min: null, max: Other.Duration.micros(1500) } } };
		expect(rangesOf([sub])).toEqual(rangesOf([live(2)]));
	});
});

// A second loaded copy of `@moq/clock`, as a bundle or two installed versions would give.
async function otherClock(): Promise<typeof import("@moq/clock")> {
	const src = dirname(fileURLToPath(import.meta.resolve("@moq/clock")));
	const dir = mkdtempSync(join(tmpdir(), "moq-clock-"));
	try {
		cpSync(src, dir, { recursive: true, filter: (file) => !file.includes(".test") });
		return await import(join(dir, "index.ts"));
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

/** {@link Keys} keeping its unplaced times to itself, so a window tries every start on each change. */
function blind(keys: Keys): Holdings {
	return {
		resolves: () => true,
		looksUp: () => keys.looksUp(),
		neverProduced: (start, end) => keys.neverProduced(start, end),
		complete: () => keys.complete(),
		containing: (at) => keys.containing(at),
		nextStart: (from) => keys.nextStart(from),
		reach: () => keys.reach(),
	};
}

test("window: settling by steps matches trying every start and rebuilding from the spans", () => {
	let seed = 11;
	const random = (below: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		// The high bits: an LCG's low bits cycle.
		return (seed >>> 16) % below;
	};
	const seen = (window: Window) => ({
		runs: window.runs(),
		missable: window.missable(),
		bounds: [window.floor(), window.start(), window.end()],
		resolved: window.resolved(),
		lookups: window.lookups().map((lookup) => lookup.time),
		state: [window.settled, window.pending],
	});
	for (let round = 0; round < 3000; round++) {
		// A range with no start is a live join under one max, or the oldest group when none is drawn.
		const max = random(3) === 0 ? undefined : random(3);
		const ranges = Array.from({ length: 1 + random(11) }, () => {
			const start = random(5) === 0 ? undefined : time(BigInt(random(40)));
			const end = random(3) === 0 ? undefined : time(BigInt(random(48)));
			return start === undefined && max !== undefined ? live(max, end) : range(start, end);
		});
		const keys = new Keys();
		keys.looks = random(2) === 0;
		// How far back a live join reaches: every group held, or as an upstream says, now or later.
		const back = [undefined, "unknown", { upstream: BigInt(random(40)) }] as const;
		keys.back = back[random(3)];
		const fast = new Window(ranges, undefined, keys);
		const full = new Window(ranges, undefined, blind(keys));
		for (let step = random(24); step > 0; step--) {
			const value = BigInt(random(48));
			const op = random(5);
			if (op === 0) keys.held.add(value);
			else if (op === 1) {
				if (value > keys.dropped) keys.dropped = value;
			} else if (op === 2) {
				const lookup = fast.lookups()[0];
				if (lookup === undefined) continue;
				const answer: Found =
					value % 3n === 0n
						? { kind: "group", group: value }
						: value % 3n === 1n
							? { kind: "dropped", floor: lookup.floor }
							: { kind: "unanswered" };
				fast.found(lookup.time, answer, keys);
				full.found(lookup.time, answer, blind(keys));
			} else if (op === 3) {
				keys.done = true;
				// Nothing more says how far back a join still waiting reaches.
				if (keys.back === "unknown") keys.back = undefined;
			} else if (op === 4) keys.held.delete(keys.nextStart(0n) ?? 0n);
			const latest = [...keys.held].sort(ascending).at(-1);
			fast.settle(latest, keys);
			full.settle(latest, blind(keys));
			expect(seen(fast)).toEqual(seen(full));
			// A window waiting on a latest group reads everything, with no spans yet.
			if (fast.pending) continue;
			const fresh = fast.fresh();
			expect(fast.runs()).toEqual(fresh.runs);
			expect(fast.missable()).toEqual(fresh.missable);
			expect(fast.named()).toBe(fresh.named);
		}
	}
});

test("window: an edit by key matches building the edited ranges afresh", () => {
	let seed = 23;
	const random = (below: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		// The high bits: an LCG's low bits cycle.
		return (seed >>> 16) % below;
	};
	const any = (): Range => {
		const kind = random(8);
		const end = random(3) === 0 ? undefined : time(BigInt(random(48)));
		if (kind === 0) return range(undefined, end);
		if (kind === 1) {
			// One in eleven with no limit.
			const max = random(11);
			return live(max === 10 ? null : max, end);
		}
		return range(time(BigInt(random(40))), end);
	};
	const seen = (window: Window) => ({
		ranges: window.ranges,
		runs: window.runs(),
		missable: window.missable(),
		bounds: [window.floor(), window.start(), window.end()],
		resolved: window.resolved(),
		lookups: window.lookups().map((lookup) => lookup.time),
		state: [window.settled, window.pending],
	});
	for (let round = 0; round < 2000; round++) {
		// Fixed holdings, so ranges left alone resolve as a fresh build resolves them.
		const keys = new Keys(Array.from({ length: random(8) }, () => BigInt(random(48))));
		keys.looks = random(2) === 0;
		const latest = [...keys.held].sort(ascending).at(-1);
		if (random(2) === 0) keys.back = { upstream: BigInt(random(40)) };
		const held = new Map<bigint, Range>();
		let next = 0n;
		for (let count = random(8); count > 0; count--) held.set(next++, any());
		const window = Window.keyed(held, latest, keys);
		for (let step = random(16); step > 0; step--) {
			const retire: bigint[] = [];
			const add: [bigint, Range][] = [];
			for (const key of held.keys()) if (random(4) === 0) retire.push(key);
			// A live join kept through a retune stays where it started, which a fresh build at the latest
			// group alone would not, so none narrows to it.
			for (const [key, was] of held) {
				if (random(6) !== 0) continue;
				const next = any();
				if (!isLatest(next) || !isLive(was)) add.push([key, next]);
			}
			for (let count = random(3); count > 0; count--) add.push([next++, any()]);
			const readded = new Set(add.map(([key]) => key));
			for (const key of retire) if (!readded.has(key)) held.delete(key);
			for (const [key, range] of add) held.set(key, range);
			window.edit(retire, add, latest, keys);
			expect(seen(window)).toEqual(seen(Window.keyed(held, latest, keys)));
		}
	}
});

test("Budget.equals compares varied budgets structurally across fresh rebuilds", () => {
	const ranges = new Map<bigint, Range>([
		[0n, groups(0n, 5n)],
		[1n, live(1000)],
	]);
	const keys = new Keys([0n, 5n]);
	keys.back = { upstream: 5n };
	const window = Window.keyed(ranges, 5n, keys);
	const first = window.budgetOf(ranges);
	const second = window.budgetOf(ranges);
	expect(first.equals(second)).toBe(true);
	expect(first.clamped(2_000).equals(second.clamped(2_000))).toBe(true);
	const wider = new Map<bigint, Range>([
		[0n, groups(0n, 6n)],
		[1n, live(1000)],
	]);
	const moved = Window.keyed(wider, 5n, keys).budgetOf(wider);
	expect(first.equals(moved)).toBe(false);
});
