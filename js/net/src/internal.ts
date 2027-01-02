/**
 * Package-internal constructor hooks. Classes keep their constructors private so consumers
 * can't mint detached handles; sibling modules create identities through these hooks instead.
 * Not exported from the package entrypoint.
 *
 * @module
 */
import { type Clock, Duration, type Instant } from "@moq/clock";
import type { Dispose, GetPromise, Getter } from "@moq/signals";
import type { Audience } from "./bandwidth.ts";
import type { Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import type { Charge, Edges, Pool, Shed } from "./cache.ts";
import type * as datagram from "./datagram.ts";
import type { Delivered } from "./delivered.ts";
import type { Edit, Prefs, Subscriptions } from "./demand.ts";
import { NotFound, StreamCode, StreamError, toStreamCode } from "./error.ts";
import type { Flying, Requests } from "./fill.ts";
import type { Consumer as FrameConsumer } from "./frame.ts";
import type { Frame, Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { isAnonymous, type WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import type { MessageLocation } from "./ietf/parameters.ts";
import type { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import type { Timescale, Timestamp } from "./time.ts";
import type {
	Consumer,
	Demand,
	Groups,
	Info,
	InfoInit,
	Live,
	Position,
	Producer,
	Range,
	Request,
	Subscriber,
	Subscription,
	WireRecord,
} from "./track.ts";
import { max, min } from "./util/key.ts";
import type { Budget, Holdings, Resolved, Window } from "./window.ts";
import type { Advertised, Advertisements, FetchState } from "./wire.ts";

/** A null {@link Live.max}, one millisecond beyond every safe finite budget. */
export const NO_MAX_DELAY = 2 ** 53;

/** A datagram as a consumer dequeues it. */
export interface DatagramEntry {
	datagram: datagram.Datagram;
	/** The key a legacy hop delivered it under, if one did. */
	wire?: bigint;
	/** When it was written, on `clock`, the one its track captured. */
	written: Instant;
	clock: Clock;
}

/** The read side of a datagram consumer whose source a front replaces; see `datagram_front.ts`. */
export interface DatagramRoute {
	/** `undefined` for an observer. */
	readonly priority: number | undefined;
	/** The track's properties once any source accepted it, else how it ended. */
	peek(): datagram.Info | Error | null | undefined;
	/** Wait for anything {@link peek} depends on to change, or `closed`. */
	answer(closed: GetPromise<Error | null>): Promise<void>;
	next(closed: GetPromise<Error | null>): Promise<DatagramEntry | undefined>;
	setPriority(value: number): void;
	/** Another reader at the same position. */
	copy(passive: boolean): DatagramRoute;
	/** Whether both read one track of one front. */
	same(other: DatagramRoute): boolean;
	close(): void;
}

/** A datagram track's properties as the stream track info a wire answers with: no groups, so no age, refresh, or compression. */
export function datagramTrackInfo(info: datagram.Info): Info {
	return {
		compression: "none",
		timescale: info.timescale,
		maxAge: null,
		priority: info.priority,
		refresh: { ratio: null, interval: null },
	};
}

/**
 * What asks a track for a new group, mirroring the Rust `track::Ask`: a reader joining at the
 * live edge (judged by the ratio), a {@link Subscriber.refresh} or a peer's Wanted Start past
 * the largest, or a reader of the newest group reaching a frame its copy shed.
 */
export type Ask = "join" | "refresh" | "shed";

/**
 * A read a released track kept for its history may answer (see `hooks.trackAnswers`): a
 * subscription, by its ranges and the groups any were placed at, a fetch of one group, or a lookup
 * of its info. Mirrors the Rust `track::Read`.
 */
export type KeptRead =
	| { kind: "subscribe"; ranges: readonly Range[]; placed?: ReadonlyMap<number, bigint> }
	| { kind: "fetch"; key: bigint }
	| { kind: "info" };

/**
 * `value` rounded up to a whole millisecond, as the wire carries it: callers derive one from
 * measurements (a jitter estimate scaled off RTT), and a budget shortened by rounding skips a group
 * the subscriber still wants. Refused past the safe integer range, naming `field`.
 */
export function wireMillis(field: string, value: Duration): Duration {
	const millis = Math.ceil(value.asMillis());
	if (!Number.isSafeInteger(millis)) {
		throw new RangeError(`${field} exceeds the safe integer millisecond range: ${value}`);
	}
	return Duration.millis(millis);
}

/** Normalize public group bounds into an inclusive start and exclusive end. */
export function groupBounds(groups: Groups = {}): { start: bigint; end?: bigint } {
	const bound = (value: Groups["start"] | undefined, start: boolean): bigint | undefined => {
		if (value === undefined) return undefined;
		if ((value.included === undefined) === (value.excluded === undefined)) {
			throw new Error("a group bound must be either included or excluded");
		}
		const key = value.included ?? value.excluded;
		if (typeof key !== "bigint" || key < 0n) {
			throw new Error("a group bound must be a non-negative bigint");
		}
		return key + ((start ? value.excluded !== undefined : value.included !== undefined) ? 1n : 0n);
	};
	return { start: bound(groups.start, true) ?? 0n, end: bound(groups.end, false) };
}

/**
 * Whether a segment of `path` below `prefix` starts with `.`, which hides it from announce
 * discovery unless the request opts in. A path at or above the prefix never hides.
 */
export function hiddenBelow(prefix: Path.Valid, path: Path.Valid): boolean {
	const below = Path.stripPrefix(prefix, path);
	return below !== null && Path.parts(below).some((part) => part.startsWith("."));
}

/**
 * Those of the `candidates` that serve the absolute path `at`, at or beneath where they are filed:
 * one whose handle is limited to exact paths serves only those.
 */
export function claiming<T extends Advertised>(candidates: readonly T[], at: Path.Valid): readonly T[] {
	if (candidates.every(({ only }) => only?.admits(at) ?? true)) return candidates;
	return candidates.filter(({ only }) => only?.admits(at) ?? true);
}

/**
 * Where each carried route lands under the requested prefix: its suffix beneath the
 * prefix, or the empty suffix for a route above it, where the most specific such route
 * wins the way a request through the prefix would resolve. Only a candidate `shows` admits
 * at the path it lands on competes.
 */
export function presented(
	prefix: Path.Valid,
	table: Advertisements,
	carries: (covered: Path.Valid) => boolean,
	options: {
		// The absolute path the table's paths hang from, so claims rank as a request resolves.
		root?: Path.Valid;
		// Lite-07: a route above the prefix keeps how many segments broader than the prefix it is.
		keepAbove?: boolean;
		shows?: (candidate: Advertised, at: Path.Valid) => boolean;
	} = {},
): Map<Path.Valid, Advertised> {
	const { root = Path.empty(), keepAbove = false, shows = () => true } = options;
	const out = new Map<Path.Valid, Advertised>();
	// Hashed on the absolute path requested, as a request for it resolves. A prefix that is
	// valid alone but too deep under the root can name no broadcast, so nothing lands on it.
	// Nor on one a 0.22 relay refuses (see `Path.check`), which no request may name.
	const at = Path.tryJoin(root, prefix);
	if (at === undefined || Path.check(at) !== undefined) return out;
	// Every claim covering the prefix, as a request through the prefix resolves: the most specific
	// tier, ranked across the prefixes its claims are filed at, each by its absolute filing.
	const covering: Filed<Advertised>[] = [];
	for (const [covered, candidates] of table) {
		if (!carries(covered)) continue;
		if (Path.hasPrefix(covered, prefix)) {
			const depth = Path.parts(covered).length;
			claiming(candidates, at).forEach((candidate, order) => {
				if (!shows(candidate, prefix)) return;
				// Hold the empty suffix's place in the order the table lists its first claim.
				if (covering.length === 0) out.set(Path.empty(), candidate);
				covering.push({
					prefix: candidate.filed ?? Path.join(root, covered),
					depth,
					order: candidate.order ?? order,
					arrival: arrival(candidate.ref),
					candidate,
					route: candidate.route,
				});
			});
			continue;
		}
		const suffix = Path.stripPrefix(prefix, covered);
		const best = suffix !== null ? firstEligible(candidates, (candidate) => shows(candidate, covered)) : undefined;
		if (suffix !== null && best) out.set(suffix, best);
	}
	// A broadcast published above the requested path serves only its own, so a tier-mate that
	// serves the path ranks ahead of it.
	const best = bestOfTier(at, covering, { serves: (entry) => !entry.candidate.exact || entry.prefix === at });
	if (best) {
		const snap = best.candidate;
		const above = BigInt(Path.parts(prefix).length - best.depth);
		out.set(
			Path.empty(),
			keepAbove && above > 0n
				? { ...snap, route: { ...snap.route, above: (snap.route.above ?? 0n) + above } }
				: snap,
		);
	}
	return out;
}

/**
 * A candidate filed at `prefix`, `depth` segments deep, `order`th in its prefix's preference, and
 * {@link arrival} `arrival`th.
 */
export interface Filed<T> {
	readonly prefix: Path.Valid;
	readonly depth: number;
	readonly order: number;
	readonly arrival: number;
	readonly candidate: T;
	readonly route: WireRoute;
}

// When each advertisement's ref was first received, across every filing.
const receipts = new WeakMap<object, number>();
let nextReceipt = 0;

/** Records `ref` as received now, as each announce of a claim is: it ranks as the newest. */
export function receive(ref: object): void {
	receipts.set(ref, nextReceipt++);
}

/**
 * The order `ref` was last {@link receive}d in, stamped now if it never was: a later one is
 * larger, so a full tie across filings goes to the most recently received claim, as Rust's newest
 * route entry. An update keeps its ref's place.
 */
export function arrival(ref: object): number {
	let order = receipts.get(ref);
	if (order === undefined) {
		order = nextReceipt++;
		receipts.set(ref, order);
	}
	return order;
}

/**
 * The best of the most specific claims among `filed`, which all cover `path`: a claim shown above
 * its own prefix counts for the shallower prefix it is really at, and claims of one prefix rank
 * against each other wherever each is filed. Only an identity's highest epoch among them is eligible.
 * One that `serves` `path` ranks ahead, then
 * {@link compareTier}, then {@link compareTie}. Mirrors `RouteTable::best_route` in rs/moq-net,
 * and with `serves`, `RouteTable::best_at_root`.
 */
export function bestOfTier<T>(
	path: Path.Valid,
	filed: readonly Filed<T>[],
	options: {
		serves?: (entry: Filed<T>) => boolean;
	} = {},
): Filed<T> | undefined {
	const { serves = () => true } = options;
	const specificity = (entry: Filed<T>) => entry.depth - Number(entry.route.above ?? 0n);
	// A loop, not a spread: a table may hold more candidates than a call takes arguments.
	let most = Number.NEGATIVE_INFINITY;
	for (const entry of filed) most = Math.max(most, specificity(entry));
	const tier = filed.filter((entry) => specificity(entry) === most);
	// One claim prefix: an identity's epochs compare across the whole tier.
	const epochs = new Epochs(
		tier.map((entry) => entry.route),
		() => 0n,
	);
	let best: Filed<T> | undefined;
	for (const entry of tier) {
		if (epochs.supersedes(entry.route)) continue;
		if (best === undefined) {
			best = entry;
			continue;
		}
		const serving = Number(serves(best)) - Number(serves(entry));
		if ((serving || compareTier(path, entry, best) || compareTie(path, entry, best)) < 0) best = entry;
	}
	return best;
}

/**
 * How a full tie between two claims of one tier resolving `path` breaks: to the newest, by each
 * prefix's own order and across prefixes the most recently {@link arrival}, as Rust's final
 * `Reverse(entry.id)`, so a publisher that restarts under a new identity takes over at once. Filed
 * beneath `path` where neither is a lite-07 claim, it goes to the oldest instead, as Rust's
 * `RouteEntry::since`: switching there would restart the route at every relay downstream that
 * ranks it alike. Rust also renews `since` when a re-price changes the rank; this origin forwards
 * no route it received, so a route that dips and recovers here restarts only its own readers.
 * Then the deeper filing.
 */
export function compareTie(
	path: Path.Valid,
	a: Pick<Filed<unknown>, "prefix" | "depth" | "order" | "arrival" | "route">,
	b: Pick<Filed<unknown>, "prefix" | "depth" | "order" | "arrival" | "route">,
): number {
	const newest = a.prefix === b.prefix ? a.order - b.order : b.arrival - a.arrival;
	const holds = a.prefix !== path && b.prefix !== path && !a.route.claimed && !b.route.claimed;
	return (holds ? -newest : newest) || b.depth - a.depth;
}

/**
 * The first of `candidates`, most preferred first, that `admits` and that no other admitted
 * candidate supersedes. Supersession is decided among what the reader may see, so a higher epoch
 * it cannot see never hides a route it can.
 */
export function firstEligible<T extends { readonly route: WireRoute }>(
	candidates: readonly T[],
	admits: (candidate: T) => boolean = () => true,
): T | undefined {
	const admitted = candidates.filter(admits);
	const epochs = new Epochs(admitted.map((candidate) => candidate.route));
	return admitted.find((candidate) => !epochs.supersedes(candidate.route));
}

/**
 * What of `path`'s subtree every one of `scopes` serves: undefined when all of it, and otherwise
 * the prefixes beneath `path` that all of them share, possibly none. Asked about a path rather
 * than a {@link Path.Prefix}, so a path no prefix can spell still gets an answer.
 */
export function within(path: Path.Valid, scopes: Iterable<Path.Prefixes | undefined>): Path.Prefixes | undefined {
	let out: Path.Prefixes | undefined;
	for (const scope of scopes) {
		if (!scope || scope.matches(path)) continue;
		const beneath = new Path.Prefixes(
			scope.toArray().filter((member) => Path.hasPrefix(path, member.text as Path.Valid)),
		);
		out = out ? out.intersect(beneath) : beneath;
	}
	return out;
}

/** A half-open run of group keys, `[start, end)`. */
/**
 * What a fold of a reader's handed-out record judges by: the reader's budget, and the groups its
 * ranges hold, undefined while a range is still being placed. A gap no range holds was never
 * judged, so a range added later owes it again (see `Delivered.foldBelow`). Mirrors the Rust
 * `track::FoldTerms`.
 */
export interface FoldTerms {
	budget: Budget;
	ranges: Window | undefined;
}

export interface Run {
	start: bigint;
	end: bigint;
}

/** Add `[start, end)` to sorted, disjoint, non-adjacent `runs`, merging every run it touches. */
export function insertRun(runs: Run[], start: bigint, end: bigint): void {
	if (start >= end) return;
	// Merging a run it touches, so the first that ends at or past `start`.
	const first = runsFrom(runs, start - 1n);
	let last = first;
	while (last < runs.length && runs[last].start <= end) last++;
	const merged =
		first === last ? { start, end } : { start: min(start, runs[first].start), end: max(end, runs[last - 1].end) };
	runs.splice(first, last - first, merged);
}

/** The sorted, disjoint `runs` with `[start, end)` taken out, each part keeping its run's fields. */
export function removeRun<R extends Run>(runs: readonly R[], start: bigint, end: bigint): R[] {
	return runs.flatMap((run) =>
		[
			{ ...run, start: run.start, end: min(run.end, start) },
			{ ...run, start: max(run.start, end), end: run.end },
		].filter((part) => part.start < part.end),
	);
}

/** Take `[start, end)` out of sorted, disjoint `runs` in place, each part keeping its run's fields. */
export function cutRun<R extends Run>(runs: R[], start: bigint, end: bigint): void {
	if (start >= end) return;
	const from = runsFrom(runs, start);
	let to = from;
	while (to < runs.length && runs[to].start < end) to++;
	if (from === to) return;
	const parts: R[] = [];
	if (runs[from].start < start) parts.push({ ...runs[from], end: start });
	if (runs[to - 1].end > end) parts.push({ ...runs[to - 1], start: end });
	runs.splice(from, to - from, ...parts);
}

/**
 * Why a group key will not be delivered. Mirrors the Rust `track::Hole`.
 *
 * - `skip`: never produced, as the publisher declared: permanent, and it ends no reader.
 * - `drop`: absent, not found: not permanent, so a later fill or failover may still find it.
 * - `old`: judged stale under `maxAge`, so only a reader no wider settles on it.
 *
 * A track stores no other reason: a group's own failure is the copy's, never the track's.
 */
export interface Hole {
	/** Which verdict it is. */
	reason: "skip" | "drop" | "old";
	/**
	 * For `old`: the budget in milliseconds the staleness verdict was judged under. Only a widening
	 * past it reverses the verdict. Undefined for an `old` a publisher reached without a budget of
	 * its own, such as a group that landed below where its reader had read, which the publisher
	 * names under the narrowest budget its live ranges ask.
	 */
	maxAge?: number;
	/**
	 * For `old`: the exclusive group end the upstream subscription judged the verdict within,
	 * undefined when it followed the live edge or its end is not known to be the one it judged under.
	 * A reader capped at the same end reads the groups the verdict rests on, so it settles on it.
	 */
	cap?: bigint;
}

/** A key never produced; see {@link Hole}. */
export function skipHole(): Hole {
	return { reason: "skip" };
}

/** A key not found, which a later fill or failover may still find; see {@link Hole}. */
export function dropHole(): Hole {
	return { reason: "drop" };
}

/** A group judged stale under `budget` milliseconds, within the exclusive group end `cap` when it has one. */
export function staleHole(budget: number, cap?: bigint): Hole {
	return { reason: "old", maxAge: budget, cap };
}

/**
 * The verdict a reader's own refusal or failure with `error` reaches: `old` for a superseded
 * group, `skip` for one never produced, else not found. Mirrors the Rust `Hole::missed`.
 */
export function holeOf(error: Error): Hole {
	switch (toStreamCode(error)) {
		case StreamCode.Old:
			return { reason: "old" };
		case StreamCode.Skip:
			return skipHole();
		default:
			return dropHole();
	}
}

/** An untyped drop ended an arriving group. Bare readers see OLD, routed readers can fill. */
export class LegacyDrop extends StreamError {
	constructor() {
		super(StreamCode.Old);
	}
}

/** The error a reader waiting on a key given up as `hole` ends with: a key never produced is simply not found. */
export function holeError(hole: Hole): Error {
	switch (hole.reason) {
		case "skip":
			return new StreamError(StreamCode.Skip, { message: "group was skipped" });
		case "drop":
			return new NotFound("group");
		case "old":
			return new StreamError(StreamCode.Old, { message: "group is past the budget" });
	}
}

/**
 * The groups a reader reads, which its memoized walks hold for, and the local exclusive end it is
 * judged below; undefined before its ranges resolve.
 */
export type Coverage = { runs: readonly Run[]; cap?: bigint } | undefined;

/**
 * Whether `run` settles a reader judging under `budget` with `coverage`. Any run but a received
 * stale one does. A stale verdict holds for a reader no wider than the budget it was judged under,
 * whatever its ranges: it is judged against every group above, as the upstream judged it, and any
 * group landing since only ages it further. A capped reader has yet to see the groups past its cap,
 * so it settles only on a verdict judged within that very cap (`run.cap`), and one whose ranges are
 * not placed yet settles on none. A reader whose budget varies by group is held to its widest over
 * the run; see {@link settled} for the parts that settle on their own.
 * Mirrors the Rust `settles`.
 */
export function settles(run: Run & Hole, budget: Budget, coverage: Coverage): boolean {
	if (run.maxAge === undefined) return true;
	if (budget.maxIn(run.start, run.end) > run.maxAge) return false;
	return coverage !== undefined && (coverage.cap === undefined || run.cap === coverage.cap);
}

/**
 * The parts of `run` that settle the reader, lowest first: `run` whole, or cut where its budget
 * changes, so history beside a live join never has the join ask again for what expired under it.
 * Everything folding, adopting, or asking past a drop cuts it here, so no part one of them takes as
 * settled goes unreported by another; see {@link settles}. Mirrors the Rust `settled`.
 */
export function settled<T extends Run & Hole>(run: T, budget: Budget, coverage: Coverage): T[] {
	if (run.maxAge === undefined) return [run];
	return budget
		.runs(run.start, run.end)
		.map(([part]) => ({ ...run, ...part }))
		.filter((part) => settles(part, budget, coverage));
}

/**
 * The first part of `run`, which settles a reader asking `asked`, that goes by one name, so named. A
 * stale verdict past the track's max age `bound` settles a reader wider than the budget it was judged
 * under, perhaps another reader's, so it is named by what this one asked. Any other keeps its name,
 * since nothing proves the group gone for a wider reader. Mirrors the Rust `named_settled`.
 */
export function namedSettled<T extends Run & Hole>(run: T, asked: Budget, bound: number | undefined): T {
	const judged = run.maxAge;
	if (judged === undefined || bound === undefined || judged < bound) return run;
	const [budget, cut] = asked.stretch(run.start);
	const maxAge = Math.max(judged, budget);
	for (let at = cut; at !== undefined && at < run.end; ) {
		const [wider, next] = asked.stretch(at);
		if (Math.max(judged, wider) !== maxAge) return { ...run, end: at, maxAge };
		at = next;
	}
	return { ...run, maxAge };
}

/** A run of keys given up, with why. */
export interface DropRun extends Run, Hole {
	/** Copied into a cursor from the track's runs, which it folds in afresh on each change. */
	received?: boolean;
	/** The reader's own fill refused it: a verdict for it whatever it reads, until it widens. */
	own?: boolean;
	/** The fill's original error, which its fetch caller reads. */
	refusal?: Error;
}

/** A group a subscriber holds unread, and whether it is whole from the frame asked. */
export interface Held {
	key: bigint;
	servable: boolean;
}

/** What a publisher knows of where its delivery can start; see `hooks.deliveryStart`. */
export interface Opening {
	/** The first group going out. */
	first: bigint;
	/** Where the source's feed starts, if it names one. */
	source: bigint | undefined;
	/** The runs given up before delivery started, which it can't start in. */
	givenUp: { at(key: bigint): Run | undefined };
}

/** Whether two runs say the same thing, so they may merge. */
export function sameHole(a: DropRun, b: DropRun): boolean {
	return (
		a.reason === b.reason &&
		a.maxAge === b.maxAge &&
		a.cap === b.cap &&
		a.refusal === b.refusal &&
		!a.received === !b.received &&
		!a.own === !b.own
	);
}

/**
 * Sorted, disjoint `drops` with `[start, end)` given up as `hole` says, which replaces whatever
 * it overlaps. Neighbours given up alike merge, so a wide DROP stays one run and a peer naming
 * one key per DROP cannot grow the runs.
 */
export function insertDrop(
	drops: readonly DropRun[],
	start: bigint,
	end: bigint,
	hole: Omit<DropRun, keyof Run>,
): DropRun[] {
	if (start >= end) return [...drops];
	const next = removeRun(drops, start, end);
	let at = 0;
	while (at < next.length && next[at].start < start) at++;
	next.splice(at, 0, {
		start,
		end,
		reason: hole.reason,
		maxAge: hole.maxAge,
		cap: hole.cap,
		received: hole.received,
		own: hole.own,
		refusal: hole.refusal,
	});
	const merged: DropRun[] = [];
	for (const run of next) {
		const last = merged[merged.length - 1];
		if (last && last.end === run.start && sameHole(last, run)) last.end = run.end;
		else merged.push({ ...run });
	}
	return merged;
}

/**
 * The parts of sorted, disjoint `runs` that sorted, disjoint `cut` leaves, each keeping its run's
 * fields, as {@link removeRun} of each cut would, in one pass.
 */
export function subtractRuns<R extends Run>(runs: readonly R[], cut: readonly Run[]): R[] {
	const kept: R[] = [];
	let first = 0;
	for (const run of runs) {
		while (first < cut.length && cut[first].end <= run.start) first++;
		let from = run.start;
		for (let i = first; i < cut.length && cut[i].start < run.end; i++) {
			if (cut[i].start > from) kept.push({ ...run, start: from, end: cut[i].start });
			from = max(from, cut[i].end);
		}
		if (from < run.end) kept.push({ ...run, start: from, end: run.end });
	}
	return kept;
}

/** Every key in any of `lists` as sorted, disjoint, non-adjacent runs, in one pass over sorted lists. */
export function mergeRuns(...lists: (readonly Run[])[]): Run[] {
	const merged: Run[] = [];
	for (const { start, end } of lists.flat().sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0))) {
		if (start >= end) continue;
		const last = merged[merged.length - 1];
		if (last && start <= last.end) last.end = max(last.end, end);
		else merged.push({ start, end });
	}
	return merged;
}

/**
 * `drops` with each of the sorted, disjoint `runs` inserted as {@link insertDrop} inserts it, in
 * one pass: folding in a span of many runs costs the runs, not their square.
 */
export function insertDrops(drops: readonly DropRun[], runs: readonly DropRun[]): DropRun[] {
	if (runs.length === 0) return [...drops];
	const next = subtractRuns(drops, runs);
	// Appended one by one: a peer controls how many runs there are, past any argument limit.
	for (const run of runs) next.push(run);
	next.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
	const merged: DropRun[] = [];
	for (const run of next) {
		const last = merged[merged.length - 1];
		if (last && last.end === run.start && sameHole(last, run)) last.end = run.end;
		else merged.push({ ...run });
	}
	return merged;
}

/** The run of `drops` giving `key` up, if any. */
export function dropAt(drops: readonly DropRun[], key: bigint): DropRun | undefined {
	return drops.find((run) => run.start <= key && key < run.end);
}

/** The index of the first of sorted, disjoint `runs` ending past `key`. */
export function runsFrom(runs: readonly Run[], key: bigint): number {
	let lo = 0;
	let hi = runs.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (runs[mid].end <= key) lo = mid + 1;
		else hi = mid;
	}
	return lo;
}

/** The parts of `[start, end)` that sorted, disjoint `runs` do not cover, in order. */
export function runGaps(runs: readonly Run[], start: bigint, end: bigint): Run[] {
	const gaps: Run[] = [];
	let next = start;
	for (let i = runsFrom(runs, start); i < runs.length; i++) {
		const run = runs[i];
		if (next >= end) break;
		if (run.start > next) gaps.push({ start: next, end: min(run.start, end) });
		next = max(next, run.end);
	}
	if (next < end) gaps.push({ start: next, end });
	return gaps;
}

/**
 * What a group read reports as a `drop` before the group: nothing, everything its cursor gives up,
 * or `"budget"`, only what its budget skips, still handing out a failed group so a front's read
 * continues it through its recovery, as a front reads its serving copy.
 */
export type Dispositions = boolean | "budget";

/**
 * What a non-blocking group read found, which is everything the caller needs to decide what
 * to do next: no second look at the track's closed state, and no ordering rule to get wrong.
 */
export type Recv =
	/** A group to serve. It has already left the buffer, so dropping this is dropping the group. */
	| { kind: "group"; group: GroupConsumer }
	/**
	 * Keys `[start, end)` this cursor gave up without serving, and why. `failed` when the copy of
	 * the group this cursor held failed: the copy's word, which another route or fill may still
	 * answer, not a verdict the track recorded.
	 */
	| ({ kind: "drop"; start: bigint; end: bigint; failed?: boolean; refusal?: Error } & Hole)
	/** Nothing readable, but the track is live and may produce more. */
	| { kind: "idle" }
	/** The producer finished, yet groups above the cap are still held: raising it releases them. */
	| { kind: "boundary" }
	/** The producer finished and the buffer is drained. Nothing can follow. */
	| { kind: "done" }
	/**
	 * The read failed: the track aborted, or, `refused`, the reader's ranges can't be served until
	 * they change, which a front's copy reports so the front does not take it for the track's end.
	 * Mirrors the Rust `track::Failure`.
	 */
	| { kind: "error"; error: Error; refused?: true };

/**
 * A track's spans as one group it holds sees them, in raw counts of the track's timescale (a key on
 * a scale-less track). Each check throws `TimestampMismatch`, or returns the commit to run once
 * every track the group joined accepted the write. Mirrors the Rust `track::Neighbors`.
 */
export interface GroupSpans {
	/** Check frame 0 at `start`: past the span below and before the start above. */
	admit: (start: bigint) => () => void;
	/** Check a frame after frame 0 at `at`: before the start above. */
	reach: (at: bigint) => () => void;
	/** Check that the group ends at `end`: at or before the start above. */
	finish: (end: bigint) => () => void;
}

/** A package-internal frame read as the group stores it. */
export interface ReadGroupFrame {
	/** The frame's index within the group. */
	index: number;
	/** The frame, holding its DEFLATE slice on a compressed read. */
	frame: Frame;
	/** The declared plain size: a stored slice's on compressed reads, and a metadata copy's on every read. */
	inflated?: number;
	/** The payload to stream instead of `frame.payload`, for a frame written in pieces. */
	chunks?: FrameConsumer;
}

/**
 * What a group moved onto another copy is judged by: its logical reader's budget and cursor cap.
 * Not the cap of the copy it moved off, which a route switch puts at its boundary.
 */
export interface Within {
	end: () => bigint | undefined;
	/** How long each group stays worth delivering, as the logical reader's own ranges set it. */
	budget: () => Budget;
	/** What can change either. */
	changed: readonly Getter<unknown>[];
}

/** Revision cursor for incremental skip reading across plain and nested front copies. */
export interface SkipsSeenState {
	revision: number;
	copies?: WeakMap<object, SkipsSeenState>;
}

/** The sources that proved a buffered run continuous on the previous read. */
export interface SkipProofs {
	revision: number;
	copies?: { count: number; seen: WeakMap<Subscriber, SkipProofs> };
}

/** Shared opt-in skip-run cursor passed from `Subscriber` into `ResumeSource.trySkipRun`. */
export interface SkipRunCursor {
	routeSeen: number;
	frontView?: string;
	copies: WeakMap<Subscriber, SkipsSeenState>;
	queued: Run[];
	queue(start: bigint, end: bigint, spanStart: bigint, spanEnd: bigint, placed: Run[]): void;
	pop(): Run | undefined;
}

/**
 * The oldest group a lite-07 upstream said it holds, answering its live ranges that reach back.
 * Mirrors the Rust `Oldest`.
 */
export interface Oldest {
	group: bigint;
	/**
	 * The last time those ranges reach, undefined while one follows the live edge. A reader past it
	 * waits for an answer of its own, which names the edge its groups are judged against.
	 */
	through?: bigint;
}

/**
 * How far the live ranges a lite-07 upstream answered bring what is published next, so the latest
 * group a copy knows of is the publisher's: one fed bounded history alone stops hearing of it. Mirrors
 * the Rust `Latest`.
 */
export interface Latest {
	/** The last time those ranges reach, undefined while one never ends. */
	through?: bigint;
}

/**
 * A reader's group cursor: an inclusive start, an exclusive end, and the local cap alone, below which
 * every group counts toward drift whatever the ranges read.
 */
export interface ReadCursor {
	start: bigint;
	end?: bigint;
	cap?: bigint;
}

/** What a resumed reader's {@link ResumeSource} sees of the subscriber it serves. */
export interface ResumeShell {
	/** Whether a containing front judged this arrival stale on another copy. */
	superseded(key: bigint): boolean;
	/** Retain a copy's stale verdict even after the copy leaves. */
	skipped(key: bigint, budget: number): void;
	/** Reopen retained exceptions before choosing the route's backfill. */
	reoffer(budget: () => Budget): boolean;
	/** The reader's own preferences, mirrored into every copy it subscribes. */
	readonly subscription: Getter<Subscription | undefined>;
	/**
	 * Whether the reader's ranges last changed by a retune alone, each live join kept where it joined
	 * under another max: each copy then retunes its own in place, and otherwise is asked whole,
	 * restated. Mirrors the Rust `Change::Edit` against `Change::All`.
	 */
	retuned(): boolean;
	/** The reader's group cursor. */
	readonly cursor: Getter<ReadCursor>;
	/** Settles once the logical track ends. */
	readonly closed: GetPromise<Error | null>;
	/** The properties the first copy committed, if any yet. */
	info(): Info | undefined;
	/** Commit the logical track's properties, once. */
	commit(info: Info): void;
	/** End the logical track: cleanly, or with `abort`. */
	close(abort?: Error): void;
	/** End the logical track with a copy's `error` as a name its source has no track of. */
	absent(error: Error): void;
}

/** A drift policy a handed-out group keeps applying; see `hooks.expireGroup`. */
export interface Expiry {
	expired: () => boolean;
	/** The budget in milliseconds the group is judged under, which a stale verdict names. */
	budget?: () => number;
	/**
	 * Whether the group aged past `budget` milliseconds, held to the publisher's max age, as
	 * {@link expired} judges its own: a range wanting it that long stops wanting it then. Arms a
	 * wakeup on {@link changed} for when it would.
	 */
	aged?: (budget: number) => boolean;
	/** What can change a verdict, whether or not it does. */
	changed: readonly Getter<unknown>[];
	/**
	 * Notifies once {@link expired} turns true, so a parked read sleeps through every change that
	 * leaves the group fresh. Judge {@link expired} before waiting on it, as with any signal.
	 * Without it, wait on {@link changed}.
	 */
	stale?: Getter<unknown>;
}

/**
 * Why a group read looks past the copy it reads, as the Rust `resume::Cause`: the copy failed,
 * stalled while a newer route serves, or closed the group short of a known end (a FIN without
 * GROUP_END) after a newer route took over or while one is being spliced in, which may hold more.
 */
export type RecoverCause = { kind: "failed"; error: Error } | { kind: "stalled" } | { kind: "closed" };

/**
 * Carries a handed-out group across its logical track's route changes. Consulted only once
 * the copy it reads fails, stalls while a newer route serves, or closes the group short after
 * one took over, so a passthrough read never touches it. The counterpart of the Rust
 * `resume::Recover`.
 */
export interface GroupRecover {
	/** Local eviction can still use the current route's flights. */
	servesCopy?(): boolean;
	/** Release the route held by this group when its consumer closes. */
	close?(): void;
	/**
	 * Whether to look past the copy being read for `cause`: it failed and that is no verdict on
	 * the group, or it stalled or closed short while a newer route serves.
	 */
	wants(cause: RecoverCause): boolean;
	/** Wakes a stalled read once the route changes. */
	readonly changed: Getter<unknown>;
	/**
	 * The most frames a copy the group may continue from, even one that failed, shows it holds, if
	 * past `at`, where another copy closed it, to a reader at `index`.
	 */
	shownPast?(at: number, index: number): number | undefined;
	/**
	 * The serving route's copy of the group, to read from frame `index` on, once the copy being
	 * read looks past itself for `cause`. Rejects once nothing can continue the group: with the
	 * error that ends it, or for a short close, why that close stands. Abandoned once `signal`
	 * aborts.
	 */
	replace(index: number, cause: RecoverCause, signal: AbortSignal): Promise<Replacement>;
}

/** A copy of a group still arriving, held for a duplicate that waits on it. */
export interface Arriving {
	/** How the copy ends. */
	readonly settled: GetPromise<Error | null>;
	/** Stop holding it, once the duplicate took the group or gave up. Idempotent. */
	release(): void;
}

/**
 * What a handed-out group's reader boards once the copy it reads shed the frame it reads next,
 * given by the track that handed it out. The counterpart of the Rust `track::board`.
 */
export interface Flights {
	/** The copies of the group a reader may ride: the track's cached copy, then each flight still read. */
	copies(): Iterable<{ group: GroupProducer; flight: boolean }>;
	/**
	 * Ask the track's handlers for a flight of the group from frame `frame`, boarding it with `board`
	 * once a handler accepts it. Undefined while no handler can serve one.
	 */
	fly(frame: number, board: (flight: GroupProducer) => void): Flying | undefined;
	/** Whether a handler is open to serve a flight now. */
	flies(): boolean;
	/** The shed stands: ask the track's publisher for a new group, where the track opts into it. */
	shed(): void;
}

/** A candidate copy of a group, committed only once the read can use it. */
export interface Replacement {
	/** Another route took over while this copy was still waiting for its frame header. */
	superseded?(): boolean;
	readonly group: GroupConsumer;
	/** The drift policy of the copy it came from. */
	readonly expiry: Expiry;
	/** The group reads this copy from now on. */
	adopt(): void;
	/** Nobody reads this copy: close it and give back what it holds. */
	discard(): void;
}

/**
 * Which groups of a track's live feed to ask whether one may still land: one the feed has not
 * accounted for, the publisher did not drop, and the feed reaches, in a gap a later arrival
 * opened less than `grace` ago or that nothing later opened, while a producer is left.
 */
export interface Land {
	/** The first group asked about. */
	start: bigint;
	/** The first group past those asked about. */
	end: bigint;
	/** Whether the feed was asked to start at `start`: otherwise only from its first arrival. */
	floor: boolean;
	/** How long a gap a later arrival opened is waited for, or until it is accounted for when none. */
	grace: Duration | undefined;
	/** When given, only a group it lacks counts. */
	delivered?: Delivered;
}

/** Where the track's own publisher starts a range. Mirrors Rust `SourceStart`. */
export type SourceStart =
	// No group starts inside a whole group's span.
	| { kind: "empty" }
	// A key the reader is told of even below the first group held.
	| { kind: "named"; at: bigint }
	// No earlier than the end of an overlapping span. A fill handler can restore from there.
	| { kind: "at"; floor: bigint; first?: bigint };

/**
 * The reads a resumed {@link Subscriber} delegates: it reads its routes' copies rather than a
 * buffer of its own. Implemented by `resume.ts`, the counterpart of the Rust `Inner::Resume`.
 */
export interface ResumeSource {
	/** Freshness bound in milliseconds the serving copy holds readers to, if any. */
	maxAgeBound(): number | undefined;
	/** The parts of `[start, end)` the serving copy still holds as a received stale run. */
	staleHeld(start: bigint, end: bigint): Run[];
	/** Clamped max-age budget for rejudging stale reports against the serving copy's bound. */
	gapBudget(): Budget;
	/** {@link gapBudget} as the reader asked it, before the bound clamps it. */
	askedBudget(): Budget;
	/** Whether the serving copy's drop queue holds any stale drop that a widening could reopen. */
	hasStaleDrops(): boolean;
	/** Bumped if a stale drop narrower than the last gap budget enters the drop queue. */
	staleDropsRev(): number;
	/** Reopen stale drops queued on the reader whose judged max age is narrower than `budget`. */
	rejudgeDrops(budget: Budget): Run[];
	/** Shared identity of the front's skip history across its subscribers. */
	readonly route: object;
	/** Observe a serving copy's abort, including delivery failures a resumable reader waits past. */
	watchError(fn: (error: Error) => void): Dispose;
	/** Ask the serving copy for a new group as `ask`, a request nobody withdraws. */
	ask(ask: Ask): void;
	/** Request a new group from the serving copy; see `Subscriber.refresh`. */
	refresh(signal?: AbortSignal): Promise<void>;
	/**
	 * The next group not in `delivered`, in arrival or sequence order, without waiting. With
	 * `dispositions`, a run no copy may still deliver is reported once as a `drop`.
	 */
	tryGroup(ordered: boolean, delivered: Delivered, dispositions: boolean, admit?: bigint): Recv;
	/**
	 * Take one drop, or all reportable drops for a synchronous drain.
	 * Below `passing`, which a key-order read is about to pass, no copy can deliver one later.
	 */
	takeDrops(delivered: Delivered, drain?: { passing?: bigint }): (Recv & { kind: "drop" })[];
	/**
	 * The next skip any copy of the track declared, one the front served before too, that `report`
	 * has yet to report, as it reports it.
	 */
	trySkip(
		report: (start: bigint, end: bigint) => (Recv & { kind: "drop" }) | undefined,
	): (Recv & { kind: "drop" }) | undefined;
	/**
	 * Read newly declared skip runs from the logical track and its active copies for
	 * `Ordered.nextSkip`, returning `"done"` once no more skips can arrive.
	 */
	trySkipRun(
		cursor: SkipRunCursor,
	): { kind: "skip"; start: bigint; end: bigint } | { kind: "idle" } | { kind: "done" };
	/** The skips added since `seen` below `below`, updating `seen`. */
	skipsSince(seen: SkipsSeenState, below: bigint): Run[];
	/** Could a previously declared skip in this span have been forgotten? */
	skipsRemoved(seen: SkipProofs, start: bigint, end: bigint): boolean;
	/**
	 * Whether the reader's bounded window has nothing left to deliver: every key of the whole window
	 * the logical reader (`delivered`) lacks is accounted for, as {@link accounts} judges. A copy
	 * that may still deliver keeps it open. Mirrors the Rust `Reader::exhausted`.
	 */
	exhausted(delivered: Delivered, ordered: boolean): boolean;
	/** Whether any copy holds a group in `[start, end)` that `delivered` lacks. Mirrors the Rust `Subscriber::has_unread_group`. */
	hasUnreadGroup(start: bigint, end: bigint | undefined, delivered: Delivered, afterExpiry?: boolean): boolean;
	/**
	 * Whether every key of `gaps`, which the logical reader (`delivered`) lacks, is accounted for:
	 * under the serving copy's resume point by the copies it replaced, and above it by the serving
	 * copy, where an `ordered` reader passes what the copy's own publisher created past. Mirrors the
	 * Rust `Reader::accounts`.
	 */
	accounts(delivered: Delivered, gaps: readonly Run[], ordered: boolean): boolean;
	/** Wake once a read may go differently; fires at most once. */
	changed(fn: () => void): Dispose;
	/** Forget the gaps in `delivered` below each group past the budget, as {@link forgetPast} does. */
	forgetPastBudget(delivered: Delivered): DropRun[];
	/**
	 * Forget the gaps in `delivered` below each group past the budget of `terms`, an outer reader's
	 * whose `delivered` this is, judged on the newest copy, but never past a group a replaced copy
	 * still feeding the reader holds unread, nor past `keep`. Mirrors the Rust `Subscriber::forget_past`.
	 */
	forgetPast(delivered: Delivered, terms: FoldTerms, keep?: bigint): DropRun[];
	/** The lowest group any copy holds unread that `delivered` lacks; see `hooks.lowestBuffered`. */
	lowestBuffered(delivered: Delivered, fresh?: boolean): bigint | undefined;
	/** The first key any copy holds past `key`; see `hooks.keyAfter`. */
	keyAfter(key: bigint): bigint | undefined;
	/** Why a copy still serving refuses the reader's ranges; see `hooks.refused`. */
	refused(): Error | undefined;
	/**
	 * Forget every copy's report of `[start, end)`, so the copy serving when the reader's ranges ask
	 * for it again reports it again. Mirrors the Rust `Reader::untell`.
	 */
	untell(start: bigint, end: bigint): void;
	/** Take back what every copy settled in `runs`; see `hooks.takeBack`. */
	takeBack(runs: readonly Run[]): void;
	/** Mark every copy, current and later, a session's; see `hooks.serves`. */
	serves(): void;
	/** Where the reader's live joins started; see `hooks.joined`. */
	joined(): bigint | undefined;
	/** Start every copy's live joins at `joined`; see `hooks.joinAt`. */
	joinAt(joined: bigint): void;
	/** Whether a copy's budget never gives up group `key`; see `hooks.keeps`. */
	keeps(key: bigint): boolean;
	/** The newest group of `[start, end)` a copy keeps that `delivered` lacks; see `hooks.newestKept`. */
	newestKept(start: bigint, end: bigint | undefined, delivered: Delivered): bigint | undefined;
	/** Have every copy read whole groups for this reader; see `hooks.wholeGroups`. */
	wholeGroups(frameOf: (key: bigint) => number | undefined): void;
	/** Mark every copy, current and later, a wire fetch or not; see `hooks.fetches`. */
	fetches(fetches: boolean): void;
	/** The newest key any copy has seen. */
	latest(): bigint | undefined;
	/** The serving copy's declared start, raised to its cursor floor, or `"pending"` until resolved. */
	start(): bigint | "pending" | undefined;
	/** Whether the serving copy belongs to the track's own publisher. */
	readsSource(): boolean;
	/** Where that publisher starts a range on the serving copy. */
	sourceRangeStart(range: Resolved, reach: bigint): SourceStart;
	/** Revisit drops on the serving copy after delivery widens. */
	rescanDrops(): void;
	/** Whether the serving copy places ranges as its publisher would; see `hooks.placesAsUpstream`. */
	placesAsUpstream(): boolean;
	/** Whether the serving copy knows where the live feed is; see `hooks.knowsEdge`. */
	knowsEdge(): boolean;
	/** Whether the serving copy's largest is the track's own; see `hooks.vouchesEdge`. */
	vouchesEdge(): boolean;
	/** The logical track's declared exclusive end, as the first copy to know it declared it. */
	end(): Position | undefined;
	/** The longest run of keys just below `key` any copy knows were never produced. */
	skippedBelow(key: bigint): bigint;
	/** Where each range starts on the serving copy once delivery starts at `from`, undefined without one. */
	starts(from: bigint): (bigint | undefined)[] | undefined;
	/** Each range as the reader's window resolved it, whichever copy serves. */
	resolved(): (Resolved | undefined)[];
	/**
	 * Where a live join this reader placed at `placed` starts under `budget` milliseconds, on the serving copy, from only
	 * what the copy's feed vouches for when `vouch`.
	 */
	joinStart(placed: bigint, budget: number, vouch?: boolean): bigint;
	/** The first group the serving copy holds from `placed` up that `budget` milliseconds leave fresh. */
	freshStart(placed: bigint, budget: number, cap: bigint | undefined): bigint;
	/**
	 * The first run of `[start, end)` that settles the reader and no copy may still deliver, or
	 * `"pending"` while the serving route has yet to answer.
	 */
	nextSettledDrop(start: bigint, end: bigint): DropRun | undefined | "pending";
	/** The runs of `[start, end)` the reader's ranges name, across every copy. */
	runs(start: bigint, end: bigint): Run[];
	/** The reader's own window, which spans every copy, synced. */
	window(): Window;
	/** The reader's ranges covering group `key`, by index, with their budgets; see `hooks.servingCovering`. */
	covering(key: bigint): [bigint, number][];
	/** Changes whenever a copy may place one of the reader's ranges; see `hooks.placements`. */
	readonly placements: Getter<unknown>;
	/** Whether a time start the serving copy still waits to place holds back a gap; see `hooks.gapHeld`. */
	gapHeld(at: bigint, end: bigint): boolean;
	/** The route's subscriber serving the reader now, if any. */
	serving(): Subscriber | undefined;
	/** The parts of `[start, end)` any copy held or let go says its publisher skipped; see `hooks.skippedIn`. */
	skippedIn(start: bigint, end: bigint): Run[];
	/** Ask the serving copy's fills for kept-out keys an outer front owes; see `hooks.askUnproven`. */
	askUnproven(unproven: Run[]): Run[];
	/** Whether a group in `land` may still land on a copy this reader keeps; see `hooks.mayLand`. */
	mayLand(land: Land): boolean;
	/** Whether an ordered read of a copy this reader keeps waits for a group in `[start, end)`; see `hooks.owes`. */
	owes(start: bigint, end: bigint): boolean;
	/** The lowest group any copy, held or let go, ever received; see `hooks.firstArrived`. */
	firstArrived(): bigint | undefined;
	/** The runs of `[start, end)` a copy received, held or let go; see `hooks.arrivedIn`. */
	arrivedIn(start: bigint, end: bigint): Run[];
	/** The runs of `[start, end)` outside every group a copy holds whole; see `hooks.outsideSpans`. */
	outsideSpans(start: bigint, end: bigint): Run[];
	/** Whether the serving route's copy names every start on its wire; see `hooks.provenTrack`. */
	proven(): boolean;
	/** Where the run of keys from `key` the serving copy says no group arrives at ends; see `hooks.holeEnd`. */
	holeEnd(key: bigint, dropped: boolean): bigint | undefined;
	/** Where the group the serving copy holds whole at `key` ends; see `hooks.wholeEnd`. */
	wholeEnd(key: bigint): bigint | undefined;
	/** The span of the group the serving copy holds whole around `key`; see `hooks.wholeAround`. */
	wholeAround(key: bigint): Run | undefined;
	/** The `closed` signal of an open group just below `key` on the serving copy; see `hooks.openAround`. */
	openAround(key: bigint): Getter<unknown> | undefined;
	/**
	 * The exclusive end past every group the serving copy reads: undefined while one of its
	 * ranges stays open or without a serving copy.
	 */
	servingEnd(): bigint | undefined;
	/** The first group the logical track's declared end excludes whole, undefined while it is open ended. */
	finalKey(): bigint | undefined;
	/** Resolve with the logical track's exclusive end once known. */
	finished(): Promise<Position>;
	/** The serving copy's newest buffered frame, which a wire answer names as its edge. */
	bufferedLargest(): Position | undefined;
	/** The group the next take hands out, without taking it; see `hooks.peekGroup`. */
	peek(ordered: boolean, delivered: Delivered): bigint | undefined;
	/** The lowest group any copy holds unread in `[from, below)`; see `hooks.lowestHeld`. */
	lowestHeld(from: bigint, below: bigint, servable: boolean): Held | undefined;
	/** The serving copy's newest actual object, including metadata retained past cache eviction. */
	objectLargest(): Position | undefined;
	/** How far the serving copy was written; see `hooks.written`. */
	written(): Position | undefined;
	/** The serving copy's largest location now, and whether it can still advance. */
	peekLargest(): { largest?: Position; reported?: MessageLocation; ended: boolean };
	/** Whether `position` is the serving copy's largest and its group ended there. */
	largestFinished(position: Position): boolean;
	/**
	 * The serving copy's largest location once within the reader's cursor and newer than `seen`,
	 * or undefined once the logical track ends.
	 */
	largest(seen: Position | undefined): Promise<Position | undefined>;
	/** The serving copy's answer to the subscription; see `Subscriber.answered`. */
	answered(): Promise<Position | undefined>;
	/** An independent subscriber to the serving copy. */
	fork(options?: Subscription): Subscriber;
	/** A fresh reader for a group still cached by one of this reader's copies. */
	cachedGroup(key: bigint, from?: number): GroupConsumer | undefined;
	/** The sorted keys of groups still cached by one of this reader's copies in `[start, end)`. */
	cachedKeys(start: bigint, end: bigint): bigint[];
	/** As `hooks.resetGroup`, from the newest of this reader's copies that holds one. */
	resetGroup(key: bigint, index: number): GroupConsumer | undefined;
	/** As `hooks.shownPast`, across this reader's copies. */
	shownPast(key: bigint, at: number, index: number): number | undefined;
	/** As `hooks.cachedTimedId`, from the copies {@link cachedGroup} reads, without mirroring the group. */
	cachedTimedId(key: bigint, index: number, timescale: Timescale): bigint | undefined;
	/** As {@link cachedGroup} from its first frame, judged by the budget of the copy it comes from. */
	judgedGroup(key: bigint): GroupConsumer | undefined;
	/** When the latest group any copy caches in `[start, end)` landed; see `hooks.landed`. */
	landed(start: bigint, end: bigint): Instant | undefined;
	/** Let go of every copy. */
	close(abort?: Error): void;
}

/** Inputs for creating a package-internal track request. */
export interface TrackRequestOptions {
	/** Requeue this logical track if the serving application returns it while wanted. */
	renew?: () => boolean;
	/** The requested track name. */
	name: string;
	/** The producer that will serve the request. */
	producer: Producer;
	/** Requests not yet accepted or rejected by the publisher. */
	pending: Set<Request>;
	/** Whether a metadata-only lookup opened this request, if its broadcast supports them. */
	lookups?: { opened: boolean };
	/** Whether it asks for the track's metadata copy, each frame's header alone, rather than its payload. */
	meta?: boolean;
}

/**
 * A requested track written before any subscriber sees it; see `hooks.stageRequest`.
 * Write through {@link producer}; {@link commit} publishes it with everything written so far.
 */
export interface StagedTrack {
	/** The track's writer. */
	readonly producer: Producer;
	/** Resolve every waiting subscriber now. Throws, rejecting the request, if the info is refused. */
	commit(): Producer;
}

/**
 * How a received copy's start bounds the fills its readers ask below it. Mirrors the Rust
 * `Start::Resolved` and `Producer::fills_from_start`.
 *
 * Below a start the publisher resolved from the budget (`resolvesStart`), a reader fills the
 * history its own budget reaches: an update can cross the response, so nobody knows which
 * budget picked that start. On a wire whose fills and timestamps cannot judge an older group
 * against that budget (`fillsFromStart`, lite-06), readers fill nothing below the start, and a
 * widened budget reaches lower groups through the feed's re-offer. Anywhere else, a reader fills
 * below the start only the groups its ranges name. Once the feed's end is known it re-offers nothing,
 * so a reader asking for unlimited history fills below the start on any wire.
 */
export interface FillStarts {
	/** The wire's start is resolved from the subscriber's budget: lite SUBSCRIBE_START from lite-06. */
	resolvesStart?: boolean;
	/** Readers ask no fills below the start while the feed runs, and only unlimited ones after. */
	fillsFromStart?: boolean;
}

/** The first group an exclusive track end excludes whole: one past the last group that may exist. */
export function finalKey(end: Position): bigint {
	return end.group + (end.frame === 0 ? 0n : 1n);
}

/** Whether `a` is past `b`. */
export function after(a: Position, b: Position): boolean {
	return a.group > b.group || (a.group === b.group && a.frame > b.frame);
}

/** What a copy owes of a run of one group's frames. Mirrors the Rust `Debt`. */
interface Debt {
	/**
	 * The first frame from the run's start on that the copy's readers still wait on, or undefined
	 * when they wait on none of it: the group finished, was given up, arrived and left the cache, or
	 * lies below where the copy's feed began.
	 */
	lacking: number | undefined;
	/** Whether the copy committed a frame of the run, rather than giving it all up. */
	delivered: boolean;
}

/** The package-internal hooks, each assigned in its owning class's `static {}` block. */
interface Hooks {
	/** The other routes of `identity` that could serve `path` on `origin`, as a standby picks among them. */
	alternateRoutes: (
		origin: OriginProducer,
		path: Path.Valid,
		identity: Identity.Valid,
		epoch: bigint | undefined,
	) => readonly object[];
	/** Read a track listing including internal inventory recovery events. */
	nextTracksUpdate: (
		tracks: import("./listing.ts").Tracks,
	) => Promise<import("./listing.ts").TracksUpdate | undefined>;
	/** Make a request for an unanswered datagram track. */
	datagramRequest: (producer: datagram.Producer, pending: Set<datagram.Request>) => datagram.Request;
	/** End a received datagram track if its last consumer left. */
	closeUnusedDatagrams: (producer: datagram.Producer) => boolean;
	/**
	 * End a datagram track with `error` for its consumers: a refused request or a session's wire
	 * reset. Not public, since an accepted track stops only by `close()`. Assigned by `datagram.ts`.
	 */
	abortDatagrams: (producer: datagram.Producer, error: Error) => void;
	/** A datagram track's properties, once accepted. */
	datagramInfo: (producer: datagram.Producer) => datagram.Info | undefined;
	/**
	 * Call `listener` as the datagram track ends, before it closes, with whether it finished
	 * rather than aborted. Assigned by `datagram.ts`.
	 */
	onDatagramsEnd: (producer: datagram.Producer, listener: (finished: boolean) => void) => void;
	/** Write a datagram a legacy hop delivered under `wire`, so a hop to the same kind of peer sends that key again. */
	writeDatagramWire: (producer: datagram.Producer, datagram: datagram.Datagram, wire: bigint) => void;
	/** The next datagram with the key a legacy hop delivered it under, if one did. */
	recvDatagramWire: (consumer: datagram.Consumer) => Promise<DatagramEntry | undefined>;
	/** Recheck a dequeued datagram on its track's clock after transport backpressure. */
	datagramExpired: (entry: DatagramEntry) => boolean;
	/** A consumer of `name` reading whichever source a front serves it from. */
	routedDatagrams: (name: string, route: DatagramRoute) => datagram.Consumer;
	/** The track's properties once accepted, else how it ended, or undefined while it is unanswered. */
	peekDatagrams: (consumer: datagram.Consumer) => datagram.Info | Error | null | undefined;
	/** Follow this consumer's subscriber priority for transport scheduling. */
	datagramPriority: (consumer: datagram.Consumer) => Getter<number>;
	/** Forward data carried by an existing stream without contributing another subscription's demand. */
	observeDatagrams: (producer: datagram.Producer) => datagram.Consumer;
	/** A track producer whose info waits on a request's acceptance or the wire, which only {@link Producer.accept} commits. */
	pendingTrack: (name: string, broadcastClosed?: GetPromise<null>) => Producer;
	/** A datagram producer awaiting a request's acceptance, which only {@link datagram.Request.accept} completes. */
	pendingDatagrams: (name: string) => datagram.Producer;
	/** Associate a datagram producer with the broadcast whose closure makes it unroutable. */
	bindDatagrams: (producer: datagram.Producer, broadcastClosed: GetPromise<null>) => void;
	/** Settles once this consumer is closed, the end of whatever request it serves. */
	datagramClosed: (consumer: datagram.Consumer) => GetPromise<Error | null>;
	/** Whether two consumers read the same datagram track. */
	datagramSameTrack: (a: datagram.Consumer, b: datagram.Consumer) => boolean;
	/** Another consumer at the same position that adds no demand, until its priority is set. */
	observeDatagramConsumer: (consumer: datagram.Consumer) => datagram.Consumer;
	/**
	 * Declare the end a wire subscription received: repeating it is a no-op, and a mid-group
	 * end may refine the group boundary it falls just before. Throws `ProtocolViolation` on
	 * any other second end. Readers then hold at a hole below it until the hole fills, folds
	 * past the grace, or the track closes, since QUIC may deliver a lower group's stream after
	 * a higher one. Mirrors the Rust `finish_at` on a `received()` copy; assigned by `track.ts`.
	 */
	endTrack: (producer: Producer, end: Position) => void;
	/**
	 * Settle a received copy's pending tail once its subscription finishes cleanly, preserving the
	 * declared end. Mirrors the Rust `Producer::finish_shared` on a declared end;
	 * assigned by `track.ts`.
	 */
	settleTail: (producer: Producer) => void;
	/** Notify subscribers of a clean feed end while keeping the copy available for recovery. */
	finishReaders: (producer: Producer) => void;
	/**
	 * End a wire subscription's copy cleanly without declaring an end, for a session closed
	 * locally: a dead route, not finished content, so a resumed reader's replacement route
	 * continues past it. Rust aborts its copy with `Cancel` instead, which its resume also reads
	 * as a dead route. Assigned by `track.ts`.
	 */
	releaseTrack: (producer: Producer) => void;
	/**
	 * Close a track with `error` for its subscribers: a refused request or a session's wire reset.
	 * Not public, since an accepted track stops only by {@link Producer.close}. Assigned by `track.ts`.
	 */
	abortTrack: (producer: Producer, error: Error) => void;
	/**
	 * {@link abortTrack} while groups it once settled may be on their way again, as fills of what its
	 * cache let go: every reader short of its end gets `error`, even past a declared end that settled,
	 * rather than a clean end that hides what never came. Assigned by `track.ts`.
	 */
	cutTrack: (producer: Producer, error: Error) => void;
	/**
	 * Refuse a track as a name its broadcast has no track of: its readers fail with `error`, the
	 * handler's `NotFound` or a generic one, and {@link trackAbsent} says so without reading the
	 * error. Assigned by `track.ts`.
	 */
	absentTrack: (producer: Producer, error?: Error) => void;
	/** Whether the track was refused as absent; see {@link absentTrack}. Assigned by `track.ts`. */
	trackAbsent: (track: Producer | Subscriber) => boolean;
	/**
	 * Cache a new track's groups into its broadcast's `pool`, before it caches any, billing its live
	 * edge to `edges` when a session receives it. Assigned by `track.ts`.
	 */
	poolTrack: (producer: Producer, pool: Pool, edges?: Edges) => void;
	/** How many runs a track's own publisher keeps settled past its last append. Tests only. */
	producedRuns: (producer: Producer) => number;
	/** How many exact fill-drop records a track retains. Tests only. */
	fillDropRuns: (producer: Producer) => number;
	/** Counts of retained publisher skip runs and freshness deadlines for cache tests. */
	skipHistory: (producer: Producer) => { fresh: number; retired: number };
	/**
	 * Make a new track a metadata copy, before it holds any group: each group it creates holds
	 * frame headers alone (see {@link metaGroup}). Assigned by `track.ts`.
	 */
	metaTrack: (producer: Producer) => void;
	/** Undo {@link metaTrack} on a request nobody accepted, so a created track can serve it. Assigned by `track.ts`. */
	payloadTrack: (producer: Producer) => void;
	/**
	 * Move every subscriber and info lookup waiting on `from`, a request nobody accepted, to the
	 * accepted track `to`. Assigned by `track.ts`.
	 */
	handOver: (from: Producer, to: Producer) => void;
	/**
	 * Settles once the producer is released (closed or aborted), unlike its public `closed`,
	 * which also settles on a reached end while the producer keeps serving. Assigned by `track.ts`.
	 */
	trackReleased: (producer: Producer) => GetPromise<Error | null>;
	/** {@link trackReleased} for a demand handle. Assigned by `track.ts`. */
	demandReleased: (demand: Demand) => GetPromise<Error | null>;
	/**
	 * The group start subscribers ask for while it is past every key written, whether or not
	 * anyone subscribes now: what a relay forwards upstream as SUBSCRIBE_UPDATE's Wanted Start.
	 * Mirrors the Rust `Demand::asked`; assigned by `track.ts`.
	 */
	demandAsked: (demand: Demand) => Getter<bigint | undefined>;
	/**
	 * {@link demandAsked} read without marking the request sent, so its callers keep waiting while a
	 * relay holds it back. Mirrors the Rust `Producer::peek_asked`; assigned by `track.ts`.
	 */
	demandPending: (demand: Demand) => Getter<bigint | undefined>;
	/** Whether a subscriber, not just a held info lookup, wants the track; assigned by `track.ts`. */
	demandSubscribed: (demand: Demand) => boolean;
	/** The furthest position the demand's track reached. */
	demandLargest: (demand: Demand) => Getter<Position | undefined>;
	/**
	 * How many subscriptions each audience holds on the track, whether or not they want it now.
	 * Mirrors the Rust `Demand::poll_state_in`; assigned by `track.ts`.
	 */
	demandSeated: (demand: Demand) => Getter<ReadonlyMap<Audience, number>>;
	/** {@link Producer.subscribe}, counted in `audience` while it lasts; assigned by `track.ts`. */
	subscribeIn: (producer: Producer, options: Subscription | undefined, audience: Audience | undefined) => Subscriber;
	/** {@link Consumer.subscribe}, counted in `audience` while it lasts; assigned by `track.ts`. */
	consumeIn: (consumer: Consumer, options: Subscription | undefined, audience: Audience | undefined) => Subscriber;
	/** Whether the producer declared the track's end, released or not. Assigned by `track.ts`. */
	trackFinished: (producer: Producer) => boolean;
	/**
	 * Call `listener` as the producer is released, before its track closes, with whether it
	 * finished: released cleanly at a declared end. Assigned by `track.ts`.
	 */
	onTrackRelease: (producer: Producer, listener: (finished: boolean) => void) => void;
	/**
	 * Home `producer` in the broadcast `closed` settles for, which keeps it for its history once it
	 * is released: its fill handlers keep serving the groups below where it was cut until the last
	 * of them or the broadcast closes. Mirrors the Rust `Alive::home`. Assigned by `track.ts`.
	 */
	homeTrack: (producer: Producer, closed: GetPromise<null>) => void;
	/** Call `fn` once the released `producer`'s history ends, at once if it serves none. Assigned by `track.ts`. */
	onHistoryEnd: (producer: Producer, fn: () => void) => void;
	/**
	 * Call `fn` once the released `producer` keeps nothing to read: its history is over and its cache
	 * holds no group, whichever goes last. Assigned by `track.ts`.
	 */
	onUnkept: (producer: Producer, fn: () => void) => void;
	/**
	 * Whether the released `producer` answers `read` from what it kept, rather than a broadcast
	 * handler serving the name anew (`handled` says one could): a fetch of a key below where it was
	 * cut that it holds or its history serves, a read of its info, a subscription bounded below that
	 * cut or its declared end, and, for its own publisher's track with no handler, one its history
	 * still fills or reaching a group it holds, draining to its outcome. A read reaching nothing it
	 * holds would only end there, so it is not answered. A relay's copy holds only what reached it:
	 * it answers only reads of groups it holds whole. Kept at all, with no `read`, only while its history is served or its cache holds a
	 * group. Mirrors the Rust `TrackWeak::answers`. Assigned by `track.ts`.
	 */
	trackAnswers: (producer: Producer, read: KeptRead | undefined, handled: boolean) => boolean;
	/**
	 * Where the released `producer`, its history still served, was cut, and the error a read reaching
	 * past it ends with (none once it finished): undefined otherwise. Mirrors the Rust `Outcome::cut`.
	 * Assigned by `track.ts`.
	 */
	trackCut: (producer: Producer) => { edge: bigint; error: Error | undefined } | undefined;
	/**
	 * Record that the publisher gave up the groups `[start, end)` as `hole` says: none will
	 * arrive, so a reader waiting on one moves past it, a group still arriving in them ends, the
	 * declared end does not wait for them, and a relay serving this track forwards the drop. A skip
	 * ends no reader, and replaces any drop; a drop leaves a skip in place.
	 * Returns the runs recorded. Mirrors the Rust `give_up`; assigned by `track.ts`.
	 */
	dropTrackGroups: (producer: Producer, start: bigint, end: bigint, hole: Hole) => Run[];
	/** Record a legacy gap after its subscription ended its own writers. */
	legacyGap: (producer: Producer, start: bigint, end: bigint) => void;
	/**
	 * A skip received from upstream, as `Requests.skipGroups` but superseding each cached copy
	 * that has not finished the original group, returning the keys of those that did, which the
	 * skip contradicts. Mirrors the Rust `skip_received`; assigned by `track.ts`.
	 */
	skipTrackGroups: (producer: Producer, start: bigint, end: bigint) => Run[];
	/**
	 * The upstream subscription dropped `[start, end)` for itself, as a lite-07 SUBSCRIBE_DROP
	 * says: copies still arriving on it are given up for now, as
	 * `GroupProducer.abort` gives one up, and the keys count as arrived but not cached, so readers
	 * ask fills, while the track records no drop. Mirrors the Rust `drop_received`; assigned by
	 * `track.ts`.
	 */
	loseTrackGroups: (producer: Producer, start: bigint, end: bigint) => void;
	/**
	 * The parts of `[start, end)` a fill out, queued or taken, still owes, in order. Mirrors the Rust
	 * `Producer::fills_owe`; assigned by `track.ts`.
	 */
	fillsOwe: (producer: Producer, start: bigint, end: bigint) => Run[];
	/** Whether the received feed left a scoped drop that its copy can still recover. */
	hasScopedDrops: (producer: Producer) => boolean;
	/**
	 * Append a group one past every group the track holds, or at 0 on an empty track: for tests
	 * and benches that count groups rather than time them. Mirrors the Rust `append_next`.
	 */
	appendNext: (producer: Producer) => GroupProducer;
	/**
	 * Create group `key` with no frame yet, as a received GROUP header opens it: for tests that
	 * write its frames themselves. Mirrors the Rust `create_empty`.
	 */
	createEmpty: (producer: Producer, key: bigint) => GroupProducer;
	/** Create group `key` as a fill brings it: fetched, so it sets no live edge. Assigned by `track.ts`. */
	createFetched: (producer: Producer, key: bigint) => GroupProducer;
	/**
	 * Create a group whose first frame is `frame`, at its key, without a `Requests` handle:
	 * for tests of a cache that takes groups in any order, which leaves the keys below it neither
	 * owed nor skipped. Mirrors the Rust test-only `Producer::create_group`.
	 */
	createGroup: (producer: Producer, frame: Frame) => GroupProducer;
	/**
	 * Append a group at `start` with no frame yet, as a received GROUP header opens it: for tests
	 * that write its frames themselves. Mirrors the Rust `append_empty`.
	 */
	appendEmpty: (producer: Producer, start: Timestamp) => GroupProducer;
	/**
	 * Forget every run a received copy holds as stale: a new upstream subscription opened, whose
	 * terms are new, so those groups are unknown again. Mirrors the Rust `supersede_stale`.
	 */
	supersedeStale: (producer: Producer) => void;
	/**
	 * Mark a track as fed by a wire subscription, which owes missing groups, until
	 * {@link cacheTrack} ends it. `starts` says how that wire's start bounds the fills its readers
	 * ask below it. Assigned by `track.ts`.
	 */
	receiveTrack: (producer: Producer, starts?: FillStarts) => void;
	/**
	 * Create a received group at its wire offset before publishing it to readers; `fill` marks one a
	 * fill's subscription answered, which the feed never promised. Assigned by `track.ts`.
	 */
	receiveGroup: (producer: Producer, group: { start: bigint; offset: number; fill?: number }) => GroupProducer;
	/**
	 * Hold the copy of `key` still arriving, if one is, for a duplicate to wait on: until
	 * released, that copy's failure leaves its readers open for the duplicate to continue. Assigned
	 * by `track.ts`.
	 */
	arrivingGroup: (producer: Producer, key: bigint) => Arriving | undefined;
	/** The cached groups of `[start, end)` still arriving, by key, costing what the cache holds. Assigned by `track.ts`. */
	arrivingIn: (producer: Producer, start: bigint, end: bigint) => bigint[];
	/** The parts of `[start, end)` the track records skipped, never to be produced. Mirrors the Rust `Producer::skipped`. */
	skippedOn: (producer: Producer, start: bigint, end: bigint) => Run[];
	/** The parts of `[start, end)` its feed accounted for with no verdict to show: a scoped drop, or a verdict since forgotten. */
	unprovenOn: (producer: Producer, start: bigint, end: bigint) => Run[];
	/** The producer's largest reported location and its subsequent changes. */
	producerLargest: (producer: Producer) => Getter<Position | undefined>;

	/** Re-evaluate a live-edge join at this subscriber's copy. */
	/**
	 * The track's exclusive end as this subscriber's copy knows it now, for a publisher
	 * forwarding it. Readers await `finished()` instead. Assigned by `track.ts`.
	 */
	subscriberEnd: (subscriber: Subscriber) => Position | undefined;
	/**
	 * The demand of the producer this subscriber reads directly, as a session serves a track published here,
	 * or undefined for one following a received route. Assigned by `track.ts`.
	 */
	subscriberDemand: (subscriber: Subscriber) => Demand | undefined;
	/** What this subscriber resolves its ranges against, for a test. Assigned by `track.ts`. */
	subscriberHoldings: (subscriber: Subscriber) => Holdings;
	/**
	 * How many keys just below `key` the publisher declared it never produced: the skip run
	 * ending at `key`, which a moq-transport Prior Group ID Gap names. Mirrors the Rust
	 * `skipped_below`; assigned by `track.ts`.
	 */
	skippedBelow: (subscriber: Subscriber, key: bigint) => bigint;
	/** Ask a producer for a new group, judged by its {@link Info.refresh}; mirrors the Rust `TrackState::ask`. */
	askProducer: (producer: Producer, ask: Ask) => void;
	/**
	 * {@link askProducer} for a `Subscriber.refresh` caller, resolving once the request is sent.
	 * Aborting `signal` first withdraws it. Assigned by `track.ts`.
	 */
	requestProducer: (producer: Producer, signal?: AbortSignal) => Promise<void>;
	/** Ask the copy a subscriber reads for a new group as `ask`, a request nobody withdraws. Assigned by `track.ts`. */
	askSubscriber: (subscriber: Subscriber, ask: Ask) => void;

	/**
	 * Declare the first group a wire subscription's live feed serves (lite SUBSCRIBE_START, or
	 * IETF SUBSCRIBE_OK's Largest) for the floor its SUBSCRIBE requested: while the demand keeps
	 * that floor, a pending tail owes nothing below it. Mirrors the Rust `start_at`; assigned by
	 * `track.ts`. A null `start` resolves an empty range; without `start`, the SUBSCRIBE still
	 * waits on its START, as the Rust `request_start`. Only after {@link receiveTrack}: the start
	 * is that subscription's, and ends with it. `resolved` marks a start the publisher placed
	 * itself, as the Rust `start_resolved`: every older group stays fillable. `limited` marks one
	 * asked under a max age, below which a wider reader may find more, as the Rust `start_limited`.
	 * `restated` marks a start its publisher has since placed afresh, as {@link restateTrack} does.
	 * A wire with per-range STARTs also supplies the spans its demand ranges can deliver, and beside them
	 * in `unplaced` those they may once the publisher places them: no read waits for one, but the route
	 * owes it to a standby, as the Rust `set_fed_beside`.
	 */
	startTrack: (
		producer: Producer,
		served: {
			start?: bigint | null;
			requested?: bigint;
			resolved?: boolean;
			limited?: boolean;
			restated?: boolean;
			feed?: readonly Run[];
			unplaced?: readonly Run[];
		},
	) => void;
	/**
	 * Mark the start a pre-07 copy's wire subscription declared as placed afresh by an update since:
	 * it still bounds fills, since the publisher's re-offer brings the groups below it, but no longer
	 * a reader's live join, which may reach lower. Assigned by `track.ts`.
	 */
	restateTrack: (producer: Producer) => void;
	/**
	 * Mark a track as a copy received over a wire without ranges, whose publisher placed its live
	 * join already, so its readers start one among the groups held by when each presented rather
	 * than prove it as a lite-07 copy does. Mirrors the Rust `Holdings::drops_anchors`; assigned by
	 * `track.ts`.
	 */
	dropAnchors: (producer: Producer) => void;
	/**
	 * Have a received copy's readers start a time anchor at the group starting there, held or
	 * not, for a wire whose publisher starts one at the first group at or after it. Mirrors the
	 * Rust `track::Producer::starts_at_keys`; assigned by `track.ts`.
	 */
	startsAtKeys: (producer: Producer) => void;
	/**
	 * Have a lite-07 copy learn from its upstream alone where the live feed is, by
	 * {@link answerEdge}, which group is the latest, by {@link reportLatest}, and which is the oldest, by
	 * {@link reportOldest}: a reader's live join waits for whichever it needs. Mirrors the Rust `track::Producer::await_edge`; assigned by
	 * `track.ts`.
	 */
	awaitEdge: (producer: Producer) => void;
	/**
	 * Record where the upstream publisher started each of a lite-07 copy's live history ranges, as
	 * `[time, start]` by the time each asked from (0 for the oldest group), `start` undefined for one
	 * with no group to deliver at or before its time, replacing the last set. A reader's time start
	 * the copy cannot place among its own groups resolves to the range asked from it: a start at or
	 * before the time names the group containing it, one past the time starts the range there, and
	 * no start says no group at or before the time is left.
	 * Mirrors the Rust `track::Producer::time_starts`; assigned by `track.ts`.
	 */
	timeStarts: (producer: Producer, starts: Iterable<readonly [bigint, bigint | undefined]>) => void;
	/**
	 * The revision of the groups given up, which {@link skippedSince} compares from. Mirrors the Rust
	 * `Producer::drops_revision`.
	 */
	dropsRevision: (producer: Producer) => number;
	/**
	 * Whether the publisher may have skipped `group` since drops `revision`: an answer from a range asked then may
	 * name it as it was before, while a group below contains the time. One from a range asked later
	 * rightly names it: where the group below ends. Mirrors the Rust `Producer::skipped_since`.
	 */
	skippedSince: (producer: Producer, group: bigint, revision: number) => boolean;
	/**
	 * Watch exactly `groups`, those the session's answers name, so {@link skippedSince} is exact for each
	 * from here on: a skip the copy has no room to remember is still heard, and no other passes for it.
	 * Mirrors the Rust `Producer::watch_skips`.
	 */
	watchSkips: (producer: Producer, groups: Iterable<bigint>) => void;
	/** Bump {@link retractions}. Mirrors the Rust `Producer::ask_again`. */
	askAgain: (producer: Producer) => void;
	/**
	 * Bumped as an answer {@link timeStarts} reported is withdrawn, as the publisher skipped the group it
	 * names: one that still stands is reported again, and any other time asked afresh.
	 */
	retractions: (producer: Producer) => Getter<number>;
	/**
	 * Record the oldest group the upstream publisher said it holds, as it answered a live range of a
	 * lite-07 copy reaching back past every group: where a reader's live join starts. Undefined while
	 * no live range that was answered does, so one waits. Mirrors the Rust
	 * `track::Producer::report_oldest`; assigned by `track.ts`.
	 */
	reportOldest: (producer: Producer, oldest: Oldest | undefined) => void;
	/**
	 * Record how far the live ranges of a lite-07 copy that its upstream answered follow the live edge,
	 * once the largest each named is recorded: a reader's live join they cover starts at the latest group
	 * the copy knows of. Undefined while none does, so one waits. Mirrors the Rust
	 * `track::Producer::report_latest`; assigned by `track.ts`.
	 */
	reportLatest: (producer: Producer, latest: Latest | undefined) => void;
	/** Mint a track {@link Request}; assigned by `track.ts`. */
	makeRequest: (options: TrackRequestOptions) => Request;
	/** Detach cancellation and assign a queued request to its handler. */
	claimRequest: (request: Request, application: boolean) => void;
	/** Withdraw a never-claimed request when its last reader leaves. */
	onTrackIdle: (producer: Producer, withdraw?: () => void) => void;
	/** A scoped producer for a public request handler. */
	serveTrack: (producer: Producer, renew: () => boolean, handlers: Set<Requests>) => Producer;
	/** A wire failure terminates an accepted track as well as a pending request. */
	failRequest: (request: Request, err: Error) => void;
	/** Open a fill handler owned by the writer being requested. */
	requestFills: (producer: Producer, handlers: Set<Requests>) => Requests;
	/**
	 * Take a request's producer without resolving its subscribers, so content written before
	 * {@link StagedTrack.commit} is there when the first reader looks; assigned by `track.ts`.
	 */
	stageRequest: (request: Request, info: InfoInit) => StagedTrack;
	/** The largest wire object a producer's cache holds, read without subscribing; assigned by `track.ts`. */
	cachedLargest: (producer: Producer, timescale?: Timescale) => MessageLocation | undefined;
	/** Snapshot the publisher’s edge and read its cache without making a live request. */
	fetchState: (producer: Producer) => FetchState;
	/** What a producer owes of frames `first..=last` of group `key`; assigned by `track.ts`. */
	cachedDebt: (producer: Producer, key: bigint, first: number, last: number) => Debt;
	/**
	 * Call `fn` synchronously whenever a producer commits a frame, gives groups up, or otherwise
	 * may owe less than it did, with whether it committed a frame, until disposed; assigned by `track.ts`.
	 */
	watchDebt: (producer: Producer, fn: (committed: boolean) => void) => Dispose;
	/**
	 * The newest group a producer holds and how many of its frames it committed, as one comparable
	 * string, or undefined while that group has none: whether the copy moved. Mirrors the Rust
	 * `progress`; assigned by `track.ts`.
	 */
	cachedProgress: (producer: Producer) => string | undefined;
	/**
	 * The first frame of the finished group `key` cached by a producer whose moq-timestamp Object ID
	 * at `timescale` is at least `id`, or its frame count when none is or the copy no longer holds
	 * frame 0; undefined when the group isn't cached and finished. Assigned by `track.ts`.
	 */
	finishedTimedFrame: (producer: Producer, key: bigint, id: bigint, timescale: Timescale) => number | undefined;
	/** A producer's committed {@link Info}, or undefined before it is accepted; assigned by `track.ts`. */
	acceptedInfo: (producer: Producer) => Info | undefined;
	/** Whether a queued request would renew its producer with a conflicting immutable info. */
	requestConflicts: (request: Request, info: Info) => boolean;
	/** Drop a queued request and close its producer with the appropriate local outcome. */
	dropRequest: (request: Request) => void;
	/** The producer owned by a queued request. */
	queuedRequestProducer: (request: Request) => Producer;
	/** Call `fn` as `demand().wanted` changes, in the same turn; one listener per producer. Assigned by `track.ts`. */
	onTrackWanted: (producer: Producer, fn: (wanted: boolean) => void) => void;
	/** Count an info lookup as the track's demand until the returned release, called once, runs; assigned by `track.ts`. */
	holdTrack: (producer: Producer) => () => void;
	/** The publisher priority from a demanded track's committed {@link Info}; assigned by `track.ts`. */
	demandPriority: (demand: Demand) => number;
	/**
	 * Seed a received track from the publisher's reported edge, and whether its group ended there;
	 * assigned by `track.ts`.
	 */
	reportedLargest: (producer: Producer, largest: Position | undefined, finished: boolean) => void;
	/** A received copy's upstream said where the live feed is, its largest or that it has none. */
	answerEdge: (producer: Producer) => void;
	/** Preserve the upstream IETF Object ID separately from the model's frame ordinal. */
	reportedGroup: (producer: Producer, group: bigint, object?: bigint) => void;
	/**
	 * How long a session's tail waits for a late group: the subscribers' max delay, bounded by
	 * the track's max age, or none on a copy whose wire names every start; assigned by `track.ts`.
	 */
	tailGrace: (producer: Producer) => Duration | undefined;
	/**
	 * Mark a received copy whose wire names every start (lite-07), so it waits out no grace for a
	 * missing group: the wire accounts for it; assigned by `track.ts`.
	 */
	proveTrack: (producer: Producer) => void;
	/** Whether {@link proveTrack} marked the copy a subscriber reads, or its serving route's; assigned by `track.ts`. */
	provenTrack: (subscriber: Subscriber) => boolean;
	/**
	 * The lowest key the live feed accounted for on the subscriber's copy, whether or not it still
	 * holds the group: one cut off or evicted since counts; assigned by `track.ts`.
	 */
	firstArrived: (subscriber: Subscriber) => bigint | undefined;
	/**
	 * The runs of `[start, end)` the live feed accounted for on the subscriber's copy, whether or not
	 * it still holds the groups; assigned by `track.ts`.
	 */
	arrivedIn: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/**
	 * The runs of `[start, end)` outside the span of every group the subscriber's copy holds whole,
	 * where one may still start; assigned by `track.ts`.
	 */
	outsideSpans: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/** Snapshot the latest group key for wire positioning; assigned by `track.ts`. */
	latestKey: (subscriber: Subscriber) => bigint | undefined;
	/** How many groups arrived on the subscriber's copy so far; assigned by `track.ts`. */
	arrived: (subscriber: Subscriber) => number;
	/**
	 * The source's declared start, raised to the subscriber's cursor floor, or `"pending"` while
	 * the upstream START that resolves it has yet to arrive; assigned by `track.ts`.
	 */
	sourceStart: (subscriber: Subscriber) => bigint | "pending" | undefined;
	/** Whether this reader reads the track's own publisher, whose cache can answer for the source. */
	readsSource: (subscriber: Subscriber) => boolean;
	/** Where the source starts a range for a reader told of its misses from `reach`. */
	sourceRangeStart: (subscriber: Subscriber, range: Resolved, reach: bigint) => SourceStart;
	/** Revisit held drops that delivery now owes below its previous start. */
	rescanDrops: (subscriber: Subscriber) => void;
	/**
	 * Whether the copy the subscriber reads places a range only where its publisher would, from
	 * that publisher's answer for it or groups proving it, so `servingResolvedKeys` needs no other
	 * range answered first; false while a front's reader has no copy serving. Mirrors the Rust
	 * `track::Subscriber::places_as_upstream`; assigned by `track.ts`.
	 */
	placesAsUpstream: (subscriber: Subscriber) => boolean;
	/**
	 * Whether this hop knows where the live feed is: on a track's own publisher once it accepted the
	 * track, and on a received copy once its upstream said so or the track ended; assigned by `track.ts`.
	 * Mirrors the Rust `track::Subscriber::knows_edge`.
	 */
	knowsEdge: (subscriber: Subscriber) => boolean;
	/**
	 * Whether the largest position known here is the track's own, so this hop may tell a peer so:
	 * stricter than {@link knowsEdge}, as an end bounds the groups without naming the last one. A
	 * relay answers a range following the live edge only then, or once the track finished. Mirrors
	 * the Rust `track::Subscriber::vouches_edge`; assigned by `track.ts`.
	 */
	vouchesEdge: (subscriber: Subscriber) => boolean;
	/** The newest frame still buffered for a subscriber; assigned by `track.ts`. */
	bufferedLargest: (subscriber: Subscriber) => Position | undefined;
	/**
	 * Where a publisher's delivery starts once `opening.first` goes out first. Mirrors the Rust
	 * `track::Subscriber::delivery_start`; assigned by `track.ts`.
	 */
	deliveryStart: (subscriber: Subscriber, opening: Opening) => bigint;
	/**
	 * The lowest group the subscriber holds unread in `[from, below)`, in its window, only one whole
	 * from the frame asked when `servable`, and whether it is, for a front's `lowestHeld`. Assigned
	 * by `track.ts`.
	 */
	lowestHeld: (subscriber: Subscriber, from: bigint, below: bigint, servable: boolean) => Held | undefined;
	/** The newest actual object received or reported upstream, independent of cache retention. */
	objectLargest: (subscriber: Subscriber) => Position | undefined;
	/**
	 * How far a subscriber's track was written, rather than reported: its newest group, at the count
	 * of frames it reached, whatever the cache still holds. Mirrors the Rust `track::Consumer::written`.
	 */
	written: (subscriber: Subscriber) => Position | undefined;
	/** Call `fn` with a group's frame count now and on every change; assigned by `group.ts`. */
	groupProgress: (group: GroupProducer, fn: (total: number) => void) => Dispose;
	/**
	 * Take the next group the subscriber's cursor allows, without waiting; assigned by `track.ts`.
	 *
	 * Synchronous so a caller can pop a group and act on it in the same turn. Park on
	 * {@link groupChanged} when it reports `idle` or `boundary`. With `dispositions`, what
	 * the cursor gives up is reported once as a `drop`; see {@link Dispositions}.
	 */
	tryRecvGroup: (subscriber: Subscriber, dispositions: Dispositions) => Recv;
	/**
	 * The next run the subscriber's cursor gave up and has not reported, without taking a group.
	 * From the first call on, the budget skips of {@link tryRecvGroup} without dispositions are
	 * kept for it, so a resumed reader takes groups the plain way and drops from here.
	 */
	tryDrop: (subscriber: Subscriber, drain?: boolean) => (Recv & { kind: "drop" }) | undefined;
	/** How many runs the subscriber holds for its fills: asked, given up, heads, adopted verdicts, and refusals. */
	fillRuns: (subscriber: Subscriber) => number;
	/** How many steps the subscriber's fill floor keeps to resume its walk from. */
	fillFloorSteps: (subscriber: Subscriber) => number;
	/**
	 * Where the subscriber's fill floor walks to now, beside the lowest key above its hand-out floor,
	 * not handed out, that media time judged alone does not put past its widest budget.
	 */
	fillFloor: (subscriber: Subscriber) => { walked: bigint; live: bigint };
	/**
	 * Ask a route copy's fills for the keys of `unproven` a front's resumed reader owes that its
	 * track cannot prove skipped, once its feed no longer waits for them, returning those its fills
	 * gave up. Assigned by `track.ts`.
	 */
	askUnproven: (subscriber: Subscriber, unproven: Run[]) => Run[];
	/**
	 * The runs of `[start, end)` a subscriber reads: inside its ranges and its local bounds.
	 * Assigned by `track.ts`.
	 */
	servingRuns: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/**
	 * Whether a placed range of a subscriber holds group `key` within its local bounds.
	 * Assigned by `track.ts`.
	 */
	servingHolds: (subscriber: Subscriber, key: bigint) => boolean;
	/**
	 * Whether a time start still waiting below `end` holds back a gap an ordered read at `at` would
	 * return. Assigned by `track.ts`.
	 */
	gapHeld: (subscriber: Subscriber, at: bigint, end: bigint) => boolean;
	/**
	 * The exclusive end past every group a subscriber reads, or undefined while one of its ranges
	 * stays open. Assigned by `track.ts`.
	 */
	servingEnd: (subscriber: Subscriber) => bigint | undefined;
	/**
	 * Where each of a subscriber's ranges starts once delivery starts at `from`, undefined for one
	 * with no group there: what lite-07 SUBSCRIBE_START answers. Assigned by `track.ts`.
	 */
	servingStarts: (subscriber: Subscriber, from: bigint) => (bigint | undefined)[];
	/**
	 * Each of a subscriber's ranges as resolved where it is served, undefined for one whose start
	 * still waits: what lite-07 SUBSCRIBE_START answers. Assigned by `track.ts`.
	 */
	servingResolved: (subscriber: Subscriber) => (Resolved | undefined)[];
	/**
	 * A subscriber's ranges keyed `keys` as resolved where they are served, as
	 * {@link servingResolved} reads them, undefined for one not held. Asked together, so a reader
	 * resolving by position on route copies builds its ranges once for them all. Assigned by
	 * `track.ts`.
	 */
	servingResolvedKeys: (subscriber: Subscriber, keys: readonly bigint[]) => (Resolved | undefined)[];
	/**
	 * The ranges of a subscriber covering group `key`, by key, each with how long in milliseconds it
	 * keeps the group worth delivering once superseded: a range not yet placed may cover any group up
	 * to its end. Mirrors the Rust `Subscriber::covering`; assigned by `track.ts`.
	 */
	servingCovering: (subscriber: Subscriber, key: bigint) => [bigint, number][];
	/**
	 * Changes whenever {@link servingCovering} may report other ranges for a group, such as once a
	 * live join waiting on its upstream's answer is placed. Mirrors the Rust
	 * `Subscriber::placements`; assigned by `track.ts`.
	 */
	placements: (subscriber: Subscriber) => Getter<unknown>;
	/**
	 * Where a live join placed at `placed` starts under `budget` milliseconds. A publisher
	 * passes an unlimited budget so only the serving copy's own bound limits the history it
	 * reports. Mirrors the Rust `Subscriber::join_start`; assigned by `track.ts`.
	 */
	joinStart: (subscriber: Subscriber, placed: bigint, budget: number, vouch?: boolean) => bigint;
	/**
	 * The keys from a live join's `start` up that the track's own handlers could serve but the join's `max`, in
	 * milliseconds, already expired, which the reader never asks for, each run under the widest max age it is past.
	 */
	unasked: (subscriber: Subscriber, start: bigint, end: bigint | undefined, max: number) => (Run & Hole)[];
	/**
	 * The first group a subscriber's copy holds from `placed` up that `budget` milliseconds leave
	 * fresh, whatever keys it has not accounted for. Mirrors the Rust `Subscriber::fresh_start`;
	 * assigned by `track.ts`.
	 */
	freshStart: (subscriber: Subscriber, placed: bigint, budget: number, cap: bigint | undefined) => bigint;
	/**
	 * The first drop of `[start, end)` a subscriber's track holds that settles it, with why; on a
	 * front's reader, a skip it kept or its serving copy's drop, less what the reader was handed or
	 * another copy may still deliver. `"pending"` while a front's serving route has yet to answer:
	 * no verdict is known there yet, which is not the same as none. Mirrors the Rust
	 * `Subscriber::next_settled_drop`; assigned by `track.ts`.
	 */
	nextSettledDrop: (subscriber: Subscriber, start: bigint, end: bigint) => DropRun | undefined | "pending";
	/**
	 * Edit a subscriber's preferences by key, costing the ranges the edit names rather than every
	 * range: lite-07's SUBSCRIBE_UPDATE, by Range ID. Mirrors the Rust `Subscriber::edit`. Assigned
	 * by `track.ts`.
	 */
	editSubscriber: (subscriber: Subscriber, edit: Edit) => void;
	/**
	 * Replace a subscriber's preferences as a subscription restated whole, as a SUBSCRIBE_UPDATE
	 * before lite-07 restates it: every range is placed afresh, a live join whose max alone changed
	 * included, since that wire names no range to retune. What the reader already handed out stays
	 * settled. Mirrors the Rust `Subscriber::restate`. Assigned by `track.ts`.
	 */
	restateSubscriber: (subscriber: Subscriber, subscription: Subscription) => void;
	/**
	 * A subscriber's preferences, whose scalars and revision read without materializing every
	 * range as {@link Subscriber.subscription} does. Assigned by `track.ts`.
	 */
	preferences: (subscriber: Subscriber) => Prefs;
	/**
	 * `subscription`'s ranges resolved against the subscriber's track now, by index. Mirrors the
	 * Rust `Subscriber::resolve_ranges`. Assigned by `track.ts`.
	 */
	resolveRanges: (subscriber: Subscriber, subscription: Subscription) => (Resolved | undefined)[];
	/**
	 * The buffered candidate the next take hands out: the lowest for an ordered take, which may wait
	 * below it, else the first in the subscription's Group Order. `floor` passes keys taken on other copies.
	 */
	peekGroup: (subscriber: Subscriber, ordered: boolean, floor?: bigint) => bigint | undefined;
	/**
	 * Take the next group in sequence order without waiting, as {@link tryRecvGroup} does in arrival
	 * order. One at or past `admit` stays next, and the read reports idle.
	 */
	tryNextGroup: (subscriber: Subscriber, floor?: bigint, admit?: bigint) => Recv;
	/** Whether a buffered group in `[start, end)` that `delivered` lacks still waits to be read. */
	hasUnreadGroup: (
		subscriber: Subscriber,
		start: bigint,
		end: bigint | undefined,
		delivered: Delivered,
		afterExpiry?: boolean,
	) => boolean;
	/**
	 * Whether a subscriber's track ended and it holds nothing left to read: no group in `[start, end)` that `delivered` lacks.
	 */
	spent: (subscriber: Subscriber, start: bigint, end: bigint | undefined, delivered: Delivered) => boolean;
	/** Whether a subscriber's last read waits on a fill that still owes it a group. Mirrors the Rust `awaits_fill`. */
	awaitsFill: (subscriber: Subscriber) => boolean;
	/**
	 * Mark a wire publisher's reader to park past the end of a bounded window rather than end the
	 * read there, since its peer reads the end of a stream as the track's. Mirrors the Rust
	 * crate-private `track::Subscriber::parked`. Returns the subscriber.
	 */
	parked: (subscriber: Subscriber) => Subscriber;
	/**
	 * Mark a session's reader, serving its peer: it {@link parked parks}, and its budget sheds the
	 * groups its peer fell behind on however ready they are, where an application's reader keeps them.
	 * Mirrors the Rust `Subscription::session`. Returns the subscriber.
	 */
	serves: (subscriber: Subscriber) => Subscriber;
	/** Cap the stale skips a subscriber records at `max`, returning the cap it had. Only for tests. */
	limitSkips: (subscriber: Subscriber, max: number) => number;
	/**
	 * Where a subscriber's live joins started: it keeps every group from there with something to read,
	 * however far it fell behind. Undefined until known, or with none that gives a group up. Mirrors
	 * the Rust crate-private `track::Subscriber::live_from`.
	 */
	joined: (subscriber: Subscriber) => bigint | undefined;
	/** Read for live joins that started at `joined` on an earlier route's copy. */
	joinAt: (subscriber: Subscriber, joined: bigint) => void;
	/** Whether a subscriber's budget never gives up group `key`; see {@link joined}. */
	keeps: (subscriber: Subscriber, key: bigint) => boolean;
	/** The newest unread group of `[start, end)` a subscriber {@link keeps} and may still read, which `delivered` lacks. */
	newestKept: (
		subscriber: Subscriber,
		start: bigint,
		end: bigint | undefined,
		delivered: Delivered,
	) => bigint | undefined;
	/** Judge arrivals against successors on a containing front's serving copy before hand-out. */
	superseded: (subscriber: Subscriber, stale: (key: bigint) => boolean, skipped: ResumeShell["skipped"]) => void;
	/**
	 * Mark whether a lite-07 publisher's reader is a fetch, reading only named groups, which a
	 * track's own fill handler answers past the live edge too. Mirrors the Rust
	 * `Prefs::fetches`.
	 */
	fetches: (subscriber: Subscriber, fetches: boolean) => void;
	/**
	 * Have a wire publisher's reader hand out each group from frame `frameOf(key)` on, asking a
	 * fill for the frames its copy lacks below that, as a bounded window does, and giving the group
	 * up once none can supply them. Through a front, each route copy asks its own fill. Caching
	 * never breaks stream correctness; mirrors the Rust publisher's `position_group`. `frameOf` answering
	 * undefined takes the group as held. Returns the subscriber.
	 */
	wholeGroups: (subscriber: Subscriber, frameOf: (key: bigint) => number | undefined) => Subscriber;
	/**
	 * Whether a route copy accounts for every key of `gaps`, which the logical reader that handed
	 * out `delivered` lacks: what the copy handed out itself counts too, read in key order when
	 * `ordered`. Mirrors the Rust `accounts_for`.
	 */
	accountsFor: (subscriber: Subscriber, delivered: Delivered, gaps: readonly Run[], ordered: boolean) => boolean;
	/**
	 * The parts of `[start, end)` the publisher declared skipped on the subscriber's track, never to
	 * be produced: a front's reader asks its serving copy. Mirrors the Rust crate-private
	 * `track::Consumer::skipped_in`.
	 */
	skippedIn: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/** What the serving feed has not permanently given up. */
	fedIn: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/** The shared revision source, a plain track's drops or a nested front's route. */
	skipSource: (subscriber: Subscriber) => object;
	/** Advance a reader's cursor over the sources used by isSkipped. */
	skipsRemoved: (subscriber: Subscriber, seen: SkipProofs, start: bigint, end: bigint) => boolean;
	/**
	 * The declared skip runs below `below` that changed since `seen`, advancing `seen`.
	 * Mirrors the Rust `track::Consumer::skips_since`.
	 */
	skipsSince: (subscriber: Subscriber, seen: SkipsSeenState, below: bigint) => Run[];
	/** How many runs of handed-out groups a subscriber remembers: one per gap, plus the floor. Tests only. */
	deliveredRuns: (subscriber: Subscriber) => number;
	/** How many runs a subscriber's record of what it reported holds. Tests only. */
	reportedRuns: (subscriber: Subscriber) => number;
	/**
	 * Record `key` as final in `reported` when `subscriber` is already tracking drops, so a front's
	 * copy coalesces each handed-out group with the skipped runs between them. Mirrors the Rust
	 * `Subscriber::settle_if_dropping`.
	 */
	settleIfDropping: (subscriber: Subscriber, key: bigint) => void;
	/** Whether the subscriber already handed out group `key`, or no longer expects it. */
	handedOut: (subscriber: Subscriber, key: bigint) => boolean;
	/**
	 * Which groups the subscriber may still hand out, judged against one staleness verdict taken
	 * now: a key qualifies when its ranges and floor cover it, nothing skipped or gave it up, it has
	 * not handed it out or passed it, as an ordered read passes what lies below where it reads next,
	 * and it is not stale under its budget. Mirrors the Rust crate-private `track::Subscriber::taking`.
	 */
	taking: (subscriber: Subscriber) => (key: bigint) => boolean;
	/**
	 * Forget the gaps in another reader's `delivered` below each group past the budget of `terms`,
	 * the terms of the reader whose `delivered` this is, which a front's copy, its ranges raised to a
	 * resume point, cannot judge by its own, forgetting no gap at or above `keep`. Mirrors the Rust
	 * `Subscriber::forget_past_budget`.
	 */
	forgetPastBudget: (subscriber: Subscriber, delivered: Delivered, terms: FoldTerms, keep?: bigint) => DropRun[];
	/**
	 * The lowest unread group another reader's `delivered` lacks on any copy, including one skipped
	 * under a narrower budget. With `fresh`, only one still fresh at the track's max age.
	 * Mirrors the Rust `track::Subscriber::lowest_owed`.
	 */
	lowestBuffered: (subscriber: Subscriber, delivered: Delivered, fresh?: boolean) => bigint | undefined;
	/** The first key the subscriber holds unread past `key`, on any copy it reads. Mirrors the Rust `TrackState::key_after`. */
	keyAfter: (subscriber: Subscriber, key: bigint) => bigint | undefined;
	/** Why the subscriber's ranges can't be served, which its reads fail with. Mirrors the Rust `Subscriber::refused`. */
	refused: (subscriber: Subscriber) => Error | undefined;
	/** Fold a route copy's record below `at`, where the reader it feeds is, which reports nothing there. */
	fold: (subscriber: Subscriber, at: bigint) => void;
	/** Forget what a route copy reported of `[start, end)`, which its reader's wire was never told. */
	untell: (subscriber: Subscriber, start: bigint, end: bigint) => void;
	/**
	 * Take back everything a front's copy settled in `runs`, which the front discarded: each group it
	 * handed out is owed again while cached, each verdict is reported again, and what it gave up is
	 * judged again. Mirrors the Rust `Subscriber::take_back`.
	 */
	takeBack: (subscriber: Subscriber, runs: readonly Run[]) => void;
	/** Freshness bound in milliseconds the serving copy holds readers to, if any. */
	maxAgeBound: (subscriber: Subscriber) => number | undefined;
	/**
	 * What a lite publisher told its wire about a subscriber's keys, kept in the
	 * subscriber's own record. Mirrors the Rust crate-private `track::Subscriber::record_mut`.
	 */
	wire: (subscriber: Subscriber) => WireRecord;
	/**
	 * Whether this subscriber's budget gives up on `key`, or the publisher's max age alone for a
	 * `fetched` group, judged by its successor; see {@link expireGroup}. Successors count within
	 * `within` when given, else below this subscriber's own cap.
	 */
	staleAt: (subscriber: Subscriber, key: bigint, fetched?: boolean, within?: Within) => Expiry;
	/**
	 * When a successor within `within` started the wall clock for `key` on this subscriber's track, if
	 * one did, as {@link staleAt} judges it. Mirrors the Rust `track::Consumer::superseded_at`.
	 */
	supersededAt: (subscriber: Subscriber, key: bigint, within: Within) => Instant | undefined;
	/** Whether a successor below the copy's cap starts this reader's wall clock for `key`. */
	hasSuccessor: (subscriber: Subscriber, key: bigint, cap: bigint) => boolean;
	/** Failed live keys still in the track cache, for recovery from another route. */
	failedLive: (subscriber: Subscriber) => ReadonlySet<bigint>;
	/** A group the subscriber's track still caches, as a fresh read handle. */
	cachedGroup: (subscriber: Subscriber, key: bigint, from?: number) => GroupConsumer | undefined;
	/** The sorted keys of groups the subscriber's track still caches in `[start, end)`. */
	cachedKeys: (subscriber: Subscriber, start: bigint, end: bigint) => bigint[];
	/**
	 * A fresh read handle on a group reset short whose copy still holds frame `index` whole, for a
	 * read already in the group to continue: it reads the frames that arrived before the reset,
	 * then fails as the copy did. {@link cachedGroup} refuses such a group.
	 */
	resetGroup: (subscriber: Subscriber, key: bigint, index: number) => GroupConsumer | undefined;
	/**
	 * How many frames the copy of group `key` the subscriber's track caches, even a failed one, shows
	 * it holds, if past `at`, to a reader at `index`. Mirrors the Rust `track::Consumer::shown_past`.
	 */
	shownPast: (subscriber: Subscriber, key: bigint, at: number, index: number) => number | undefined;
	/** Whether {@link resetGroup} may find the group, without making a read handle. */
	hasReset: (subscriber: Subscriber, key: bigint, index: number) => boolean;
	/**
	 * The last Object ID through frame `index` of the group cached at `key`, including GROUP_FIN
	 * after the final frame. Read directly from {@link cachedGroup}'s copy without mirroring it:
	 * a join reads it, so its cost must not grow with the group. Undefined when that copy cannot
	 * prove it.
	 */
	cachedTimedId: (subscriber: Subscriber, key: bigint, index: number, timescale: Timescale) => bigint | undefined;
	/**
	 * As {@link cachedGroup} from its first frame, the reader given up once the subscription's
	 * budget gives up on it, judged by the route copy it is read from when routed.
	 */
	judgedGroup: (subscriber: Subscriber, key: bigint) => GroupConsumer | undefined;
	/**
	 * Whether {@link cachedGroup} would find the group, without making a read handle; with `whole`,
	 * only one held from its first frame.
	 */
	holdsGroup: (subscriber: Subscriber, key: bigint, whole?: boolean) => boolean;
	/**
	 * Whether `producer`'s cache currently holds a non-aborted group `key`; with `whole`, only one
	 * held from its first frame and not marked past the publisher's max age.
	 */
	producerHoldsGroup: (producer: Producer, key: bigint, whole?: boolean) => boolean;
	/**
	 * When the latest group the subscriber's track caches in `[start, end)` landed, undefined when
	 * it caches none; a routed reader asks every copy. Mirrors the Rust `Subscriber::landed`.
	 */
	landed: (subscriber: Subscriber, start: bigint, end: bigint) => Instant | undefined;
	/**
	 * Where the group the subscriber's track holds at `key` ends, once it finished whole: its span
	 * is `[key, end)`. Undefined for a group not held, still open, or ended without one.
	 */
	wholeEnd: (subscriber: Subscriber, key: bigint) => bigint | undefined;
	/**
	 * The span of the group the subscriber's track holds finished whole that holds `key` strictly
	 * past its start, which no other group starts inside; undefined when none does.
	 */
	wholeAround: (subscriber: Subscriber, key: bigint) => Run | undefined;
	/**
	 * The `closed` signal of the still-open group held just below `key` when its span is not yet
	 * known; undefined when no open candidate exists below `key`.
	 */
	openAround: (subscriber: Subscriber, key: bigint) => Getter<unknown> | undefined;
	/**
	 * Where the run of keys from `key` that no group can arrive at on the subscriber's track ends:
	 * a skip, or with `dropped` a drop given up for good. Mirrors the Rust crate-private
	 * `track::Subscriber::hole_end`.
	 */
	holeEnd: (subscriber: Subscriber, key: bigint, dropped: boolean) => bigint | undefined;
	/**
	 * The abort that closed the subscriber's track after its declared end settled, which its
	 * readers saw as a clean end. Mirrors the Rust crate-private `track::Consumer::aborted`.
	 */
	trackAborted: (subscriber: Subscriber) => Error | undefined;
	/**
	 * Whether the reader's track aborted with every group from where it reads to the declared end settled,
	 * so its read ends cleanly though its `closed` is the abort; assigned by `track.ts`. Mirrors the Rust
	 * `Subscriber::drained`.
	 */
	drained: (subscriber: Subscriber) => boolean;
	/**
	 * Whether a subscriber's copy closed with an error, even past an end that already settled its public
	 * `closed` cleanly; see {@link cutTrack}. Assigned by `track.ts`.
	 */
	cutOff: (subscriber: Subscriber) => boolean;
	/** The error the subscriber's track gave `key` up with, if it did, and what changes it. */
	givenUp: (subscriber: Subscriber, key: bigint, lost?: boolean) => { error?: Error; changed: Getter<unknown>[] };
	/**
	 * An upstream subscription feeding this copy asks a live join under `budget` milliseconds, before
	 * it reaches the wire: that upstream may judge a group too old under it from then on. Mirrors
	 * the Rust crate-private `track::Producer::judge_under`.
	 */
	judgeUnder: (producer: Producer, budget: number) => void;
	/**
	 * The narrowest budget in milliseconds an upstream subscription feeding the subscriber's copy
	 * asked, undefined while none asked one. Mirrors the Rust `track::Consumer::judged_under`.
	 */
	judgedUnder: (subscriber: Subscriber) => number | undefined;
	/**
	 * The budget in milliseconds of the fill that delivered this copy, infinite for one that asked
	 * under none, or false for the live feed's: what a too-old verdict on it answers. Undefined if no
	 * track took it. Mirrors the Rust `group::Consumer::filled`.
	 */
	groupFilled: (group: GroupConsumer) => number | false | undefined;
	/** The max age carried by the copy's OLD drop for `key`, if any. */
	staleDrop: (subscriber: Subscriber, key: bigint) => number | undefined;
	/**
	 * The parts of `[start, end)` the subscriber's track still holds as a received stale run: one
	 * a new upstream subscription superseded is gone. Mirrors the Rust crate-private
	 * `track::Subscriber::stale_held`.
	 */
	staleHeld: (subscriber: Subscriber, start: bigint, end: bigint) => Run[];
	/**
	 * Whether a group may still land on the live feed of the subscriber's track, or for a front's
	 * reader on any copy it keeps; see {@link Land}.
	 */
	mayLand: (subscriber: Subscriber, land: Land) => boolean;
	/**
	 * Whether an ordered read of the subscriber still waits for a group in `[start, end)`: one a fill
	 * it asked has yet to answer, or one its received copy's live feed owes within its budget. Arms
	 * the read's wakeups for that wait. A front's reader asks the copies it keeps. Mirrors the Rust
	 * `track::Subscriber::owes`.
	 */
	owes: (subscriber: Subscriber, start: bigint, end: bigint) => boolean;
	/** A subscriber's largest location now, and whether it can still advance. */
	peekLargest: (subscriber: Subscriber) => { largest?: Position; reported?: MessageLocation; ended: boolean };
	/** Whether `position` is a subscriber's largest and its group ended there, so no frame follows it. */
	largestFinished: (subscriber: Subscriber, position: Position) => boolean;
	/** Wake once a subscriber's largest location or its end may have changed; fires at most once. */
	largestChanged: (subscriber: Subscriber, fn: () => void) => Dispose;
	/** A subscriber that reads its routes' copies through `source` instead of a buffer of its own. */
	resumeSubscriber: (
		name: string,
		subscription: Subscription | undefined,
		source: (shell: ResumeShell) => ResumeSource,
	) => Subscriber;
	/** Wake once a subscriber's group cursor may read differently, including when the track declares its end; assigned by `track.ts`. */
	groupChanged: (subscriber: Subscriber, fn: () => void) => Dispose;
	/** Read one group for a fetch, bounded by the publisher's max age alone. */
	asFetch: (subscriber: Subscriber, recovering?: boolean) => void;
	/** Whether a reader beyond one-shot fetches subscribes to this copy. */
	subscribing: (producer: Producer) => Getter<boolean>;
	/** The aggregate across every reader, one-shot fetches included except those reading only reached history: what the wire asks for. */
	requested: (producer: Producer) => Subscriptions;
	/** Leave a wire copy serving its cache and fills without a live feed. */
	cacheTrack: (producer: Producer) => void;
	/** Mark a track a received copy that no subscription feeds yet, served by its fills alone. */
	historyTrack: (producer: Producer) => void;
	/** Fail subscriptions reaching beyond `edge`, keeping history readers and one-shot fetches. */
	refuseLive: (producer: Producer, edge: bigint, error: Error) => void;
	/**
	 * A fetch's group `key`, before it reads: `true` once it is cached or asked of a fill,
	 * written yet or not, as the Rust `fetch_group` queues one; `false` with no handler to ask;
	 * `"pending"` while the track awaits its accept with no handler open yet. With `cached`, asks
	 * no fill: `false` unless the cache holds the group.
	 */
	askFetch: (subscriber: Subscriber, key: bigint, cached?: boolean) => boolean | "pending";
	/** Bumped as a fill handler opens for the subscriber's track, or its last one closes. */
	fillServing: (subscriber: Subscriber) => Getter<number> | undefined;
	/**
	 * Bind a group to its track's info, so a frame whose timestamp doesn't `rescale` to the track
	 * is refused. Throws `TimestampMismatch` if a buffered frame already disagrees.
	 */
	bindGroupTimed: (group: GroupProducer, track: Info) => void;
	/**
	 * Refuse a timed frame 0 off the group's key, for a group handed out empty to a writer that
	 * stamps frame 0 itself (a fill's): every other path creates the group from frame 0.
	 */
	keyGroup: (group: GroupProducer) => void;
	/** Bind the group to its immutable track codec. */
	bindGroupCompression: (group: GroupProducer, compressed: boolean) => void;
	/** Admit a received stored slice without recompressing it. */
	/** Set a received group's first absolute frame before publishing it. Assigned by `group.ts`. */
	startGroup: (group: GroupProducer, start: number) => void;
	/** Shrink every group's live tail to `bytes`, or restore it, so a test sheds without megabytes. Assigned by `group.ts`. */
	limitTail: (bytes?: number) => void;
	/** The first absolute frame this source copy began at. Assigned by `group.ts`. */
	groupOffset: (group: GroupProducer) => number;
	/** Whether this source copy can no longer serve frame 0: it began past it, or shed it. */
	groupHeadless: (group: GroupProducer) => boolean;
	/** Where a source copy finished whole ends, undefined while it is open or ended without one. */
	groupWholeEnd: (group: GroupProducer) => bigint | undefined;
	/**
	 * Whether a source copy counts as content (its first frame landed, or it ended), whether it
	 * failed, and its first and newest timestamps: what the groups below it are judged by once it
	 * leaves the cache. Assigned by `group.ts`.
	 */
	groupSpan: (group: GroupProducer) => { started: boolean; failed: boolean; first?: Timestamp; latest?: Timestamp };
	/**
	 * The first time a source copy can't place, undefined once it finished: it places a time it holds
	 * a timed frame past, which puts its End past the time too. An aborted copy may have lost its End.
	 * Mirrors the Rust `group::Handle::unplaced_from`.
	 */
	groupUnplacedFrom: (group: GroupProducer) => bigint | undefined;
	/** A source copy's frame count, bumped on each write. */
	groupWrites: (group: GroupProducer) => Getter<number>;
	/**
	 * Move a reader past every frame buffered now without building a payload, so a streamed frame
	 * that aborted or shed its head never throws. Mirrors draining Rust's `poll_next_frame`.
	 */
	skipGroupFrames: (group: GroupConsumer) => void;
	writeGroupFrame: (group: GroupProducer, frame: Frame, inflated?: number) => void;
	/**
	 * Make a new group a metadata copy, before its first frame: it holds each frame's header alone,
	 * which {@link writeGroupHeader} writes, and refuses a payload. It stores no compressed stream,
	 * whatever its track declares. Assigned by `group.ts`.
	 */
	metaGroup: (group: GroupProducer) => void;
	/** Whether a group is a metadata copy; see {@link metaGroup}. Assigned by `group.ts`. */
	groupMeta: (group: GroupProducer) => boolean;
	/**
	 * Write the header of a frame of `size` plain bytes at `timestamp` into a metadata copy, as a
	 * metadata subscription delivers it: an empty payload, which readers get with `size` as its
	 * declared plain size. Throws on a payload group. Assigned by `group.ts`.
	 */
	writeGroupHeader: (group: GroupProducer, timestamp: Timestamp, size: number) => void;
	/** Payload footprint including a shared inflated copy, for measurements. */
	groupCacheBytes: (group: GroupProducer) => number;
	/** Record a cached group's accesses to `charge` from now on, or stop with undefined. */
	chargeGroup: (group: GroupProducer, charge: Charge | undefined) => void;
	/** Drop a cached group's front frames for its session's live-edge budget. Assigned by `group.ts`. */
	shedGroup: (group: GroupProducer, options: Shed) => void;
	/** The index of the oldest frame a group still holds. Assigned by `group.ts`. */
	groupHeld: (group: GroupProducer) => number;
	/** Whether a group was reset short while its copy still holds frame `index` whole. */
	holdsReset: (group: GroupProducer, index: number) => boolean;
	/** As {@link shownPast}, of one copy. */
	groupShownPast: (group: GroupProducer, at: number, index: number) => number | undefined;
	/** A reader of what a reset copy still holds from frame `index`, or undefined without that frame. */
	resetReader: (group: GroupProducer, index: number) => GroupConsumer | undefined;
	/** End a reader of `copy` short of its oldest frame, or fly it past what went. Assigned by `group.ts`. */
	cutGroup: (group: GroupConsumer, copy: GroupProducer) => void;
	/** Record what delivers a copy a track takes; see {@link groupFilled}. */
	markFilled: (group: GroupProducer, filled: number | false) => void;
	/** Frame count without creating a read handle. */
	groupFrameCount: (group: GroupProducer) => number;
	/**
	 * The group's last Object ID including GROUP_FIN at `timescale`: a copy without frame 0
	 * answers its last timestamp's offset from the start, which the ID is never below. Undefined
	 * before any object. Assigned by `group.ts`.
	 */
	groupLastTimedId: (group: GroupProducer, timescale: Timescale) => bigint | undefined;
	/**
	 * The first frame whose moq-timestamp Object ID at `timescale` is at least `id`, or the next
	 * frame to be written when none is yet; undefined when the copy no longer holds frame 0.
	 * Assigned by `group.ts`.
	 */
	groupTimedFrame: (group: GroupProducer, id: bigint, timescale: Timescale) => number | undefined;
	/** As {@link cachedTimedId}, read from the group itself. Assigned by `group.ts`. */
	groupSourceTimedId: (group: GroupProducer, index: number, timescale: Timescale) => bigint | undefined;
	/**
	 * Cap a group at `frames` for a track end inside it, so later writes past it throw.
	 * Throws `ProtocolViolation` if a frame at or past the cap already exists.
	 */
	limitGroup: (group: GroupProducer, frames: number) => void;
	/** Check a group's frames and end against the spans of a track it joined; assigned by `group.ts`. */
	spanGroup: (group: GroupProducer, spans: GroupSpans) => void;
	/** Call `fn` as a group aborts, before its readers can look; assigned by `group.ts`. */
	onGroupAbort: (group: GroupProducer, fn: (error: Error) => void) => void;
	/**
	 * End a group with `error` for the package's own teardown (eviction, expiry, a stream reset, a
	 * session close), where the public `abort()` takes none. A no-op once it closed. Mirrors the
	 * Rust `group::Handle::abort`; assigned by `group.ts`.
	 */
	abortGroup: (group: GroupProducer, error: Error) => void;
	/** Whether a group's bytes after its first frame exceed `ratio` times the first frame. */
	overRefresh: (group: GroupProducer, ratio: number) => boolean;
	/** Keep a mirror of a group accepted unverified below its track's eviction watermark out of media-time expiry. */
	unverifyGroup: (group: GroupConsumer) => void;
	/** Return a group's first timestamp, retained even after its first frame is read. */
	/**
	 * Release a group reader, failing it with `abort` if given, by closing its own mirrored copy.
	 * Assigned by `group.ts`.
	 */
	releaseGroupReader: (group: GroupConsumer, abort?: Error) => void;
	/** Settles once a group reader read or released everything it holds, its {@link GroupConsumer.done}. Assigned by `group.ts`. */
	groupDone: (group: GroupConsumer) => GetPromise<Error | null>;
	/**
	 * Settles as {@link GroupConsumer.closed} does, for a watcher that is no reader: it never judges
	 * whether the read goes on past a short close, leaving that to the reader. Assigned by `group.ts`.
	 */
	groupClosed: (group: GroupConsumer) => GetPromise<Error | null>;
	/** Settles once the group's producer closes it, read or not: when its {@link GroupConsumer.end} is known. Assigned by `group.ts`. */
	groupFinished: (group: GroupConsumer) => GetPromise<Error | null>;
	/** Whether the group ended at a copy's close that declared no end, since no route held more of it. */
	groupEndedShort: (group: GroupConsumer) => boolean;
	/** Wait for the logical group through route changes, leaving unread headers in place. */
	finishGroupRead: (group: GroupConsumer) => Promise<void>;
	/** Settles once the reader releases the group (`close` or an abort), however far it read. */
	groupReleased: (group: GroupConsumer) => Promise<void>;
	/** Whether a group reader still reads the copy it was mirrored from, not one its recovery moved it to. */
	readsMirrored: (group: GroupConsumer) => boolean;
	/**
	 * Whether the reader a track buffered `group` for will still read it: only then does it keep
	 * its source group wanted. Assigned by `group.ts`.
	 */
	groupReads: (group: GroupConsumer, reads: boolean) => void;
	groupMinimum: (group: GroupConsumer) => Timestamp | undefined;
	groupTimestamp: (group: GroupConsumer) => Timestamp | undefined;
	groupLatest: (group: GroupConsumer) => Timestamp | undefined;
	/** Return when a group joined its track at this hop, on the installed clock. */
	groupArrived: (group: GroupConsumer) => Instant;
	/** Whether a group counts as content: its first frame landed, or it ended. */
	/** The next absolute frame this reader can serve. Assigned by `group.ts`. */
	groupIndex: (group: GroupConsumer) => number;
	/**
	 * The moq-timestamp Object ID at `timescale` of frame `index`, which the reader still holds
	 * from frame 0; undefined when it doesn't. Assigned by `group.ts`.
	 */
	groupTimedId: (group: GroupConsumer, index: number, timescale: Timescale) => bigint | undefined;
	/** The first frame of this reader at or after a moq-timestamp Object ID. */
	readerTimedFrame: (group: GroupConsumer, id: bigint, timescale: Timescale) => number | undefined;
	/** Wake a FETCH waiting for a saved object boundary or a group end. */
	readerChanged: (group: GroupConsumer) => GetPromise<unknown>;
	groupSettledFrames: (group: GroupConsumer) => number | undefined;
	groupStarted: (group: GroupConsumer) => boolean;
	/** The first frame this copy begins at: past 0 for one missing its head. */
	groupFirstFrame: (group: GroupConsumer) => number;
	/** Watch the error a group's copy closes with, ignoring readers' verdicts, without holding the consumer. */
	groupFate: (group: GroupConsumer) => () => Error | undefined;
	/** Record when a track's mirror of a group joined that track at this hop. */
	arriveGroup: (group: GroupConsumer, at: Instant) => void;
	/** Keep applying a subscription's drift policy after it hands a group out. */
	expireGroup: (group: GroupConsumer, expiry: Expiry) => void;
	/** The drift policy a group carries, if any; see {@link expireGroup}. */
	groupExpiry: (group: GroupConsumer) => Expiry | undefined;
	/** The failure that ends a group's reader, as its `closed` would settle, without building that handle. */
	groupFailed: (group: GroupConsumer) => Error | undefined;
	/** Whether a group's reader lost its cached front to live-edge shedding. */
	groupShed: (group: GroupConsumer) => boolean;
	/** End a reader's group before frame `end`, as if it finished there. Assigned by `group.ts`. */
	capGroup: (group: GroupConsumer, end: number) => void;
	/**
	 * Carry a group across its logical track's route changes. Attached before the group is handed
	 * out, so its `closed` never settles on a failure the recovery continues past.
	 */
	recoverGroup: (group: GroupConsumer, recover: GroupRecover) => void;
	/**
	 * Hold a received copy still arriving for a duplicate: if it fails while held, its readers wait
	 * for the duplicate to take over (see {@link Arriving}). Assigned by `group.ts`.
	 */
	holdGroup: (group: GroupProducer) => () => void;
	/**
	 * Hand `next` the readers `failed` kept open while held, teeing each from the frame it reached.
	 * Fails those `next` cannot serve. Assigned by `group.ts`.
	 */
	succeedGroup: (next: GroupProducer, failed: GroupProducer) => void;
	/** Read a payload chunk, releasing its wait when the output stream closes. */
	readFrameChunk: (frame: FrameConsumer, closed: Promise<void>) => Promise<Uint8Array | undefined>;
	/**
	 * Read the next frame, as its stored DEFLATE slice when `compressed`, so a lite-07 publisher forwards it without inflating.
	 * A `header` read takes the frame's header alone, leaving no payload in flight to tear on a route failure.
	 */
	readGroupFrame: (
		group: GroupConsumer,
		compressed: boolean,
		from?: number,
		header?: boolean,
	) => Promise<ReadGroupFrame | undefined>;
	/**
	 * What a handed-out group's reader boards past a shed front, and asks for when nothing serves it.
	 * Assigned by `group.ts`.
	 */
	flyGroup: (group: GroupConsumer, flights: Flights) => void;
	/**
	 * Make an evicted mirror terminal while its track timeline still contains it, failing its
	 * unread content with `lost`. `copy` is the cached copy reclaimed, which a reader that rode a
	 * flight back onto it reads too. Whether the mirror is released too: not when its group reads
	 * on, or may yet, from another copy.
	 */
	evictGroup: (group: GroupConsumer, lost: Error, copy: GroupProducer) => boolean;
	/** Record a cache access on a group a reader takes, restarting its idle window. */
	refreshGroup: (group: GroupConsumer) => void;
	/** Call `fn` synchronously when an open broadcast closes, from any handle. */
	onClosed: (target: BroadcastProducer | BroadcastConsumer, fn: () => void) => Dispose;
	/**
	 * Answer an info lookup from the accepted copy of `name` a broadcast holds open, holding the copy
	 * until `hold` aborts; undefined with no such copy. Assigned by `broadcast.ts`.
	 */
	resolveHeld: (
		broadcast: BroadcastConsumer,
		name: string,
		hold?: AbortSignal,
		read?: KeptRead,
	) => Promise<Info | undefined> | undefined;
	/**
	 * Serve a broadcast's metadata lookups from a metadata copy apart from the payload one, which
	 * its request handler fills with frame headers alone: set only by a handler that can, a lite-07
	 * session asking upstream with a metadata subscription. Mirrors the Rust `serve_meta`; assigned
	 * by `broadcast.ts`.
	 */
	serveMeta: (broadcast: BroadcastConsumer) => void;
	/** Bill the live edges of a broadcast's tracks to its session's `edges`, before it has any. Assigned by `broadcast.ts`. */
	billBroadcast: (broadcast: BroadcastConsumer, edges: Edges) => void;
	/** Transfer a metadata-opened request to its session's producer lifetime. */
	keepRequest: (request: Request) => void;
	/** Observe the peer's reset without waiting for routed delivery recovery. */
	watchSubscriberError: (subscriber: Subscriber, fn: (error: Error) => void) => Dispose;
	/** Name a broadcast handle by the path an origin created or resolved it at. */
	stampPath: (target: BroadcastProducer | BroadcastConsumer, path: Path.Valid) => void;
	/** Name the identity of the route an origin resolved a broadcast handle through. */
	stampIdentity: (target: BroadcastConsumer, identity: Identity.Valid | undefined, epoch: bigint | undefined) => void;
	/** Mark a broadcast handle served through a route claiming a shorter prefix: it lists nothing. */
	stampUnlisted: (target: BroadcastConsumer) => void;
	/** Whether a broadcast handle was {@link stampUnlisted marked unlisted}. */
	unlisted: (target: BroadcastConsumer) => boolean;
	/**
	 * End a broadcast consumed from a session for good, whichever handles still hold it: the
	 * session's end, where {@link BroadcastConsumer.close} only releases one handle.
	 */
	endBroadcast: (target: BroadcastConsumer) => void;
}

/** Filled in by each owning module as it loads. */
export const hooks = {} as Hooks;

/** The Spread Hash's offset basis, which lite-06 and earlier rank by. */
const SPREAD_BASIS = 0x420c0decb00bn;

/** FNV-1a 64 from `basis` of `path`, then `bytes`. */
function fnv(path: string, bytes: Iterable<number>, basis = SPREAD_BASIS): bigint {
	const prime = 0x100000001b3n;
	let hash = basis;
	for (const byte of new TextEncoder().encode(path)) {
		hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * prime);
	}
	for (const byte of bytes) {
		hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * prime);
	}
	return hash;
}

/**
 * Spreads a pool's identities across paths: FNV-1a 64 of `path` then the identity's UTF-8.
 * Keyed on the requested path so a pool advertising one prefix shares its paths, and every
 * node agrees, since the identity reads the same everywhere. Mirrors `identity_key` in
 * `rs/moq-net`.
 */
export function spreadHash(path: string, identity: string): bigint {
	return fnv(path, new TextEncoder().encode(identity));
}

/**
 * The draft's Rendezvous Hash: standard FNV-1a 64 of `path` then the identity's UTF-8, which
 * spreads a pool's lite-07 claims across paths the same on every node. Mirrors `rendezvous` in
 * `rs/moq-net`.
 */
function rendezvousHash(path: string, identity: string): bigint {
	return fnv(path, new TextEncoder().encode(identity), 0xcbf29ce484222325n);
}

/** Rank the candidates filed at each covering prefix, newest first, through {@link bestOfTier}. */
export function mostSpecific<T>(
	path: Path.Valid,
	candidates: (prefix: Path.Valid) => Iterable<T>,
	advertised: (candidate: T) => Advertised,
): T | undefined {
	const filed: Filed<T>[] = [];
	let depth = Path.parts(path).length;
	for (const prefix of coveringPrefixes(path)) {
		let order = 0;
		for (const candidate of candidates(prefix)) {
			const { ref, route } = advertised(candidate);
			filed.push({ prefix, depth, order: order++, arrival: arrival(ref), candidate, route });
		}
		depth--;
	}
	return bestOfTier(path, filed)?.candidate;
}

/** Covering prefixes, most specific first, including the empty root. */
export function* coveringPrefixes(path: Path.Valid): Generator<Path.Valid> {
	const segments = Path.parts(path);
	let end = path.length;
	for (let i = segments.length; ; i--) {
		yield path.slice(0, end) as Path.Valid;
		if (i === 0) return;
		// Drop the last segment and the `/` before it, if any.
		end = Math.max(end - segments[i - 1].length - 1, 0);
	}
}

/** Index a fixed set of scopes for claims at, above or below each one. */
export function overlapping<T extends object>(scopes: ReadonlyMap<Path.Valid, T>) {
	const below = new Map<Path.Valid, T[]>();
	for (const [path, value] of scopes) {
		for (const prefix of coveringPrefixes(path)) {
			if (prefix === path) continue;
			const nested = below.get(prefix);
			if (nested) nested.push(value);
			else below.set(prefix, [value]);
		}
	}
	return function* (path: Path.Valid) {
		for (const prefix of coveringPrefixes(path)) {
			const value = scopes.get(prefix);
			if (value) yield value;
		}
		yield* below.get(path) ?? [];
	};
}

/**
 * Whether `route` at `prefix` is superseded among `others`: one of them carries its identity at
 * a higher epoch at the same prefix. An older incarnation of an identity is never eligible,
 * however cheap, since its publisher was replaced.
 */
export function superseded(route: WireRoute, others: Iterable<WireRoute>): boolean {
	return new Epochs(others).supersedes(route);
}

/**
 * The highest epoch each identity reaches among a set of routes, per claim: a claim is its prefix
 * and how far above it was shown, so a broader claim shown at a prefix is another claim than the
 * one made there, and its epoch supersedes nothing of it. Built in one pass so ranking N routes
 * stays linear. Only epochs above 0 are kept, since nothing is below 0: the common case, where
 * every identity announces epoch 0, stores nothing. Mirrors `Epochs` in rs/moq-net, whose routes
 * are all of one prefix here.
 */
class Epochs {
	readonly #highest = new Map<Identity.Valid | undefined, Map<bigint, bigint>>();
	readonly #claim: (route: WireRoute) => bigint;

	/** `claim` names each route's claim among `routes`: its Above, for routes all of one prefix. */
	constructor(routes: Iterable<WireRoute>, claim: (route: WireRoute) => bigint = (route) => route.above ?? 0n) {
		this.#claim = claim;
		for (const route of routes) {
			const epoch = route.epoch ?? 0n;
			if (epoch === 0n) continue;
			let claims = this.#highest.get(route.identity);
			if (!claims) {
				claims = new Map();
				this.#highest.set(route.identity, claims);
			}
			const highest = claims.get(claim(route));
			if (highest === undefined || epoch > highest) claims.set(claim(route), epoch);
		}
	}

	/** Whether a route carries `route`'s identity at a higher epoch on the same claim. */
	supersedes(route: WireRoute): boolean {
		const highest = this.#highest.get(route.identity)?.get(this.#claim(route));
		return highest !== undefined && highest > (route.epoch ?? 0n);
	}
}

/**
 * Prefer a route that is available (not held), then one that is not draining (a peer that sent
 * GOAWAY), which still reaches its origin, then the highest priority on its path, then identified
 * publishers, then lower static cost.
 */
export function compareRoutes(a: WireRoute, b: WireRoute): number {
	const held = (route: WireRoute) => Number(route.available === false);
	const draining = (route: WireRoute) => Number(route.draining ?? false);
	return (
		held(a) - held(b) ||
		draining(a) - draining(b) ||
		(b.priority ?? 0) - (a.priority ?? 0) ||
		Number(isAnonymous(a)) - Number(isAnonymous(b)) ||
		(a.cost < b.cost ? -1 : a.cost > b.cost ? 1 : 0)
	);
}

/**
 * Order two claims of one tier resolving `path`, each filed at its `prefix`: by preference, hop
 * count, then one filed at `path` itself, then, keyed on `path` whatever each claim's filing, the
 * rendezvous hash of a lite-07 claim's identity or the spread hash of a named one. The hashes only
 * spread a pool over a prefix's paths, as `route_order` in rs/moq-net does. Any other tie breaks by
 * {@link compareTie}.
 */
export function compareTier(
	path: Path.Valid,
	a: { readonly prefix: Path.Valid; readonly route: WireRoute },
	b: { readonly prefix: Path.Valid; readonly route: WireRoute },
): number {
	const order = compareRoutes(a.route, b.route) || routeHops(a.route) - routeHops(b.route);
	if (order !== 0) return order;
	// A claim filed at the path itself skips the hash and ranks first, as a route entered here at
	// the path does in Rust; two of them tie, for the newest to win.
	const exact = Number(b.prefix === path) - Number(a.prefix === path);
	if (exact !== 0 || a.prefix === path) return exact;
	const [ka, kb] = [routeKey(path, a.route), routeKey(path, b.route)];
	return ka < kb ? -1 : ka > kb ? 1 : 0;
}

/** The hops a route ranks by: a lite-07 claim counts as the one hop to the peer that sent it. */
export function routeHops(route: WireRoute): number {
	return route.claimed ? 1 : route.hops.length;
}

/** The hash a route ranks by beneath its prefix, each route keyed on its own: a lite-07 claim by
 * the rendezvous hash of its identity, a named identity by its spread hash, and one a session
 * minted by none, since no other node shares it. As `route_order` in rs/moq-net. */
export function routeKey(path: Path.Valid, route: WireRoute): bigint {
	const identity = route.identity;
	if (route.claimed) return rendezvousHash(path, identity ? Identity.text(identity) : "");
	if (identity !== undefined && Identity.isMinted(identity)) return 0n;
	return spreadHash(path, identity ? Identity.text(identity) : "");
}
