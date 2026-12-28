/**
 * A subscriber's own ranges, resolved to the group starts it reads, and the helpers that
 * translate ranges between the model and the wire. Mirrors the Rust `subscription` module.
 *
 * The aggregate a publisher sees is the union of every subscriber's ranges, so it says what
 * arrives, not what one subscriber asked for. A {@link Window} is the per-subscriber side:
 * resolved at the hop serving the subscriber, it filters that subscriber's reads.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import { Counts, Cover } from "./cover.ts";
import { NO_MAX_DELAY, runsFrom, wireMillis } from "./internal.ts";
import type { Order, Range, Start, Subscription } from "./track.ts";
import { max, min, UNBOUNDED } from "./util/key.ts";
import { Sorted } from "./util/sorted.ts";

/** A run of group starts `[start, end)`; an open run ends at {@link UNBOUNDED}. */
export type Run = { start: bigint; end: bigint };

/**
 * One range resolved to groups: from `start` up to the exclusive `end`, undefined while open.
 * `floored` says whether the start names a group, rather than reaching back to the oldest one.
 */
export type Resolved = { start: bigint; end?: bigint; floored: boolean };

/** Check one end's shape, naming `field` in the error. */
function timeOf(field: string, value: unknown): bigint | undefined {
	if (value === undefined) return undefined;
	if (typeof value === "bigint" && value >= 0n) return value;
	throw new TypeError(`${field} must be a time, a non-negative bigint`);
}

/**
 * Check one start's shape: a time, or a live join, its min and max each rounded up to a whole
 * millisecond or null for no limit, an omitted max as zero.
 */
function checkStart(value: unknown): Start | undefined {
	if (typeof value === "object" && value !== null && "live" in value) {
		const live = (value as { live: unknown }).live;
		if (typeof live !== "object" || live === null) throw new TypeError("a live range start must be { min, max }");
		const { min, max } = live as { min: unknown; max?: unknown };
		if (min !== null && !Duration.is(min))
			throw new TypeError("a live range start's min must be a Duration or null");
		if (max !== undefined && max !== null && !Duration.is(max))
			throw new TypeError("a live range start's max must be a Duration or null");
		return {
			live: {
				min: min === null ? null : wireMillis("live range start min", min),
				max: max === null ? null : wireMillis("live range start max", max ?? Duration.ZERO),
			},
		};
	}
	return timeOf("range start", value);
}

/**
 * Check and copy a caller's ranges, refusing a malformed one rather than serving it widened. A
 * default priority or order is left out, so equal ranges compare equal however they were written.
 */
export function rangesOf(ranges: readonly Range[]): Range[] {
	if (!Array.isArray(ranges)) throw new TypeError("ranges must be an array");
	return ranges.map((range) => {
		if (typeof range !== "object" || range === null) throw new TypeError("a range must be an object");
		const out: Range = {};
		const start = checkStart(range.start);
		const end = timeOf("range end", range.end);
		if (start !== undefined) out.start = start;
		if (end !== undefined) out.end = end;
		return withPolicy(out, { priority: priorityOf(range.priority), order: orderOf(range.order) });
	});
}

// A plain JS caller can pass anything, and silently serving a typo at the default would hide it.
function priorityOf(value: number | undefined): number {
	if (value === undefined) return 0;
	if (!Number.isInteger(value) || value < -128 || value > 127)
		throw new RangeError(`priority must be an integer in -128..=127: ${value}`);
	return value;
}

function orderOf(order: Order | undefined): Order {
	if (order === undefined) return "descending";
	if (order !== "ascending" && order !== "descending") throw new TypeError(`unknown order: ${String(order)}`);
	return order;
}

/**
 * A range's priority and group order: how urgently, and in what order, its groups go out. Mirrors
 * the Rust `Policy`.
 */
export interface Policy {
	priority: number;
	order: Order;
}

/**
 * The default subscription, its one range at `priority`: how a datagram track is subscribed, whose
 * only knob is a priority.
 */
export function latestAt(priority: number): Subscription {
	return {
		ranges: [withPolicy({ start: liveStart(0) }, { priority, order: "descending" })],
	};
}

/** The policy of a range that names none. */
export const DEFAULT_POLICY: Readonly<Policy> = Object.freeze({ priority: 0, order: "descending" });

/** The policy `range` asks under. */
export function policyOf(range: Range): Policy {
	return { priority: range.priority ?? 0, order: range.order ?? "descending" };
}

/** `range` under `policy`, which it leaves out where it is the default. */
export function withPolicy(range: Range, policy: Policy): Range {
	const { priority: _, order: __, ...out } = range;
	const ranged: Range = out;
	if (policy.priority !== 0) ranged.priority = policy.priority;
	if (policy.order === "ascending") ranged.order = "ascending";
	return ranged;
}

/**
 * A number ranking how urgently a policy sends: the priority, then newest first, which wins a tie.
 * Ranges at one rank cover a range at an equal or lower one, so it adds nothing beside them.
 * Mirrors the Rust `Policy::rank`, reversed.
 */
export function policyRank(policy: Policy): number {
	return policy.priority * 2 + (policy.order === "descending" ? 1 : 0);
}

/** The policy {@link policyRank} ranks `rank`. */
export function rankPolicy(rank: number): Policy {
	const descending = ((rank % 2) + 2) % 2 === 1;
	return { priority: (rank - (descending ? 1 : 0)) / 2, order: descending ? "descending" : "ascending" };
}

/**
 * What `ranges` ask as a whole, as a wire without a policy per range carries it: the highest
 * priority, newest first if any range at that priority is. The default without any. Mirrors the
 * Rust `Policy::of`.
 */
export function rangesPolicy(ranges: Iterable<Range>): Policy {
	let top: number | undefined;
	for (const range of ranges) {
		const rank = policyRank(policyOf(range));
		if (top === undefined || rank > top) top = rank;
	}
	return top === undefined ? { ...DEFAULT_POLICY } : rankPolicy(top);
}

/** The time `range` starts from, undefined when it doesn't name one. Mirrors the Rust `Range::time`. */
export function rangeTime(range: Range): bigint | undefined {
	return typeof range.start === "bigint" ? range.start : undefined;
}

/** Whether `range` joins live, its groups going stale past its max. Mirrors the Rust `Range::is_live`. */
export function isLive(range: Range): boolean {
	return typeof range.start === "object";
}

/**
 * Whether `range` joins live at the latest group alone, whose groups go stale at once. Mirrors the
 * Rust `Range::is_latest`.
 */
export function isLatest(range: Range): boolean {
	return isLive(range) && rangeBudget(range) === 0;
}

/**
 * A live join for every group within `budget` milliseconds of the live edge ({@link NO_MAX_DELAY}
 * for every group), or at the latest group alone for zero: the one way the aggregate and the wire
 * spell it. Mirrors the Rust `Start::live`.
 */
export function liveStart(budget: number): Start {
	return { live: { min: budget === 0 ? Duration.ZERO : null, max: maxOf(budget) } };
}

/**
 * A live join's max as a budget in milliseconds, rounded up: {@link NO_MAX_DELAY} for none, and
 * zero when omitted. Mirrors the Rust `budget`.
 */
function budgetOf(max: Duration | null | undefined): number {
	if (max === null) return NO_MAX_DELAY;
	return max === undefined ? 0 : Math.min(Math.ceil(max.asMillis()), NO_MAX_DELAY);
}

/** A budget in milliseconds as a live join's max: {@link NO_MAX_DELAY} is no limit. Mirrors the Rust `max_of`. */
function maxOf(budget: number): Duration | null {
	return budget >= NO_MAX_DELAY ? null : Duration.millis(budget);
}

/**
 * The staleness budget in milliseconds of the groups `range` covers: its max for a live join, and
 * none ({@link NO_MAX_DELAY}) for history. Mirrors the Rust `Range::budget`.
 */
export function rangeBudget(range: Range): number {
	return typeof range.start === "object" ? budgetOf(range.start.live.max) : NO_MAX_DELAY;
}

/**
 * The widest staleness budget in milliseconds any of `ranges` gives a group: none while a history
 * range is asked for, and otherwise the largest live join's max, zero with no range. Mirrors the
 * Rust `Subscription::widest`.
 */
export function widest(ranges: Iterable<Range>): number {
	let widest = 0;
	for (const range of ranges) if (!isEmpty(range)) widest = Math.max(widest, rangeBudget(range));
	return widest;
}

/**
 * The range from group `start` up to the exclusive group `end`, or onward for undefined: what a
 * wire's group bounds become. Undefined when it holds nothing, which an exclusive end of 0 says
 * whatever the start. Mirrors the Rust `Range::span`.
 */
export function span(start: bigint | undefined, end: bigint | undefined): Range | undefined {
	if (end === 0n) return undefined;
	const range: Range = {};
	if (start !== undefined) range.start = start;
	if (end !== undefined) range.end = end - 1n;
	return isEmpty(range) ? undefined : range;
}

/** Whether `range` certainly delivers nothing: it ends before a time start. */
export function isEmpty(range: Range): boolean {
	const time = rangeTime(range);
	return time !== undefined && range.end !== undefined && range.end < time;
}

/**
 * A canonical order, as the Rust `Range` sorts: from the oldest group first, then by time, then
 * live joins by max, then by end, open first.
 */
export function compare(a: Range, b: Range): number {
	const rank = (range: Range): [number, bigint] => {
		// A max of none sorts first, as Rust's `Option` does.
		if (isLive(range)) return [2, BigInt(liveMax(range))];
		const time = rangeTime(range);
		return time === undefined ? [0, 0n] : [1, time];
	};
	const [ra, va] = rank(a);
	const [rb, vb] = rank(b);
	return (
		ra - rb ||
		order(va, vb) ||
		order(a.end ?? -1n, b.end ?? -1n) ||
		policyRank(policyOf(b)) - policyRank(policyOf(a))
	);
}

// A live join's max as a sort key: -1 for none, so it sorts first, else its milliseconds.
function liveMax(range: Range): number {
	const budget = rangeBudget(range);
	return budget >= NO_MAX_DELAY ? -1 : budget;
}

function order(a: bigint, b: bigint): number {
	return a < b ? -1 : a > b ? 1 : 0;
}

/** Whether two lists hold the same ranges in the same order. */
export function sameRanges(a: readonly Range[], b: readonly Range[]): boolean {
	return a.length === b.length && a.every((range, index) => rangeKey(range) === rangeKey(b[index]));
}

/**
 * Whether two lists ask for the same groups range by range, whatever their policies: a change of
 * policy alone resolves nothing again.
 */
export function sameSpans(a: readonly Range[], b: readonly Range[]): boolean {
	return a.length === b.length && a.every((range, index) => spanKey(range) === spanKey(b[index]));
}

/** A range as a string, equal exactly when the ranges are; JSON can't hold a bigint. */
export function rangeKey(range: Range): string {
	return `${spanKey(range)}@${range.priority ?? 0}${range.order === "ascending" ? "a" : "d"}`;
}

/** {@link rangeKey} without the range's policy: equal when two ranges ask for the same groups. */
function spanKey(range: Range): string {
	const start = isLive(range) ? `L${liveMax(range)}` : (rangeTime(range) ?? "");
	return `${start}..${range.end ?? ""}`;
}

/**
 * Whether `next` names the span `old` does whatever its policy and live join's max: the change a
 * reader retunes in place. Mirrors the Rust `Range::retunes`.
 */
export function retunes(old: Range, next: Range): boolean {
	return spanKey(old) === spanKey(next) || (isLive(old) && isLive(next) && old.end === next.end);
}

/**
 * The union of `ranges` in a canonical order, without empty or redundant ranges.
 *
 * Time spans merge where they overlap or touch, as the group starts they cover. The rest can't be
 * placed without the live edge, so only an open range drops what it certainly covers: the open
 * time span drops ranges starting inside it, and a range from the oldest group following the live
 * edge covers everything. A live join's max gives up groups the others keep, so it covers nothing
 * else, and live joins of the same end are one range under the largest max among them.
 *
 * Ranges fold so only within one policy. Across policies a range drops only once ranges at
 * policies that {@link covers | cover} its own already ask for every group it does, since folding
 * it into a range at another policy would lose its priority or order. Mirrors the Rust `union`.
 */
export function union(ranges: readonly Range[]): Range[] {
	const classes = new Map<number, Range[]>();
	for (const range of ranges) {
		if (isEmpty(range)) continue;
		const rank = policyRank(policyOf(range));
		const held = classes.get(rank);
		const bare = withPolicy(range, DEFAULT_POLICY);
		if (held) held.push(bare);
		else classes.set(rank, [bare]);
	}
	const out: Range[] = [];
	// The ranges at every policy covering the next, each policy covering all that follow it.
	const above: Range[] = [];
	for (const rank of [...classes.keys()].sort((a, b) => b - a)) {
		const policy = rankPolicy(rank);
		const spans = fold(classes.get(rank) ?? []);
		const covered = fold(above);
		for (const range of spans) {
			if (!sameRanges(fold([...above, range]), covered)) out.push(withPolicy(range, policy));
		}
		above.push(...spans);
	}
	out.sort(compare);
	return out;
}

// The union of `ranges`, all at one policy, as {@link union} folds them.
function fold(ranges: readonly Range[]): Range[] {
	const kept = ranges.filter((range) => !isEmpty(range));
	if (kept.some((range) => range.start === undefined && range.end === undefined)) return [{}];

	const spans: Run[] = [];
	for (const range of kept) {
		const time = rangeTime(range);
		if (time === undefined) continue;
		spans.push({ start: time, end: range.end === undefined ? UNBOUNDED : range.end + 1n });
	}
	spans.sort((a, b) => order(a.start, b.start) || order(a.end, b.end));
	const runs: Run[] = [];
	for (const span of spans) {
		const last = runs.at(-1);
		if (last && span.start <= last.end) last.end = max(last.end, span.end);
		else runs.push({ ...span });
	}

	const out: Range[] = runs.map((run) =>
		run.end === UNBOUNDED ? { start: run.start } : { start: run.start, end: run.end - 1n },
	);
	// A range with no time start can't be placed against the time spans. One from the oldest group
	// takes in every one from there ending before it.
	const live = new Map<bigint | undefined, number>();
	let oldest: Range | undefined;
	for (const range of kept) {
		if (isLive(range)) live.set(range.end, Math.max(live.get(range.end) ?? 0, rangeBudget(range)));
		else if (rangeTime(range) === undefined && (oldest === undefined || (range.end ?? 0n) > (oldest.end ?? 0n)))
			oldest = range;
	}
	if (oldest !== undefined) out.push(oldest);
	for (const [end, budget] of live) out.push({ start: liveStart(budget), ...(end === undefined ? {} : { end }) });

	out.sort(compare);
	return out.filter((range, index) => index === 0 || rangeKey(range) !== rangeKey(out[index - 1]));
}

/**
 * The lowest time any range starts from, or undefined when one names none: the floor a wire
 * without ranges carries. Mirrors the Rust `Subscription::start`.
 */
export function rangesStart(ranges: readonly Range[]): bigint | undefined {
	let floor: bigint | undefined;
	for (const range of ranges) {
		if (isEmpty(range)) continue;
		const time = rangeTime(range);
		if (time === undefined) return undefined;
		floor = min(floor ?? time, time);
	}
	return floor;
}

/**
 * The exclusive end past every range, or undefined when one is open: the cap a wire without
 * ranges carries. No range at all ends at group 0. Mirrors the Rust `Subscription::end`.
 */
export function rangesEnd(ranges: readonly Range[]): bigint | undefined {
	let end = 0n;
	for (const range of ranges) {
		if (isEmpty(range)) continue;
		if (range.end === undefined) return undefined;
		end = max(end, range.end + 1n);
	}
	return end;
}

/** The ranges a SUBSCRIBE carries for `ranges`: all but the empty ones. Mirrors the Rust `wire_ranges`. */
export function wireRanges(ranges: readonly Range[]): Range[] {
	return ranges.filter((range) => !isEmpty(range));
}

/**
 * {@link wireRanges} of `subscription`, and the group each live join among them was
 * {@link Subscription.placed | placed} at, by its index there.
 */
export function wireHeld(subscription: Subscription): { ranges: Range[]; placed: Map<number, bigint> } {
	const ranges: Range[] = [];
	const placed = new Map<number, bigint>();
	for (const [index, range] of (subscription.ranges ?? [{}]).entries()) {
		if (isEmpty(range)) continue;
		const group = subscription.placed?.get(index);
		if (group !== undefined) placed.set(ranges.length, group);
		ranges.push(range);
	}
	return { ranges, placed };
}

/**
 * `ranges` with each live join `placed` at a group, by index, as a time start there: how a wire
 * before lite-07 narrows it, whose one max age still takes the join's max (see the original
 * ranges). Mirrors the Rust `Subscription::times`.
 */
export function placedAsTimes(ranges: readonly Range[], placed: ReadonlyMap<number, bigint>): Range[] {
	if (placed.size === 0) return [...ranges];
	return ranges.map((range, index) => {
		const group = placed.get(index);
		if (group === undefined) return range;
		const out: Range = { start: group };
		if (range.end !== undefined) out.end = range.end;
		return withPolicy(out, policyOf(range));
	});
}

/** Whether every range has an end, so a lite-07 publisher ends the subscription once it covers them. */
export function bounded(ranges: readonly Range[]): boolean {
	return ranges.every((range) => range.end !== undefined);
}

/**
 * Whether a subscriber joins at the live edge: an open range with no time start, a live join or one
 * from the oldest group, following it. A time start resumes a known group instead, such as a route
 * switch picking up where the reader stopped. Mirrors the Rust `Prefs::joins_live`.
 */
export function joinsLive(ranges: readonly Range[]): boolean {
	return ranges.some((range) => rangeTime(range) === undefined && range.end === undefined);
}

/**
 * The one span a wire without ranges carries for `ranges`, which the subscribers' own reads
 * narrow again: from the lowest time start up to {@link rangesEnd}.
 *
 * A subscription whose ranges all lack a time start asks with no start, which a pre-06 publisher
 * reads as the latest group and a lite-06 one as no floor: a wire without ranges carries a live
 * join so. One mixing the two asks from group 0, since no single start covers both: the latest
 * group may sit below the time start. Mirrors the Rust `wire_span`.
 */
export function wireSpan(ranges: readonly Range[]): { start?: bigint; end?: bigint } {
	let start = rangesStart(ranges);
	if (start === undefined && ranges.some((range) => !isEmpty(range) && rangeTime(range) !== undefined)) start = 0n;
	return { start, end: rangesEnd(ranges) };
}

/** A range holding nothing: nothing sorts below group 0. Mirrors the Rust `Range::EMPTY`. */
export const EMPTY: Range = Object.freeze({ start: 1n, end: 0n });

/**
 * `ranges` with every range raised to start no earlier than `floor` and stop before the exclusive
 * `end`, without ever widening one. Mirrors the Rust `Subscription::clamped`.
 *
 * `resolved` names where each range resolved, by index, so its start becomes its own group,
 * raised to `floor` or capped at `end`. A start not resolved keeps its time, since the floor may
 * lie before it, so the caller drops what it resolves to below `floor`. An end not resolved
 * becomes the cap.
 */
export function clamped(
	ranges: readonly Range[],
	floor: bigint | undefined,
	end: bigint | undefined,
	resolved: readonly (Resolved | undefined)[],
): Range[] {
	if (floor === undefined && end === undefined) return [...ranges];
	return ranges.map((range, index) => {
		const at = resolved[index];
		let start = at ? at.start : range.start;
		if (floor !== undefined && typeof start === "bigint") start = max(start, floor);
		let requested = range.end;
		if (requested !== undefined && at?.end !== undefined) {
			if (at.end === 0n) return EMPTY;
			requested = at.end - 1n;
		}
		if (end !== undefined) {
			if (end === 0n) return EMPTY;
			requested = requested === undefined ? end - 1n : min(requested, end - 1n);
		}
		const out: Range = {};
		if (start !== undefined) out.start = start;
		if (requested !== undefined) out.end = requested;
		return withPolicy(out, policyOf(range));
	});
}

/**
 * `ranges` as a copy asked from `floor` through the exclusive `end` asks for them, and the group each
 * live join among them is {@link Subscription.placed | placed} at, by index: as {@link clamped} places
 * them, except a live join, which stays itself, placed at the group {@link clamped} starts it at. As
 * a time start it would read as history, whose groups never go stale. A join `placed` already starts
 * no earlier than where it was placed, and stays placed whatever the bounds. Mirrors the Rust
 * `Range::asked` and the resume `asked`.
 */
export function asked(
	ranges: readonly Range[],
	floor: bigint | undefined,
	end: bigint | undefined,
	resolved: readonly (Resolved | undefined)[],
	placed: ReadonlyMap<number, bigint> = new Map(),
): { ranges: Range[]; placed: Map<number, bigint> } {
	const out: Range[] = [];
	const at = new Map<number, bigint>();
	for (const [index, range] of ranges.entries()) {
		const group = placed.get(index);
		const clamp =
			group === undefined
				? clamped([range], floor, end, [resolved[index]])[0]
				: clamped([range], floor === undefined ? group : max(floor, group), end, [
						resolved[index] ?? { start: group, floored: true },
					])[0];
		const start = range.start;
		if (typeof start !== "object" || typeof clamp.start !== "bigint" || isEmpty(clamp)) {
			out.push(clamp);
			continue;
		}
		const join: Range = { start };
		if (clamp.end !== undefined) join.end = clamp.end;
		at.set(index, clamp.start);
		out.push(withPolicy(join, policyOf(range)));
	}
	return { ranges: out, placed: at };
}

/** Where a time falls among the groups a hop holds. Mirrors the Rust `Containing`. */
export type Containing =
	/**
	 * A range from it starts at this key: the newest group starting at or before it, or, once that
	 * group ended whole at or before the time, its End, so the range starts at the next group: a time
	 * past a whole group's span lies in a span no group contains.
	 */
	| { at: bigint }
	/** Every group held starts after it. */
	| "before"
	/** No group is held. */
	| "unknown";

/**
 * The groups a serving hop holds, by start, for resolving time starts and live joins. Mirrors the
 * Rust `Holdings`.
 */
export interface Holdings {
	/**
	 * Whether this hop resolves ranges against groups of its own. A hop that holds none, such as a
	 * reader following route copies, leaves its ranges to the copies.
	 */
	resolves(): boolean;
	/**
	 * Whether this hop leaves a live join to the copies it follows, holding it as before any group
	 * until one places it. Absent for one whose ranges were placed already, where a live join left
	 * with no start reached back. Mirrors the Rust `Holdings::defers`.
	 */
	defers?(): boolean;
	/**
	 * Where `time` falls among the groups held, for a range whose groups go stale past `budget` in
	 * milliseconds ({@link NO_MAX_DELAY} for none): a received copy counts a group its upstream gave
	 * up as stale only for a range within the budget it was judged under. Mirrors the Rust
	 * `Holdings::containing`.
	 */
	containing(time: bigint, budget: number): Containing;
	/** The lowest group held starting at or after `from`. */
	nextStart(from: bigint): bigint | undefined;
	/** Whether nothing more can arrive here, so a time start nothing contains reaches back to the oldest group rather than wait. */
	complete(): boolean;
	/**
	 * Whether a fill handler can look up a time start the groups held can't place in the track's
	 * history, as the Rust `Holdings::looks_up` says. Absent for none.
	 */
	looksUp?(): boolean;
	/**
	 * How far back a live join ending at `end` reaches here, its max then giving up the groups it
	 * expires: to the oldest group for a hop without this. Mirrors the Rust `Holdings::reach`.
	 */
	reach?(end: bigint | undefined): Reach;
	/**
	 * The time a live join starts at, `latest` being the latest group: `budget` milliseconds behind the
	 * live edge, where a history handler can look it up. Undefined for a join that reaches back as
	 * {@link reach} says. Mirrors the Rust `Holdings::cutoff`.
	 */
	cutoff?(latest: bigint, budget: number): bigint | undefined;
	/**
	 * Whether an upstream has yet to say which group is the latest for a live join ending at `end`: no
	 * answer so far follows the live edge that far, or the track ended with its final group unknown
	 * here. Absent for none. Mirrors the Rust `Holdings::awaits_latest`.
	 */
	awaitsLatest?(end?: bigint): boolean;
	/** Whether a latest live join must wait for a legacy bounded feed to widen before placing. */
	awaitsBounded?(end?: bigint): boolean;
	/**
	 * Whether the producer declared every start in `[start, end)` skipped, so no group starts there
	 * even in the history a handler serves. Absent for none.
	 */
	neverProduced?(start: bigint, end: bigint): boolean;
	/**
	 * Whether every start in `[start, end)` is gone for good, skipped or dropped by whoever serves the
	 * history, so a live join has nothing to wait for there. A time start still asks: only a skip proves
	 * which group contains it. Absent for none.
	 */
	gone?(start: bigint, end: bigint): boolean;
	/**
	 * Runs of times {@link containing} can't place, so a window skips its time starts in them rather
	 * than try each again whenever the groups held change. Absent, or undefined, when it can't tell,
	 * so each is tried. Mirrors the Rust `Holdings::unplaced`.
	 */
	unplaced?(): Unplaced | undefined;
}

/** How far back a live join reaches, as {@link Holdings.reach} finds it. Mirrors the Rust `Reach`. */
export type Reach =
	/**
	 * To the oldest group this hop holds: from this key, below which its cache let go of every group, or
	 * as a range from the oldest group does (`"oldest"`) where keys say nothing of that.
	 */
	| { held: bigint | "oldest"; upstream?: never }
	/** To the group starting here, the oldest an upstream said it holds. */
	| { upstream: bigint; held?: never }
	/** Its upstream has yet to say. */
	| "unknown";

/**
 * The times a {@link Holdings} can't place: sorted, disjoint runs, apart from the times a placement
 * that the groups and drops held don't decide places. `mark` changes whenever such a placement may
 * have, so a window that sees it unchanged tries only the times outside `runs` again.
 */
export type Unplaced = { runs: readonly Run[]; mark: number };

/** A hop that holds no groups of its own, such as a reader following route copies that resolve its ranges for it. */
export const UNHELD: Holdings = Object.freeze({
	resolves: () => false,
	defers: () => true,
	containing: () => "unknown" as const,
	nextStart: () => undefined,
	complete: () => true,
});

/**
 * A hop that holds no groups of its own but knows every time it is asked starts a group, such as
 * a publisher's reported start: a time start names the group starting there.
 */
export const AT_KEYS: Holdings = Object.freeze({
	...UNHELD,
	defers: () => false,
	containing: (time: bigint) => ({ at: time }),
});

type Resolution =
	| { kind: "placed" }
	/** A live join gave up waiting for its history lookup and must not ask it again. */
	| { kind: "gaveUp" }
	/** Read from the requested time until a group places it. */
	| { kind: "waiting" }
	/**
	 * Read nothing until the track's history answers. A `live` join looks up its cutoff, and reads every
	 * group its budget leaves fresh meanwhile, so a slow lookup holds back no live group, nor one arriving
	 * below the cutoff that covers it.
	 */
	| { kind: "looking"; lookup: Lookup; live: boolean };

/** One non-empty range, resolved. */
type Span = {
	/** The time it starts from, undefined when its range names none. */
	at: bigint | undefined;
	start: bigint;
	/** The exclusive end, {@link UNBOUNDED} past every group. */
	end: bigint;
	/** Whether the start names a group, rather than reaching back to the oldest one. */
	floored: boolean;
	resolution: Resolution;
	/** Its range's budget in milliseconds, which the groups it reads get. */
	budget: number;
	/** What it counts in the window's groups, missable groups, and budget layers, so taking it out uncounts exactly that. */
	reads?: Run;
	asks?: Run;
	layer?: Run;
};

/**
 * A time start being looked up: its time, and the oldest key the group containing it may start at,
 * past every group held below it. Mirrors the Rust `Looking`.
 */
export interface Lookup {
	time: bigint;
	floor: bigint;
}

/**
 * What the track's history answered a time start's lookup with: the group containing the time, no
 * group from `floor`, the oldest key it asked from, through the time, or nothing, with no handler
 * left to. `"ended"` is where the last group to start by the time ended whole, at or before it, so the
 * time lies in the pause past it: a time start starts there, and a live join at the time itself, since
 * its budget already gave that group up. `"gaveUp"` is a lookup refused, or one that outlived the
 * budget of the live joins waiting on it, which places those joins alone, by the groups held. Mirrors
 * the Rust `window::Found`.
 */
export type Found =
	| { kind: "group"; group: bigint }
	| { kind: "ended"; end: bigint }
	| { kind: "dropped"; floor: bigint }
	| { kind: "unanswered" }
	| { kind: "gaveUp" };

/**
 * A subscriber's ranges resolved to the group starts it reads, each by the key its caller gave
 * it, so an edit resolves only the ranges it adds and leaves every other where it resolved.
 * Mirrors the Rust `Window`.
 *
 * A start resolves when its range is placed, and again only when it is replaced. A live join
 * waits, reading everything, until {@link settle} names a first group. A time start the groups
 * held can't place yet asks a history handler from zero and reads nothing until resolved.
 * Without a handler it reads from its time while waiting for a group.
 */
export class Window {
	// What these were resolved from, by key, in key order.
	#ranges = new Map<bigint, Range>();
	// Each non-empty range placed, by key.
	#spans = new Map<bigint, Span>();
	// The groups the spans cover, counted so an edit moves only its own runs.
	#groups = new Cover();
	// The part of {@link #groups} a miss may ask for: see {@link missable}.
	#missable = new Cover();
	// The ranges whose live join waits on a first group, by key: everything is in range meanwhile.
	#pending = new Set<bigint>();
	/**
	 * The spans, by key, whose time start waits on a group arriving, by that time: a change to the
	 * groups held tries only those its {@link Holdings.unplaced} leaves out.
	 */
	#waiting = new ByTime();
	/** The {@link Unplaced.mark} every waiting span was last tried under. */
	#waited: number | undefined;
	/**
	 * The spans, by key, still looking up their time start, which read nothing meanwhile, by that
	 * time: kept apart so an answer finds them without visiting every span.
	 */
	#looking = new ByTime();
	/**
	 * The live joins waiting on an upstream to say where they start, by key, which read nothing
	 * meanwhile: a group held is no reason to start at it.
	 */
	#reaching = new Set<bigint>();
	/** The group each range already placed was placed at, by key: see {@link Subscription.placed}. */
	#placed = new Map<bigint, bigint>();
	// How many spans name each start, and how many name none: see {@link start}.
	#named = new Counts<bigint>();
	#unnamed = 0;
	// How many live joins look up their cutoff.
	#joining = 0;
	// The budgets of the live joins among the ranges, counted, for the widest asked.
	#budgets = new Counts<number>();
	// The non-empty history ranges among the ranges, placed or not.
	#histories = 0;
	// The groups the spans read, or may come to read once a lookup answers, by the budget of their
	// ranges: see {@link spanLayer}.
	#layers = new Map<number, Cover>();
	// {@link budget} as last read, until the budgets, the layers, or the ranges not yet placed move.
	#budget?: Budget;

	/** Resolve `ranges`, keyed by position, against `holdings`, `latest` being the latest group. */
	constructor(ranges: readonly Range[], latest: bigint | undefined, holdings: Holdings = UNHELD) {
		for (const [index, range] of ranges.entries()) {
			this.#ranges.set(BigInt(index), range);
			this.#countBudget(range, 1);
		}
		this.#place(latest, holdings);
	}

	/**
	 * {@link Window} for ranges the caller keys itself, in key order, each starting at the group `placed`
	 * of its key gives, if any. Mirrors the Rust `Window::keyed_placed`.
	 */
	static keyed(
		ranges: Iterable<readonly [bigint, Range]>,
		latest: bigint | undefined,
		holdings: Holdings = UNHELD,
		placed: (key: bigint) => bigint | undefined = () => undefined,
	): Window {
		const window = new Window([], undefined, holdings);
		for (const [key, range] of ranges) {
			window.#ranges.set(key, range);
			window.#countBudget(range, 1);
			const group = placed(key);
			if (group !== undefined) window.#placed.set(key, group);
		}
		window.#place(latest, holdings);
		return window;
	}

	/**
	 * How long each group stays worth delivering once superseded, as these ranges set it: the same
	 * value until the ranges or where they are placed move. Mirrors the Rust `Window::budget`.
	 */
	budget(): Budget {
		if (this.#budget) return this.#budget;
		this.#budget = new Budget({
			layers: [...this.#layers].map(([budget, cover]) => [budget, cover.runs()] as const),
			unplaced: this.#unplacedBudgets((key) => this.#ranges.get(key)),
			widest: this.#histories > 0 ? NO_MAX_DELAY : (this.#budgets.last() ?? 0),
		});
		return this.#budget;
	}

	/**
	 * Each range not yet placed, as `rangeOf` its key says, as the exclusive end of the groups it may
	 * cover and its budget: a pending one may cover any up to its end, since every group is in range
	 * meanwhile, and a live join still reaching may start at any. Mirrors the Rust
	 * `Window::unplaced_budgets`.
	 */
	#unplacedBudgets(rangeOf: (key: bigint) => Range | undefined): [bigint, number][] {
		const unplaced: [bigint, number][] = [];
		for (const key of [...this.#pending, ...this.#reaching]) {
			const range = rangeOf(key);
			if (range === undefined || isEmpty(range)) continue;
			unplaced.push([range.end === undefined ? UNBOUNDED : range.end + 1n, rangeBudget(range)]);
		}
		return unplaced;
	}

	/**
	 * The ranges covering group `key`, by key, each with the budget in milliseconds `rangeOf` its key
	 * gives, these ranges as given by default: a range not yet placed may cover any group up to its
	 * end, as in {@link budget}. A range looking its start up covers only the groups it reads, none
	 * until the answer places it, though its budget already reaches from the floor it asked. Mirrors the
	 * Rust `Window::coverage`.
	 */
	covering(key: bigint, rangeOf = (id: bigint) => this.#ranges.get(id)): [bigint, number][] {
		const ids: bigint[] = [];
		for (const [id, span] of this.#spans)
			if (span.reads && span.reads.start <= key && key < span.reads.end) ids.push(id);
		for (const id of [...this.#pending, ...this.#reaching]) {
			const range = rangeOf(id);
			if (range !== undefined && !isEmpty(range) && (range.end === undefined || range.end >= key)) ids.push(id);
		}
		const covering: [bigint, number][] = [];
		for (const id of ids) {
			const range = rangeOf(id);
			if (range !== undefined) covering.push([id, rangeBudget(range)]);
		}
		return covering;
	}

	/**
	 * {@link budget} with each range's staleness taken from `ranges`, by key, rather than from the
	 * range it was placed as: a front's reader places a live join where a copy resolved it, as a time
	 * start, and the join's groups still go stale past its max. Mirrors the Rust `Window::budget_of`.
	 */
	budgetOf(ranges: ReadonlyMap<bigint, Range>): Budget {
		const layers = new Map<number, Cover>();
		for (const [key, span] of this.#spans) {
			const range = ranges.get(key);
			if (!span.layer || range === undefined) continue;
			const budget = rangeBudget(range);
			const layer = layers.get(budget) ?? new Cover();
			layers.set(budget, layer);
			layer.add(span.layer.start, span.layer.end, 1);
		}
		return new Budget({
			layers: [...layers].map(([budget, cover]) => [budget, cover.runs()] as const),
			unplaced: this.#unplacedBudgets((key) => ranges.get(key)),
			widest: widest(ranges.values()),
		});
	}

	// Count a live join's budget among {@link #budgets}, or a history range among {@link #histories},
	// once more, or once less for a `delta` of -1.
	#countBudget(range: Range, delta: 1 | -1): void {
		if (!isLive(range)) {
			if (isEmpty(range)) return;
			this.#histories += delta;
		} else if (delta > 0) this.#budgets.add(rangeBudget(range));
		else this.#budgets.remove(rangeBudget(range));
		this.#budget = undefined;
	}

	/**
	 * The widest finite max among the live joins, undefined when no range gives a group up. Mirrors the
	 * Rust `Window::live_budget`.
	 */
	liveBudget(): number | undefined {
		return this.#budgets.before(NO_MAX_DELAY);
	}

	/** What these were resolved from, in key order. Costs every range. */
	get ranges(): Range[] {
		return [...this.#ranges.values()];
	}

	/**
	 * Retire the ranges keyed `retire`, then resolve `add`, leaving every other range where it
	 * resolved. A key added again replaces its range in place, but a live join added again with only
	 * its max or policy changed, and placed as it was, keeps where it started, as does any other range
	 * added again with only its policy changed. One at the latest group alone that widens is replaced:
	 * it now reaches the groups below. Any other key added is past every key held. Each range starts at
	 * the group `placed` of its key gives, if any. Costs the ranges edited, never the rest. Returns
	 * whether any group it reads, or how long one stays fresh, may have moved: a change of policy alone
	 * moves none. Mirrors the Rust `Window::edit_placed`.
	 */
	edit(
		retire: Iterable<bigint>,
		add: readonly (readonly [bigint, Range])[],
		latest: bigint | undefined,
		holdings: Holdings = UNHELD,
		placed: (key: bigint) => bigint | undefined = () => undefined,
	): boolean {
		let moved = false;
		const retuned = new Set<bigint>();
		for (const [key, range] of add) {
			const old = this.#ranges.get(key);
			if (old === undefined || !retunes(old, range) || this.#placed.get(key) !== placed(key)) continue;
			// A live join keeps where it started if it was placed already, or reached at least as far back
			// as it now does, and any range whose policy alone moved keeps where it resolved; one added
			// again unchanged resolves afresh.
			const kept = isLive(range)
				? this.#placed.has(key) || !isLatest(old) || isLatest(range)
				: rangeKey(old) !== rangeKey(range);
			if (kept) retuned.add(key);
		}
		const readded = new Set(add.map(([key]) => key));
		for (const key of retire) {
			if (retuned.has(key)) continue;
			moved = true;
			this.#retire(key);
			// One added again is replaced in place below, keeping its order.
			if (!readded.has(key)) {
				const range = this.#ranges.get(key);
				if (range) this.#countBudget(range, -1);
				this.#ranges.delete(key);
				this.#placed.delete(key);
			}
		}
		for (const [key, range] of add) {
			const old = this.#ranges.get(key);
			if (
				retuned.has(key) &&
				old !== undefined &&
				retunes(old, range) &&
				rangeBudget(old) === rangeBudget(range)
			) {
				// Its policy alone moved, which nothing here reads.
				this.#ranges.set(key, range);
				continue;
			}
			moved = true;
			if (old !== undefined) this.#countBudget(old, -1);
			this.#countBudget(range, 1);
			if (retuned.has(key)) {
				this.#ranges.set(key, range);
				// Its groups take the new budget where it stands.
				const span = this.#spans.get(key);
				if (span) {
					this.#uncount(key, span);
					this.#count(key, { ...span, budget: rangeBudget(range) });
				}
				continue;
			}
			this.#retire(key);
			this.#ranges.set(key, range);
			const group = placed(key);
			if (group === undefined) this.#placed.delete(key);
			else this.#placed.set(key, group);
			if (!isEmpty(range)) this.#placeRange(key, latest, holdings);
		}
		return moved;
	}

	// Take out what the range keyed `key` placed, leaving the range itself.
	#retire(key: bigint): void {
		const pending = this.#pending.delete(key);
		if (this.#reaching.delete(key) || pending) this.#budget = undefined;
		const span = this.#spans.get(key);
		if (span) this.#uncount(key, span);
	}

	/** Whether a live join still waits on a first group. */
	get pending(): boolean {
		return this.#pending.size > 0;
	}

	/** Whether a live join waits on an upstream to say where it starts. Mirrors the Rust `Window::is_reaching`. */
	get reaching(): boolean {
		return this.#reaching.size > 0;
	}

	/**
	 * Whether this reads a track's final group whichever it is, `last` being the last time below its
	 * end: a live join waits to learn it, or a range stays open over `last`.
	 */
	wantsTail(last: bigint): boolean {
		return this.reaching || (this.#groups.openFrom() !== undefined && this.#groups.contains(last));
	}

	/**
	 * The keys of the ranges still waiting on a live join or a time start. Mirrors the Rust
	 * `Window::unsettled`.
	 */
	unsettled(): Set<bigint> {
		const keys = new Set([...this.#pending, ...this.#reaching.keys()]);
		for (const entry of this.#waiting.all()) for (const key of entry.keys) keys.add(key);
		for (const entry of this.#looking.all()) for (const key of entry.keys) keys.add(key);
		return keys;
	}

	/**
	 * Whether a range not yet placed may still come to hold group `key`: placed, it starts at or below
	 * the group its time or live edge falls in, which may be `key` or one below. A time at or past
	 * `end`, where group `key` is known to end, falls in a later group, however far the range got
	 * placing it. Mirrors the Rust `Window::may_hold`.
	 */
	mayHold(key: bigint, end: bigint | undefined): boolean {
		const reaches = (unsettled: bigint) => {
			const range = this.#ranges.get(unsettled);
			if (range === undefined || (range.end !== undefined && range.end < key)) return false;
			const time = rangeTime(range);
			return time === undefined || end === undefined || time < end;
		};
		for (const unsettled of this.#pending) if (reaches(unsettled)) return true;
		for (const unsettled of this.#reaching) if (reaches(unsettled)) return true;
		for (const timed of [this.#waiting, this.#looking]) {
			const entries = end === undefined ? timed.all() : timed.in(0n, end);
			for (const entry of entries) for (const unsettled of entry.keys) if (reaches(unsettled)) return true;
		}
		return false;
	}

	/** Whether nothing is left to resolve as groups arrive. */
	get settled(): boolean {
		return this.#pending.size === 0 && !this.#unplaced() && this.#looking.size === 0;
	}

	/**
	 * Resolve what the groups now held settle: live joins once `latest` exists or the holdings can
	 * tell where they start, and time starts once a group arrives. Returns whether the groups in
	 * range moved.
	 */
	settle(latest: bigint | undefined, holdings: Holdings = UNHELD): boolean {
		if (this.pending) {
			if (latest === undefined) return false;
			// Every range places again, as when first resolved: the first group arrives once per track.
			this.#place(latest, holdings);
			return !this.pending;
		}
		let moved = false;
		if (this.#reaching.size > 0) {
			const placed = this.#spans.size;
			const reaching = [...this.#reaching];
			this.#reaching.clear();
			this.#budget = undefined;
			for (const key of reaching) this.#placeRange(key, latest, holdings);
			moved = this.#spans.size > placed;
		}
		if (this.#waiting.size > 0 && this.#startWaiting(holdings)) moved = true;
		return moved;
	}

	// Start the spans whose time start waits on a group, once one arrived, or once nothing can
	// arrive any more. Only the times the holdings may now place are tried, so a change placing one
	// of them costs that one, not every span still waiting. Returns whether any started.
	#startWaiting(holdings: Holdings): boolean {
		const complete = holdings.complete();
		const unplaced = complete ? undefined : holdings.unplaced?.();
		let tried: Timed[];
		if (unplaced !== undefined && this.#waited === unplaced.mark) {
			tried = [];
			for (const gap of outside(unplaced.runs)) {
				for (const entry of this.#waiting.takeIn(gap.start, gap.end)) tried.push(entry);
			}
		} else {
			tried = this.#waiting.takeAll();
			this.#waited = unplaced?.mark;
		}
		let started = false;
		for (const entry of tried) {
			// Every key waiting on one time waits under the widest budget among their ranges.
			const containing = holdings.containing(entry.time, this.#widestOf(entry.keys));
			let start: bigint;
			let floored: boolean;
			if (typeof containing === "object") [start, floored] = [containing.at, true];
			// The group holding it is older than any held, or nothing can arrive.
			else if (containing === "before" || complete) [start, floored] = [0n, false];
			else {
				this.#waiting.put(entry);
				continue;
			}
			started = true;
			for (const key of entry.keys) this.#startSpan(key, entry.time, start, floored, holdings);
		}
		return started;
	}

	// Start the span keyed `key`, whose time start `at` waited, at `start`: looked up where the
	// groups held can't place it, as when first resolved, and otherwise reading its groups.
	#startSpan(key: bigint, at: bigint, start: bigint, floored: boolean, holdings: Holdings): void {
		const span = this.#spans.get(key);
		if (!span) return;
		this.#uncount(key, span);
		const lookUpAgain = span.resolution.kind !== "gaveUp";
		span.start = start;
		span.floored = floored;
		const range = this.#ranges.get(key);
		const live = range !== undefined && isLive(range);
		const floor = lookUpAgain ? unresolved(at, start, floored, live, holdings) : undefined;
		span.resolution = { kind: "placed" };
		if (floor !== undefined) lookUp(span, { time: at, floor }, live);
		else if (live) passPause(span, at, holdings);
		this.#count(key, span);
	}

	/**
	 * The time starts still waiting on the groups held, lowest first: what a received copy asks its
	 * upstream to place. Mirrors the Rust `Window::asks`.
	 */
	asks(): bigint[] {
		const times: bigint[] = [];
		for (const entry of this.#waiting.all()) times.push(entry.time);
		return times;
	}

	/**
	 * The times in `[start, end)` of the time starts not yet resolved: waiting on the groups held, or
	 * on a lookup of the track's history. The group containing each starts at or before its time, so
	 * one at or past a read's floor and below a group may still land between them. Mirrors the Rust
	 * `Window::unresolved_in`.
	 */
	unresolvedIn(start: bigint, end: bigint): bigint[] {
		const times: bigint[] = [];
		for (const entry of this.#waiting.in(start, end)) times.push(entry.time);
		for (const entry of this.#looking.in(start, end)) times.push(entry.time);
		return times;
	}

	/** Whether group `key` is in range. Everything is while a live join waits on a first group. */
	contains(key: bigint): boolean {
		return this.pending || this.#groups.contains(key);
	}

	/**
	 * Whether a range placed so far holds group `key`: unlike {@link contains}, not every group while a
	 * live join waits on a first group. Mirrors the Rust `Window::holds`.
	 */
	holds(key: bigint): boolean {
		return this.#groups.contains(key);
	}

	/** The lowest group in range at or above `from`, undefined when none is. `from` itself while a live join waits on a first group. */
	next(from: bigint): bigint | undefined {
		return this.pending ? from : this.#groups.next(from);
	}

	/** The highest group in range below `before`, undefined when none is. The one just below while a live join waits on a first group. */
	prev(before: bigint): bigint | undefined {
		if (this.pending) return before > 0n ? before - 1n : undefined;
		return this.#groups.prev(before);
	}

	/**
	 * The lowest group in range, undefined while a start waits, a time start's lookup included: it may
	 * resolve to a group below every one in range. Nothing in range floors at group 0.
	 */
	floor(): bigint | undefined {
		if (this.pending || this.#unplaced() || this.#looking.size > 0) return undefined;
		return this.#groups.lowest() ?? 0n;
	}

	/**
	 * The lowest group the ranges name, undefined while one reaches back to the oldest group or a
	 * start waits.
	 */
	start(): bigint | undefined {
		if (this.pending || this.#reaching.size > 0 || this.#unnamed > 0) return undefined;
		return this.#named.first();
	}

	/** The exclusive end past every group in range, undefined when one stays open or a start waits. Nothing in range ends at 0. */
	end(): bigint | undefined {
		if (!this.settled) return undefined;
		const end = this.#groups.end();
		return end === UNBOUNDED ? undefined : end;
	}

	/** The runs in range from `from` up to the exclusive `end`, lowest first. */
	runs(from = 0n, end = UNBOUNDED): Run[] {
		if (from >= end) return [];
		if (this.pending) return [{ start: from, end }];
		return this.#groups.runs(from, end);
	}

	/**
	 * The runs the placed ranges name: unlike {@link runs}, a live join still waiting on a first
	 * group names none of them. Mirrors the Rust `Window::placed`.
	 */
	placed(from = 0n, end = UNBOUNDED): Run[] {
		return from >= end ? [] : this.#groups.runs(from, end);
	}

	/**
	 * The part of {@link runs} a miss may ask a fill for: all of it but what starts before a time
	 * start that fell before every group held. Mirrors the Rust `Window::missable`.
	 */
	missable(from = 0n, end = UNBOUNDED): Run[] {
		if (from >= end) return [];
		if (this.pending) return [{ start: from, end }];
		return this.#missable.runs(from, end);
	}

	/**
	 * The range keyed `key` resolved: undefined for one whose start still waits, or is still looked
	 * up, or that isn't held. One empty as given ends at its start. Mirrors the Rust
	 * `Window::resolved_key`.
	 */
	resolvedKey(key: bigint): Resolved | undefined {
		const range = this.#ranges.get(key);
		if (range === undefined) return undefined;
		const time = rangeTime(range);
		if (time !== undefined && isEmpty(range)) return { start: time, end: time, floored: true };
		const span = this.#spans.get(key);
		if (span?.resolution.kind !== "placed") return undefined;
		return { start: span.start, end: span.end === UNBOUNDED ? undefined : span.end, floored: span.floored };
	}

	/** Each range resolved, in key order, as {@link resolvedKey} reads it. Mirrors the Rust `Window::resolved`. */
	resolved(): (Resolved | undefined)[] {
		return [...this.#ranges.keys()].map((key) => this.resolvedKey(key));
	}

	/**
	 * Where each range starts once delivery starts at `from`, in key order: undefined for one with
	 * no group there, or whose start still waits. Mirrors the Rust `Window::starts`.
	 */
	starts(from: bigint): (bigint | undefined)[] {
		return this.resolved().map((range) => {
			if (!range) return undefined;
			const start = max(range.start, from);
			return range.end === undefined || range.end > start ? start : undefined;
		});
	}

	/** The time starts still looked up, by time. Mirrors the Rust `Window::lookups`. */
	lookups(): Lookup[] {
		const lookups: Lookup[] = [];
		for (const { keys } of this.#looking.all()) {
			for (const key of keys) {
				const resolution = this.#spans.get(key)?.resolution;
				if (resolution?.kind === "looking") lookups.push(resolution.lookup);
			}
		}
		return lookups;
	}

	/** Whether a live join still looks its cutoff up, which its budget gives up on in time. */
	get joins(): boolean {
		return this.#joining > 0;
	}

	/**
	 * The widest budget in milliseconds among the live joins looking up `time`, undefined when none is.
	 * Mirrors the Rust `Window::joining`.
	 */
	joining(time: bigint): number | undefined {
		if (this.#joining === 0) return undefined;
		let widest: number | undefined;
		for (const { keys } of this.#looking.in(time, time + 1n)) {
			for (const key of keys) {
				const range = this.#ranges.get(key);
				if (range !== undefined && isLive(range)) widest = Math.max(widest ?? 0, rangeBudget(range));
			}
		}
		return widest;
	}

	/**
	 * The last group to start by `time` is the one at `key`, whose span has yet to say whether it contains
	 * the time. Until it does, the live joins looking the time up read only what lands past it: it may
	 * have ended before their cutoff. Returns whether the groups in range moved. Mirrors the Rust
	 * `Window::hold_back`.
	 */
	holdBack(time: bigint, key: bigint): boolean {
		const joins = [...this.#looking.in(time, time + 1n)].flatMap((entry) => [...entry.keys]);
		let moved = false;
		for (const join of joins) {
			const span = this.#spans.get(join);
			if (span?.resolution.kind !== "looking" || !span.resolution.live) continue;
			this.#uncount(join, span);
			span.start = key + 1n;
			this.#count(join, span);
			moved = true;
		}
		return moved;
	}

	/**
	 * Whether the groups held, filled ones included, and the keys gone now tell where the live joins
	 * looking up `time` start, so they need no answer. Mirrors the Rust `Window::joined`.
	 */
	joined(time: bigint, holdings: Holdings): boolean {
		const placed = holdings.containing(time, this.budget().widest());
		if (placed === "unknown") return false;
		const [start, floored] = placed === "before" ? [0n, false] : [placed.at, true];
		return unresolved(time, start, floored, true, holdings) === undefined;
	}

	/**
	 * A live group at `key`, a range from `time` starting at `start`, supersedes a pending lookup only if
	 * no gap could hold a closer group.
	 */
	foundLive(time: bigint, key: bigint, start: bigint, holdings: Holdings): boolean {
		return (
			unresolved(time, start, true, false, holdings) === undefined &&
			this.found(time, foundFrom(key, start), holdings)
		);
	}

	/**
	 * The lookup of time start `at` answered: its spans start where the answer says, never where the
	 * groups held happen to. Left unanswered because no handler is left, they start where the groups
	 * held say, as with no handler at all, unless the cache since evicted the group their floor was
	 * past and a handler is back: then they look it up again from lower down. Given up, its live joins
	 * start where the groups held say too, and it looks up nothing again. Returns whether the groups in
	 * range moved. Mirrors the Rust `Window::found`.
	 */
	found(at: bigint, found: Found, holdings: Holdings = UNHELD): boolean {
		const keys = [...this.#looking.in(at, at + 1n)].flatMap((entry) => [...entry.keys]);
		let moved = false;
		for (const key of keys) {
			const span = this.#spans.get(key);
			if (span?.resolution.kind !== "looking") continue;
			const { live } = span.resolution;
			if (found.kind === "gaveUp" && !live) continue;
			moved = true;
			this.#uncount(key, span);
			const asked = span.resolution.lookup.floor;
			span.resolution = { kind: "placed" };
			if (found.kind === "group") {
				span.start = found.group;
				span.floored = true;
			} else if (found.kind === "ended") {
				span.start = live ? pastPause(at, found.end, span.budget, holdings) : found.end;
				span.floored = true;
			} else if (found.kind === "dropped") {
				// A floor is one past the group held below the time, which then holds it; from 0, no
				// group starts at or before it, so the span reads from the time on.
				span.start = found.floor > 0n ? found.floor - 1n : at;
				span.floored = true;
			} else {
				const containing = holdings.containing(at, this.#budgetOf(key));
				span.start = typeof containing === "object" ? containing.at : 0n;
				span.floored = typeof containing === "object";
				// Still nothing held to place it: wait on a group again, as with no handler.
				if (found.kind === "gaveUp" && live && containing === "unknown" && !holdings.complete())
					span.resolution = { kind: "gaveUp" };
				else if (containing === "unknown" && !holdings.complete()) span.resolution = { kind: "waiting" };
				// Nothing held at or before the time any more, maybe nothing at all: the group containing
				// it may start anywhere below the floor asked.
				const floor = span.floored
					? unresolved(at, span.start, true, live, holdings)
					: holdings.looksUp?.()
						? 0n
						: undefined;
				if (found.kind === "unanswered" && floor !== undefined && floor < asked) {
					lookUp(span, { time: at, floor }, live);
				}
				if (live) passPause(span, at, holdings);
			}
			this.#count(key, span);
		}
		return moved;
	}

	/**
	 * What rebuilding from the spans would read, may ask a miss for, and name as its start, for a test
	 * to check the counted runs against.
	 */
	fresh(): { runs: Run[]; missable: Run[]; named: bigint | undefined } {
		const groups: Run[] = [];
		const missable: Run[] = [];
		let named: bigint | undefined;
		for (const span of this.#spans.values()) {
			const [reads, asks] = spanReads(span);
			if (reads) groups.push(reads);
			if (asks) missable.push(asks);
			if (span.floored) named = min(named ?? span.start, span.start);
		}
		return { runs: merge(groups), missable: merge(missable), named: this.#unplaced() ? undefined : named };
	}

	/**
	 * The lowest group a range names, undefined when none does or a start waits. Unlike {@link start}, a
	 * range reaching back to the oldest group names nothing. Mirrors the Rust `Window::named`.
	 */
	named(): bigint | undefined {
		if (this.pending || this.#unplaced() || this.#joining > 0) return undefined;
		return this.#named.first();
	}

	// Whether a time start waits on the groups held, or a live join on an upstream, to place it.
	#unplaced(): boolean {
		return this.#waiting.size > 0 || this.#reaching.size > 0;
	}

	// The budget of the range keyed `key`, none for one not held.
	#budgetOf(key: bigint): number {
		const range = this.#ranges.get(key);
		return range === undefined ? NO_MAX_DELAY : rangeBudget(range);
	}

	// The widest budget among the ranges keyed `keys`.
	#widestOf(keys: Iterable<bigint>): number {
		let widest = 0;
		for (const key of keys) widest = Math.max(widest, this.#budgetOf(key));
		return widest;
	}

	// Resolve every range again from scratch.
	#place(latest: bigint | undefined, holdings: Holdings): void {
		this.#reaching.clear();
		this.#spans.clear();
		this.#pending.clear();
		this.#waiting = new ByTime();
		this.#looking = new ByTime();
		this.#groups = new Cover();
		this.#missable = new Cover();
		this.#layers.clear();
		this.#budget = undefined;
		this.#named = new Counts();
		this.#unnamed = 0;
		this.#joining = 0;
		for (const [key, range] of this.#ranges) {
			if (!isEmpty(range)) this.#placeRange(key, latest, holdings);
		}
		// Each span waiting was just tried against these holdings.
		this.#waited = holdings.unplaced?.()?.mark;
	}

	// Resolve the non-empty range keyed `key` into a span, or note what it waits on.
	#placeRange(key: bigint, latest: bigint | undefined, holdings: Holdings): void {
		const range = this.#ranges.get(key);
		if (range === undefined) return;
		const end = range.end === undefined ? UNBOUNDED : range.end + 1n;
		const budget = rangeBudget(range);
		// Placed already where an earlier copy resolved it, or at an exact group (lite-07 Position): never
		// an earlier group.
		const group = this.#placed.get(key);
		// A live join past the latest group alone starts from a time too, where a handler can look one up,
		// rather than read the whole history to give most of it up.
		const cutoff =
			isLive(range) && !isLatest(range) && latest !== undefined ? holdings.cutoff?.(latest, budget) : undefined;
		const at = group === undefined ? (cutoff ?? rangeTime(range)) : undefined;
		const start: Placed =
			group !== undefined
				? { group, floored: true }
				: isLive(range) && at === undefined
					? live(range, latest, holdings)
					: startOf(at, latest, budget, holdings);
		if (start === "pending" || start === "reaching") {
			(start === "pending" ? this.#pending : this.#reaching).add(key);
			this.#budget = undefined;
			return;
		}
		if (start === "waiting") {
			// With a history handler the lookup alone places the start, even on an empty track.
			const span: Span = { at, start: 0n, end, floored: false, resolution: { kind: "waiting" }, budget };
			if (at !== undefined && holdings.looksUp?.()) lookUp(span, { time: at, floor: 0n }, isLive(range));
			this.#count(key, span);
			return;
		}
		// A time start the groups held can't place reads nothing until its lookup answers.
		const floor =
			at === undefined ? undefined : unresolved(at, start.group, start.floored, isLive(range), holdings);
		const span: Span = {
			at,
			start: start.group,
			end,
			floored: start.floored,
			resolution: { kind: "placed" },
			budget,
		};
		if (at !== undefined && floor !== undefined) lookUp(span, { time: at, floor }, isLive(range));
		else if (at !== undefined && isLive(range)) passPause(span, at, holdings);
		this.#count(key, span);
	}

	// Hold `span` under `key`, counting the groups it reads and where it starts.
	#count(key: bigint, span: Span): void {
		[span.reads, span.asks] = spanReads(span);
		span.layer = spanLayer(span);
		if (span.reads) this.#groups.add(span.reads.start, span.reads.end, 1);
		if (span.layer) {
			const layer = this.#layers.get(span.budget) ?? new Cover();
			this.#layers.set(span.budget, layer);
			layer.add(span.layer.start, span.layer.end, 1);
			this.#budget = undefined;
		}
		if (span.asks) this.#missable.add(span.asks.start, span.asks.end, 1);
		if (span.floored) this.#named.add(span.start);
		else this.#unnamed++;
		if (span.resolution.kind === "looking") {
			this.#looking.add(span.resolution.lookup.time, key);
			if (span.resolution.live) this.#joining++;
		}
		if (span.resolution.kind === "waiting" || span.resolution.kind === "gaveUp")
			this.#waiting.add(span.at ?? 0n, key);
		this.#spans.set(key, span);
	}

	// Take back what {@link #count} counted for `span`, and take it out of the spans.
	#uncount(key: bigint, span: Span): void {
		if (span.reads) this.#groups.add(span.reads.start, span.reads.end, -1);
		if (span.layer) {
			const layer = this.#layers.get(span.budget);
			layer?.add(span.layer.start, span.layer.end, -1);
			if (layer?.lowest() === undefined) this.#layers.delete(span.budget);
			this.#budget = undefined;
		}
		if (span.asks) this.#missable.add(span.asks.start, span.asks.end, -1);
		if (span.floored) this.#named.remove(span.start);
		else this.#unnamed--;
		if (span.resolution.kind === "looking") {
			this.#looking.remove(span.resolution.lookup.time, key);
			if (span.resolution.live) this.#joining--;
		}
		if (span.resolution.kind === "waiting" || span.resolution.kind === "gaveUp")
			this.#waiting.remove(span.at ?? 0n, key);
		this.#spans.delete(key);
	}
}

/**
 * How long each group stays worth delivering once superseded, in milliseconds, as a reader's ranges
 * set it: the widest budget among the ranges covering it, a live join's being its max, and a history
 * range's as long as the publisher keeps it ({@link NO_MAX_DELAY}). A range not yet placed may cover
 * any group up to its end. A group none covers, such as one handed out before the ranges moved, gets
 * the widest budget any range asks: it was reached through one of them, so a history range keeps it
 * from going stale. Immutable: a window hands out a new one when its ranges move. Mirrors the Rust
 * `Budget`.
 */
export class Budget {
	/** The groups the placed ranges cover, by the budget they give, widest first, each sorted and disjoint. */
	readonly layers: readonly (readonly [number, readonly Run[]])[];
	/**
	 * The ranges not yet placed, each as the exclusive end of the groups it may cover and its budget:
	 * by end ascending, budget descending, leaving out any another covers at least as widely.
	 */
	readonly unplaced: readonly (readonly [bigint, number])[];
	// The widest budget any range asks, placed or not, which a group no range covers gets.
	readonly #widest: number;

	constructor(parts: {
		layers: readonly (readonly [number, readonly Run[]])[];
		unplaced: readonly (readonly [bigint, number])[];
		widest: number;
	}) {
		this.layers = parts.layers.filter(([, runs]) => runs.length > 0).sort(([a], [b]) => b - a);
		// A range covering through a later group at least as widely hides one through an earlier.
		const unplaced = [...parts.unplaced].sort(([a, x], [b, y]) => (a < b ? -1 : a > b ? 1 : x - y));
		const kept: (readonly [bigint, number])[] = [];
		for (let i = unplaced.length - 1; i >= 0; i--) {
			const wider = kept.at(-1);
			if (wider === undefined || unplaced[i][1] > wider[1]) kept.push(unplaced[i]);
		}
		this.unplaced = kept.reverse();
		this.#widest = parts.widest;
	}

	/** The same budget for every group. */
	static uniform(budget: number): Budget {
		return new Budget({ layers: [], unplaced: [], widest: budget });
	}

	/** Add budgets for placed runs while retaining the fallback budget for uncovered groups. */
	withLayers(additions: readonly (readonly [number, readonly Run[]])[]): Budget {
		if (additions.length === 0) return this;
		return new Budget({ layers: [...this.layers, ...additions], unplaced: this.unplaced, widest: this.#widest });
	}

	/** This budget, each group's no wider than `bound`, undefined for none. */
	clamped(bound: number | undefined): Budget {
		if (bound === undefined) return this;
		const layers = this.layers.map(([budget, runs]) => [Math.min(budget, bound), runs] as const);
		if (this.#widest <= bound && layers.every(([budget], index) => budget === this.layers[index][0])) return this;
		return new Budget({
			layers,
			unplaced: this.unplaced.map(([end, budget]) => [end, Math.min(budget, bound)] as const),
			widest: Math.min(this.#widest, bound),
		});
	}

	/** How long group `key` stays worth delivering once superseded. */
	at(key: bigint): number {
		let at: number | undefined;
		for (const [budget, runs] of this.layers) {
			const run = runs[runsFrom(runs, key)];
			if (run !== undefined && run.start <= key) {
				at = budget;
				break;
			}
		}
		const unplaced = this.unplaced[this.#unplacedFrom(key)];
		if (unplaced !== undefined) at = Math.max(at ?? 0, unplaced[1]);
		return at ?? this.#widest;
	}

	/** The widest budget any group gets, counting a range not yet placed. */
	widest(): number {
		return this.#widest;
	}

	/** The widest budget any group in `[start, end)` gets. */
	maxIn(start: bigint, end: bigint): number {
		let widest = this.at(start);
		for (let at = start; ; ) {
			const [budget, next] = this.stretch(at);
			widest = Math.max(widest, budget);
			if (next === undefined || next >= end) return widest;
			at = next;
		}
	}

	/** Whether every group gets the same budget. */
	isUniform(): boolean {
		return (
			this.layers.every(([budget]) => budget === this.#widest) &&
			this.unplaced.every(([, budget]) => budget === this.#widest)
		);
	}

	/** Whether `other` gives every group the same budget. */
	equals(other: Budget | undefined): boolean {
		if (other === this) return true;
		return (
			other !== undefined &&
			this.#widest === other.#widest &&
			this.layers.length === other.layers.length &&
			this.layers.every(([budget, runs], i) => {
				const [otherBudget, otherRuns] = other.layers[i];
				return (
					budget === otherBudget &&
					(runs === otherRuns ||
						(runs.length === otherRuns.length &&
							runs.every((run, j) => run.start === otherRuns[j].start && run.end === otherRuns[j].end)))
				);
			}) &&
			this.unplaced.length === other.unplaced.length &&
			this.unplaced.every(([end, budget], i) => end === other.unplaced[i][0] && budget === other.unplaced[i][1])
		);
	}

	/** `[start, end)` cut where the budget changes, each stretch with its budget, lowest first. */
	runs(start: bigint, end: bigint): [Run, number][] {
		const runs: [Run, number][] = [];
		for (let at = start; at < end; ) {
			const [budget, next] = this.stretch(at);
			const to = next === undefined ? end : min(next, end);
			runs.push([{ start: at, end: to }, budget]);
			at = to;
		}
		return runs;
	}

	/** The budget of group `key`, and the next key whose budget differs, undefined for none. */
	stretch(key: bigint): [number, bigint | undefined] {
		const budget = this.at(key);
		if (this.isUniform()) return [budget, undefined];
		for (let cut = this.#cutAfter(key); cut !== undefined; cut = this.#cutAfter(cut)) {
			if (this.at(cut) !== budget) return [budget, cut];
		}
		return [budget, undefined];
	}

	// The next key past `key` where a layer's run or an unplaced range starts or ends, so the budget
	// may change.
	#cutAfter(key: bigint): bigint | undefined {
		let cut: bigint | undefined;
		const take = (at: bigint) => {
			if (at < UNBOUNDED) cut = cut === undefined ? at : min(cut, at);
		};
		for (const [, runs] of this.layers) {
			const run = runs[runsFrom(runs, key)];
			if (run !== undefined) take(run.start <= key ? run.end : run.start);
		}
		const unplaced = this.unplaced[this.#unplacedFrom(key)];
		if (unplaced !== undefined) take(unplaced[0]);
		return cut;
	}

	// The index of the first unplaced range that may cover `key`.
	#unplacedFrom(key: bigint): number {
		let lo = 0;
		let hi = this.unplaced.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (this.unplaced[mid][0] <= key) lo = mid + 1;
			else hi = mid;
		}
		return lo;
	}
}

/** Spans by key, keyed by the time each waits on or looks up, lowest first. */
type Timed = { time: bigint; keys: Set<bigint> };

const compareTimes = (a: bigint, b: bigint): number => (a < b ? -1 : a > b ? 1 : 0);

/**
 * {@link Timed} entries ordered by time, so the times in a run are found without a walk, and a
 * span joins or leaves its time without shifting every other.
 */
class ByTime {
	#entries = new Sorted<bigint, Timed>((entry) => entry.time, compareTimes);

	get size(): number {
		return this.#entries.size;
	}

	/** Every entry, lowest first. */
	*all(): Generator<Timed> {
		const first = this.#entries.first();
		if (first) yield* this.#entries.from(first.time);
	}

	/** Every entry whose time is in `[start, end)`, lowest first. */
	*in(start: bigint, end: bigint): Generator<Timed> {
		for (const entry of this.#entries.from(start)) {
			if (entry.time >= end) return;
			yield entry;
		}
	}

	/** Add the span keyed `key` under `time`. */
	add(time: bigint, key: bigint): void {
		const entry = this.#entries.ceil(time);
		if (entry?.time === time) entry.keys.add(key);
		else this.#entries.insert({ time, keys: new Set([key]) });
	}

	/** Take the span keyed `key` out from under `time`, if it is there. */
	remove(time: bigint, key: bigint): void {
		const entry = this.#entries.ceil(time);
		if (entry?.time !== time || !entry.keys.delete(key)) return;
		if (entry.keys.size === 0) this.#entries.delete(time);
	}

	/** Put back an entry taken out, whose time no entry holds. */
	put(entry: Timed): void {
		this.#entries.insert(entry);
	}

	/** Take out the spans under `time`, if any. */
	take(time: bigint): Set<bigint> | undefined {
		const entry = this.#entries.ceil(time);
		if (entry?.time !== time) return undefined;
		this.#entries.delete(time);
		return entry.keys;
	}

	/** Take out every entry whose time is in `[start, end)`, lowest first. */
	takeIn(start: bigint, end: bigint): Timed[] {
		const taken: Timed[] = [];
		for (const entry of this.#entries.from(start)) {
			if (end < UNBOUNDED && entry.time >= end) break;
			taken.push(entry);
		}
		for (const entry of taken) this.#entries.delete(entry.time);
		return taken;
	}

	/** Take out every entry, lowest first. */
	takeAll(): Timed[] {
		const taken = [...this.all()];
		this.#entries = new Sorted<bigint, Timed>((entry) => entry.time, compareTimes);
		return taken;
	}
}

// Look up the start of `span`, not yet counted. A live join names no group meanwhile, as one waiting on
// a group doesn't. Mirrors the Rust `Span::look_up`.
function lookUp(span: Span, lookup: Lookup, live: boolean): void {
	if (live) {
		span.start = 0n;
		span.floored = false;
	}
	span.resolution = { kind: "looking", lookup, live };
}

// Move `span`, a live join looking up `time` that the groups held placed in the pause past a whole
// group, to the time once nothing can start in between: its budget already gave that group up. Until
// then it reads what lands in between, naming no group and asking no miss there. Mirrors the Rust
// `Span::pass_pause`.
function passPause(span: Span, time: bigint, holdings: Holdings): void {
	if (!span.floored || span.resolution.kind !== "placed" || span.start >= time) return;
	// No group held starts at a whole one's End, or it would hold the time itself.
	if (holdings.nextStart(span.start) === span.start) return;
	if (holdings.gone?.(span.start, time + 1n)) span.start = time;
	else span.floored = false;
}

// Where a live join looking up `time` starts, the group before it having ended whole at `end`: at the
// time, or at a group the feed brought since the answer that may contain it.
function pastPause(time: bigint, end: bigint, budget: number, holdings: Holdings): bigint {
	const containing = holdings.containing(time, budget);
	if (typeof containing !== "object" || containing.at <= end) return time;
	return holdings.nextStart(containing.at) === containing.at ? containing.at : time;
}

/**
 * The answer of the group at `key`, the last to start by the time, a range from which starts at
 * `start`: there, or at its End. Mirrors the Rust `Found::from_start`.
 */
export function foundFrom(key: bigint, start: bigint): Found {
	return start > key ? { kind: "ended", end: start } : { kind: "group", group: key };
}

// What `span` reads, and the part of it a miss may ask for, each undefined for none.
function spanReads(span: Span): [Run | undefined, Run | undefined] {
	// A span still looking up its time start reads nothing until it knows which group that is.
	if (span.resolution.kind === "looking" && !span.resolution.live) return [undefined, undefined];
	// A span waiting on its time start reads from that time meanwhile, and may ask a miss there, as
	// one reaching back past every group held does: whichever group contains it starts at or before
	// it, so every group from there on is in range.
	if (span.resolution.kind === "waiting" || span.resolution.kind === "gaveUp") {
		const at = span.at ?? 0n;
		if (at >= span.end) return [undefined, undefined];
		return [
			{ start: at, end: span.end },
			{ start: at, end: span.end },
		];
	}
	if (span.start >= span.end) return [undefined, undefined];
	// A time start before every group held reaches back to the group containing it, which is unknown
	// here, so it asks no miss below its time: every key from there on is in range, the key at the
	// time itself being the containing group if it exists.
	const reach = !span.floored && span.at !== undefined ? span.at : span.start;
	return [{ start: span.start, end: span.end }, reach < span.end ? { start: reach, end: span.end } : undefined];
}

// The groups `span`'s budget reaches: those it reads, or while it looks its start up, every group
// the answer may start it at through its end: any from the floor asked, or the group held just below
// it, which a lookup finding none from the floor places it at. Judged under a narrower range's budget
// meanwhile, one of them could be given up as stale before the answer places it. A live join reads
// down to 0 meanwhile, under no wider budget than its own. Mirrors the Rust `Span::budgeted`.
function spanLayer(span: Span): Run | undefined {
	if (span.resolution.kind !== "looking" || span.resolution.live) return span.reads;
	const { floor } = span.resolution.lookup;
	const first = floor > 0n ? floor - 1n : 0n;
	return first < span.end ? { start: first, end: span.end } : undefined;
}

// The times outside sorted, disjoint `runs`, as runs lowest first.
function outside(runs: readonly Run[]): Run[] {
	const gaps: Run[] = [];
	let from = 0n;
	for (const run of runs) {
		if (run.end <= run.start) continue;
		if (run.start > from) gaps.push({ start: from, end: run.start });
		from = max(from, run.end);
	}
	if (from < UNBOUNDED) gaps.push({ start: from, end: UNBOUNDED });
	return gaps;
}

// `runs` merged into sorted, disjoint runs, the empty ones dropped.
function merge(runs: Run[]): Run[] {
	const merged: Run[] = [];
	for (const run of runs.filter((run) => run.end > run.start).sort((a, b) => order(a.start, b.start))) {
		const last = merged.at(-1);
		if (last && run.start <= last.end) last.end = max(last.end, run.end);
		else merged.push({ ...run });
	}
	return merged;
}

/**
 * Where a range starts: the first group, and whether it names that group rather than reaching back
 * to the oldest one. `"pending"` waits on a latest group, reading everything meanwhile, `"waiting"`
 * is a time start the groups held can't place yet, and `"reaching"` a live join waiting on an
 * upstream, reading nothing meanwhile. Mirrors the Rust `Placed`.
 */
type Placed = { group: bigint; floored: boolean } | "waiting" | "pending" | "reaching";

/**
 * Where the live join `range` starts: at the latest group when that alone is within its max, and
 * otherwise as far back as the track reaches, the max giving up the groups it expires. Mirrors the
 * Rust `live`.
 */
function live(range: Range, latest: bigint | undefined, holdings: Holdings): Placed {
	// A hop whose copies place the join waits on them, as one with no group yet does.
	if (holdings.defers?.()) return "pending";
	// A pre-lite-07 bounded feed may have left the retained latest group behind the live edge.
	// Keep this join pending until the open feed widens, rather than resolving it to the oldest held group.
	if (holdings.awaitsBounded?.(range.end)) return "pending";
	// Placed already, where a copy resolved it: one left with no start reached back.
	if (!holdings.resolves()) return { group: 0n, floored: false };
	const budget = rangeBudget(range);
	// The latest group holds the live edge. A join made before any group starts at the first, which was
	// the latest when it was placed.
	const reach: Reach =
		budget === 0 ? { held: latest ?? "oldest" } : (holdings.reach?.(range.end) ?? { held: "oldest" });
	if (typeof reach === "object" && reach.upstream !== undefined) return { group: reach.upstream, floored: true };
	// Nothing says yet which group the rest are judged against, unless every one is wanted.
	if (budget < NO_MAX_DELAY && holdings.awaitsLatest?.(range.end)) return "reaching";
	if (reach === "unknown") return "reaching";
	if (latest === undefined) {
		// An ended copy without a group asks its upstream for the final one: none is coming.
		return holdings.awaitsLatest?.(range.end) ? "reaching" : "pending";
	}
	return reach.held === "oldest" ? { group: 0n, floored: false } : { group: reach.held, floored: true };
}

/**
 * The first group a range starting from time `at` starts at, undefined for the oldest group.
 * Mirrors the Rust `start`.
 */
function startOf(at: bigint | undefined, latest: bigint | undefined, budget: number, holdings: Holdings): Placed {
	// Nothing sits below group 0, so the oldest start needs no latest group.
	if (at === undefined) return { group: 0n, floored: false };
	// No group starts before 0, so time 0 names group 0 whatever is held.
	if (at === 0n) return { group: 0n, floored: true };
	const containing = holdings.containing(at, budget);
	if (typeof containing === "object") return { group: containing.at, floored: true };
	// The group holding it is older than any held, so reach back to the oldest.
	if (containing === "before") return { group: 0n, floored: false };
	// Before any group, which a hop that holds none (such as a reader following route copies)
	// leaves to the copies to resolve.
	if (latest === undefined && !holdings.resolves()) return "pending";
	// Nothing can arrive any more, so nothing held reaches past it.
	if (holdings.complete()) return { group: 0n, floored: false };
	// The groups held can't place it, so wait for one that can rather than guess from the latest:
	// a copy can see the live edge before the groups its publisher resolved the time to.
	return "waiting";
}

/**
 * The oldest key a fill of the group containing time start `at`, resolved to `start`, asks from,
 * when the groups held can't tell which group contains it and a handler may: it is before every
 * group held, or a group the cache evicted may start after `start`, the newest held at or before
 * it, and still at or before `at`. Starts the producer skipped hold none. Mirrors the Rust
 * `unresolved`.
 */
function unresolved(
	at: bigint,
	start: bigint,
	floored: boolean,
	live: boolean,
	holdings: Holdings,
): bigint | undefined {
	if (!holdings.looksUp?.()) return undefined;
	if (!floored && live && holdings.gone?.(0n, at + 1n)) return undefined;
	if (!floored) return holdings.nextStart(0n) === undefined ? undefined : 0n;
	// Past a group held at the start, or one starting at the time, which contains it whatever its End.
	// A start below the time no group holds is a whole group's End, where a group the cache let go may
	// start and end before the time, so the search takes it in. Mirrors the Rust `unresolved`.
	const next = holdings.nextStart(start) === start || start >= at ? start + 1n : start;
	const after = holdings.nextStart(next);
	if (after === undefined) return undefined;
	const gap = min(after, at + 1n);
	const empty = live ? holdings.gone?.(next, gap) : holdings.neverProduced?.(next, gap);
	return empty || next >= gap ? undefined : next;
}
