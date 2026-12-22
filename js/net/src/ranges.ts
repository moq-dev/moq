/**
 * The union of every subscriber's ranges, kept current per change rather than refolded. Mirrors
 * the Rust `demand::Ranges`.
 *
 * Time ranges count as runs of group starts in a {@link Cover}, so a change touches two boundaries
 * and asks one range-minimum question, whatever else the audience holds. A start between groups
 * stands for the group containing it, which a range starting at or before it covers too, so spans
 * merge as they do over starts. Ranges with no time start can't be placed on that line and are
 * counted by value instead: live joins by lag and end under the largest max among them, since where
 * a join lands doesn't depend on it, and ranges from the oldest group under the furthest end, which
 * takes in the rest.
 *
 * All that holds within one policy, since folding a range into one at another policy would lose its
 * priority or order. Across policies a range is dropped only once ranges at policies that
 * {@link covers | cover} its own cover its span. A fold drops whole runs, so a change that moved its
 * policy's union moves the union unless higher policies cover the larger of its old and new runs:
 * then they cover every piece too, and nothing below can notice. Telling so asks each higher policy
 * once and, for time ranges, the {@link Times} index over every policy, so a change costs O(log n)
 * however many policies are asked. Only a reader pays to fold.
 *
 * @module
 */

import type { Duration } from "@moq/clock";
import { Counts, Cover } from "./cover.ts";
import type { Range } from "./track.ts";
import { max, min, UNBOUNDED } from "./util/key.ts";
import {
	compare,
	isEmpty,
	joinOf,
	maxOf,
	policyOf,
	policyRank,
	rangeBudget,
	rangeTime,
	rankPolicy,
	withPolicy,
} from "./window.ts";

/** How {@link Ranges} counts one range. */
type Shape =
	| { kind: "empty" }
	/** From the oldest group, following the live edge. */
	| { kind: "open" }
	/** A time range, as the exclusive span of starts it covers, {@link UNBOUNDED} when open. */
	| { kind: "time"; start: bigint; end: bigint }
	/** A live join, by lag and end, and its budget. */
	| { kind: "join"; join: string; min: Duration | null; budget: number }
	/** A range from the oldest group, by its end. */
	| { kind: "oldest"; end: bigint };

function shapeOf(range: Range): Shape {
	if (isEmpty(range)) return { kind: "empty" };
	const start = rangeTime(range);
	const end = range.end;
	if (start !== undefined) return { kind: "time", start, end: end === undefined ? UNBOUNDED : end + 1n };
	const join = joinOf(range);
	if (join !== undefined && typeof range.start === "object")
		return { kind: "join", join, min: range.start.live.min, budget: rangeBudget(range) };
	if (end === undefined) return { kind: "open" };
	return { kind: "oldest", end };
}

/** Every subscriber's ranges, counted so that one change costs O(log n), the union folded only when read. */
export class Ranges {
	// The ranges of each policy, by its rank.
	#classes = new Map<number, Class>();
	// The time ranges of every policy, to tell whether higher policies jointly cover a run.
	#times = new Times();
	// The union, until a change moves it.
	#union: Range[] | undefined = [];

	/** Count `range`, returning whether the union changed. */
	add(range: Range): boolean {
		const shape = shapeOf(range);
		if (shape.kind === "empty") return false;
		const rank = policyRank(policyOf(range));
		let held = this.#classes.get(rank);
		if (!held) {
			held = new Class();
			this.#classes.set(rank, held);
		}
		const moved = held.add(range);
		if (shape.kind === "time") this.#times.shift(rank, shape.start, shape.end - 1n, 1);
		if (!moved) return false;
		const above = this.#above(rank);
		return this.#visible(rank, above, above.length > 0 ? held.extent(range) : undefined);
	}

	/** Uncount `range`, one {@link add} counted, returning whether the union changed. */
	remove(range: Range): boolean {
		const shape = shapeOf(range);
		if (shape.kind === "empty") return false;
		const rank = policyRank(policyOf(range));
		const held = this.#classes.get(rank);
		if (!held) throw new Error("a counted policy");
		const above = this.#above(rank);
		// The old run can split into many pieces, so take its extent before the edit.
		const extent = above.length > 0 ? held.extent(range) : undefined;
		const moved = held.remove(range);
		if (held.held === 0) this.#classes.delete(rank);
		if (shape.kind === "time") this.#times.shift(rank, shape.start, shape.end - 1n, -1);
		return moved && this.#visible(rank, above, extent);
	}

	/** The union in a canonical order, costing its own length rather than the audience's. Read only. */
	union(): readonly Range[] {
		this.#union ??= this.#fold();
		return this.#union;
	}

	// The policies ranked above `rank`, which alone can hide its ranges.
	#above(rank: number): Class[] {
		const above: Class[] = [];
		for (const [other, held] of this.#classes) if (other > rank) above.push(held);
		return above;
	}

	// Whether a change that moved the union of the policy at `rank` to or from `extent`, its larger
	// run, shows: unless the policies `above` it cover that run, which none do without an extent.
	#visible(rank: number, above: readonly Class[], extent: Shape | undefined): boolean {
		const covered =
			extent !== undefined &&
			(above.some((held) => held.covers(extent)) ||
				(extent.kind === "time" && this.#times.covered(rank, extent.start, extent.end - 1n)));
		if (!covered) this.#union = undefined;
		return !covered;
	}

	// Fold every policy's union, dropping a range that ranges at covering policies cover.
	#fold(): Range[] {
		const above = new Above();
		const union: Range[] = [];
		// Those covering others first.
		for (const rank of [...this.#classes.keys()].sort((a, b) => b - a)) {
			const policy = rankPolicy(rank);
			const spans = (this.#classes.get(rank) as Class).union();
			for (const range of spans) if (!above.covers(range)) union.push(withPolicy(range, policy));
			above.extend(spans);
		}
		union.sort(compare);
		return union;
	}
}

/**
 * What ranges at covering policies already ask, as a range of one policy is checked against them:
 * the same spans {@link Class} merges ranges into.
 */
class Above {
	// Whether a range from the oldest group follows the live edge, covering everything.
	#all = false;
	// The time spans, merged where they overlap or touch, as exclusive spans of starts in order.
	#runs: { start: bigint; end: bigint }[] = [];
	// The furthest end of a range from the oldest group.
	#oldest: bigint | undefined;
	// Live joins by lag and end, under the widest budget.
	#joins = new Map<string, number>();

	covers(range: Range): boolean {
		if (this.#all) return true;
		const shape = shapeOf(range);
		switch (shape.kind) {
			case "empty":
				return true;
			case "open":
				return false;
			case "time": {
				// The last run starting at or before it, which alone can reach it.
				let low = 0;
				let high = this.#runs.length;
				while (low < high) {
					const mid = (low + high) >> 1;
					if (this.#runs[mid].start <= shape.start) low = mid + 1;
					else high = mid;
				}
				const run = this.#runs[low - 1];
				return run !== undefined && shape.end <= run.end;
			}
			case "join":
				return (this.#joins.get(shape.join) ?? -1) >= shape.budget;
			case "oldest":
				return this.#oldest !== undefined && this.#oldest >= shape.end;
		}
	}

	// Take in one policy's union.
	extend(ranges: readonly Range[]): void {
		const spans = [...this.#runs];
		for (const range of ranges) {
			const shape = shapeOf(range);
			switch (shape.kind) {
				case "empty":
					break;
				case "open":
					this.#all = true;
					break;
				case "time":
					spans.push({ start: shape.start, end: shape.end });
					break;
				case "join":
					this.#joins.set(shape.join, Math.max(this.#joins.get(shape.join) ?? -1, shape.budget));
					break;
				case "oldest":
					this.#oldest = this.#oldest === undefined || shape.end > this.#oldest ? shape.end : this.#oldest;
					break;
			}
		}
		spans.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
		const runs: { start: bigint; end: bigint }[] = [];
		for (const span of spans) {
			const last = runs.at(-1);
			if (!last || span.start > last.end) runs.push({ ...span });
			else if (span.end > last.end) last.end = span.end;
		}
		this.#runs = runs;
	}
}

/** The ranges of one policy, counted so that one change costs O(log n). */
class Class {
	/** How many non-empty ranges are counted. */
	held = 0;
	// Holders of a range from the oldest group following the live edge, which covers every other.
	#open = 0;
	// Time ranges, as spans of starts.
	#time = new Cover();
	// Ranges from the oldest group with an end, by end: the furthest takes in the rest.
	#oldest = new Counts<bigint>();
	// Live joins by lag and end, each with the budgets its holders ask under, and the range asking
	// the widest.
	#joins = new Map<string, { budgets: Counts<number>; min: Duration | null; end: bigint | undefined }>();
	// The last union read, until a change moves it.
	#union?: Range[];

	/** The shape of `range`, held, widened for a time range to the whole run of this policy holding its start. */
	extent(range: Range): Shape {
		const shape = shapeOf(range);
		return shape.kind === "time" ? { kind: "time", ...this.#time.run(shape.start) } : shape;
	}

	/**
	 * Whether this policy's ranges alone cover the span of `shape`, as a fold finds. Time ranges
	 * jointly covering another are left to {@link Times}.
	 */
	covers(shape: Shape): boolean {
		if (this.#open > 0) return true;
		switch (shape.kind) {
			case "empty":
				return true;
			case "open":
			case "time":
				return false;
			case "join":
				return (this.#joins.get(shape.join)?.budgets.last() ?? -1) >= shape.budget;
			case "oldest":
				return (this.#oldest.last() ?? -1n) >= shape.end;
		}
	}

	/** Count `range`, returning whether the union changed. */
	add(range: Range): boolean {
		const shape = shapeOf(range);
		let changed = false;
		this.held++;
		switch (shape.kind) {
			case "empty":
				break;
			case "open":
				changed = ++this.#open === 1;
				break;
			case "time": {
				const uncovered = this.#time.least(shape.start, shape.end) <= 0;
				this.#time.add(shape.start, shape.end, 1);
				changed = uncovered && this.#open === 0;
				break;
			}
			case "join": {
				let held = this.#joins.get(shape.join);
				if (!held) {
					held = { budgets: new Counts<number>(), min: shape.min, end: range.end };
					this.#joins.set(shape.join, held);
				}
				const widest = held.budgets.last();
				held.budgets.add(shape.budget);
				changed = (widest === undefined || shape.budget > widest) && this.#open === 0;
				break;
			}
			case "oldest": {
				const furthest = this.#oldest.last();
				this.#oldest.add(shape.end);
				changed = (furthest === undefined || shape.end > furthest) && this.#open === 0;
				break;
			}
		}
		return this.#moved(changed);
	}

	/** Uncount `range`, one {@link add} counted, returning whether the union changed. */
	remove(range: Range): boolean {
		const shape = shapeOf(range);
		let changed = false;
		this.held--;
		switch (shape.kind) {
			case "empty":
				break;
			case "open":
				changed = --this.#open === 0;
				break;
			case "time":
				this.#time.add(shape.start, shape.end, -1);
				changed = this.#open === 0 && this.#time.least(shape.start, shape.end) <= 0;
				break;
			case "join": {
				const held = this.#joins.get(shape.join);
				if (!held) break;
				const widest = held.budgets.last();
				held.budgets.remove(shape.budget);
				const now = held.budgets.last();
				if (now === undefined) this.#joins.delete(shape.join);
				changed = now !== widest && this.#open === 0;
				break;
			}
			case "oldest": {
				const furthest = this.#oldest.last();
				this.#oldest.remove(shape.end);
				changed = this.#oldest.last() !== furthest && this.#open === 0;
				break;
			}
		}
		return this.#moved(changed);
	}

	// Drop the cached union when `changed`, passing it through.
	#moved(changed: boolean): boolean {
		if (changed) this.#union = undefined;
		return changed;
	}

	/**
	 * The union at the default policy in a canonical order, costing its own length rather than the
	 * audience's. Read only.
	 */
	union(): readonly Range[] {
		this.#union ??= this.#fold();
		return this.#union;
	}

	#fold(): Range[] {
		if (this.#open > 0) return [{}];
		const union: Range[] = this.#time
			.runs()
			.map((run) => (run.end === UNBOUNDED ? { start: run.start } : { start: run.start, end: run.end - 1n }));
		const furthest = this.#oldest.last();
		if (furthest !== undefined) union.push({ end: furthest });
		for (const { budgets, min, end } of this.#joins.values()) {
			const widest = budgets.last();
			if (widest === undefined) continue;
			const range: Range = { start: { live: { min, max: maxOf(widest) } } };
			if (end !== undefined) range.end = end;
			union.push(range);
		}
		return union.sort(compare);
	}
}

/**
 * The time ranges of every policy, by rank, in a compressed radix tree over group keys: each span
 * counts at the maximal aligned intervals it holds, and only those and branch points take a node, so
 * n isolated keys take 2n-1 whatever their spacing. One edit or query walks two paths of at most 64
 * levels. Mirrors the Rust `Times`.
 */
export class Times {
	#root: Interval | undefined;

	/** Count `delta` more ranges at `rank` over the inclusive keys `[start, last]`. */
	shift(rank: number, start: bigint, last: bigint, delta: 1 | -1): void {
		this.#root = place(this.#root, rank, start, last, delta);
	}

	/** Whether ranges ranked above `rank` cover every key in `[start, last]`, together. */
	covered(rank: number, start: bigint, last: bigint): boolean {
		return this.#root?.covered(rank, start, last) ?? false;
	}

	/** How many intervals it holds. */
	size(): number {
		const count = (node: Interval | undefined): number => (node ? 1 + count(node.left) + count(node.right) : 0);
		return count(this.#root);
	}
}

/** One aligned interval of {@link Times}, with the ranges counted over exactly it. */
export class Interval {
	/** The inclusive keys it spans, aligned to a power of two, and the last of its lower half. */
	readonly first: bigint;
	readonly last: bigint;
	readonly mid: bigint;
	/** Narrower intervals within its lower and upper halves. */
	left: Interval | undefined;
	right: Interval | undefined;
	// How many ranges of each rank are counted here, and the highest of those ranks.
	#here = new Map<number, number>();
	#best: number | undefined;
	// The lowest among the highest rank counted at each key, undefined if a key has none.
	#worst: number | undefined;

	constructor(first: bigint, last: bigint) {
		this.first = first;
		this.last = last;
		this.mid = (first + last) >> 1n;
	}

	/** Count over `[start, last]`, which it holds, returning what then takes its place. */
	shift(rank: number, start: bigint, last: bigint, delta: 1 | -1): Interval | undefined {
		const mid = this.mid;
		if (start === this.first && last === this.last) this.#count(rank, delta);
		else {
			if (start <= mid) this.left = place(this.left, rank, start, min(last, mid), delta);
			if (last > mid) this.right = place(this.right, rank, max(start, mid + 1n), last, delta);
		}
		if (this.#best === undefined && (!this.left || !this.right)) return this.left ?? this.right;
		// A compressed half may leave a gap before or after its own span.
		const left =
			this.left && this.left.first === this.first && this.left.last === mid ? this.left.#worst : undefined;
		const right =
			this.right && this.right.first === mid + 1n && this.right.last === this.last
				? this.right.#worst
				: undefined;
		const across = left === undefined || right === undefined ? undefined : Math.min(left, right);
		const best = this.#best;
		this.#worst = best === undefined ? across : across === undefined ? best : Math.max(best, across);
		return this;
	}

	/** Whether ranges ranked above `rank` cover every key in `[start, last]`, together. */
	covered(rank: number, start: bigint, last: bigint): boolean {
		if (start < this.first || last > this.last) return false;
		if (this.#worst !== undefined && this.#worst > rank) return true;
		if (start === this.first && last === this.last) return false;
		const mid = this.mid;
		return (
			(start > mid || (this.left?.covered(rank, start, min(last, mid)) ?? false)) &&
			(last <= mid || (this.right?.covered(rank, max(start, mid + 1n), last) ?? false))
		);
	}

	// Count `delta` more at `rank`. Losing the best rescans the ranks held here, at most one per policy.
	#count(rank: number, delta: 1 | -1): void {
		const count = (this.#here.get(rank) ?? 0) + delta;
		if (count < 0) throw new Error("a counted rank");
		if (count > 0) {
			this.#here.set(rank, count);
			if (this.#best === undefined || rank > this.#best) this.#best = rank;
			return;
		}
		this.#here.delete(rank);
		if (rank !== this.#best) return;
		this.#best = undefined;
		for (const held of this.#here.keys()) if (this.#best === undefined || held > this.#best) this.#best = held;
	}
}

// Count over `[start, last]` under `node`, first inserting the smallest aligned interval holding both
// when `node` doesn't hold it, and return what then takes its place.
function place(
	node: Interval | undefined,
	rank: number,
	start: bigint,
	last: bigint,
	delta: 1 | -1,
): Interval | undefined {
	if (!node || start < node.first || last > node.last) {
		// A removal finds the intervals its add counted at.
		if (delta < 0) throw new Error("a counted span");
		const low = node ? min(start, node.first) : start;
		const high = node ? max(last, node.last) : last;
		const differ = low ^ high;
		const mask = differ === 0n ? 0n : (1n << BigInt(differ.toString(2).length)) - 1n;
		const parent = new Interval(low & ~mask, high | mask);
		if (node && node.first <= parent.mid) parent.left = node;
		else if (node) parent.right = node;
		node = parent;
	}
	return node.shift(rank, start, last, delta);
}
