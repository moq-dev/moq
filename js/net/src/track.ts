/**
 * Track role handles: a live stream of groups within a broadcast.
 *
 * @module
 */

import { Duration, Instant, now, sleepUntil } from "@moq/clock";
import { type Dispose, type GetPromise, type Getter, Once, Signal } from "@moq/signals";
import type { Audience } from "./bandwidth.ts";
import * as cache from "./cache.ts";
import { Delivered } from "./delivered.ts";
import { type Change, type Edit, type Held as HeldRange, Prefs, Subscriptions } from "./demand.ts";
import { DropSet, Runs } from "./drops.ts";
import {
	Dropped,
	NotFound,
	ProtocolViolation,
	Skipped,
	StreamCode,
	StreamError,
	TimestampMismatch,
	toStreamCode,
} from "./error.ts";
import { Expirations } from "./expirations.ts";
import { type Asker, FillState, type Lookup, type Requests, requestsOf } from "./fill.ts";
import type { Info as FrameInfo, Producer as FrameProducer } from "./frame.ts";
import { checkHeaderSize, type Frame, type Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import type { MessageLocation } from "./ietf/parameters.ts";
import type { IetfVersion } from "./ietf/version.ts";
import {
	type Ask,
	after,
	type Coverage,
	cutRun,
	type Dispositions,
	type DropRun,
	dropAt,
	dropHole,
	type Expiry,
	type FillStarts,
	type Flights,
	type FoldTerms,
	finalKey,
	groupBounds,
	type Held,
	type Hole,
	holeError,
	holeOf,
	hooks,
	insertDrop,
	insertDrops,
	insertRun,
	type KeptRead,
	type Land,
	type Latest,
	LegacyDrop,
	mergeRuns,
	NO_MAX_DELAY,
	namedSettled,
	type Oldest,
	type Opening,
	type ReadCursor,
	type Recv,
	type ResumeSource,
	type Run,
	removeRun,
	runGaps,
	runsFrom,
	type SkipRunCursor,
	type SkipsSeenState,
	type StagedTrack,
	sameHole,
	settled,
	settles,
	skipHole,
	staleHole,
	subtractRuns,
	type TrackRequestOptions,
	type Within,
	wireMillis,
} from "./internal.ts";
import { grace, Ledger, MAX_RUNS } from "./ledger.ts";
import { Queue } from "./queue.ts";
import { rescale } from "./rescale.ts";
import { floorAt, Timescale, type Timestamp } from "./time.ts";
import { checkKey, max, min, UNBOUNDED } from "./util/key.ts";
import { checkName } from "./util/utf8.ts";
import {
	Budget,
	bounded,
	type Containing,
	type Found,
	foundFrom,
	type Holdings,
	isLatest,
	joinsLive,
	liveStart,
	placedAsTimes,
	rangesEnd,
	rangesOf,
	rangesPolicy,
	sameSpans,
	UNHELD,
	Window,
	wireHeld,
	wireSpan,
} from "./window.ts";
import { type Broadcast as BroadcastWire, registerTrackConsumer } from "./wire.ts";

// Exact fill-drop records a track keeps before joining them into one span. Matches the Rust cap.
const MAX_FILL_DROPS = 64;

export { FillGroups, Requests } from "./fill.ts";
export { rescale, rescaleIn } from "./rescale.ts";

// The group a non-blocking read takes, skipping drops and throwing the track's error;
// `undefined` when nothing is deliverable now.
function taken(read: () => Recv): GroupConsumer | undefined {
	for (;;) {
		const recv = read();
		if (recv.kind === "group") return recv.group;
		if (recv.kind === "error") throw recv.error;
		if (recv.kind !== "drop") return undefined;
	}
}

/** What {@link Ordered.nextItem} returns next. Mirrors the Rust `track::Item`. */
export type Item =
	/** A group, with a higher key than any group or gap returned before. */
	| {
			/** A group to read. */
			kind: "group";
			/** The group, with a higher key than any group or gap returned before. */
			group: GroupConsumer;
	  }
	/**
	 * Groups `[start, end)` this reader gave up on, which it will not return, with what a read of
	 * them would have ended with. `group` is absent, so `item?.group` reads a group or nothing.
	 * `landed` is when the latest of those groups landed here, undefined when none did or the cache
	 * has since evicted it: a reader timing arrivals learns when what it never read came in, such
	 * as a join's backlog skipped as stale.
	 */
	| {
			/** Groups this reader gave up on. */
			kind: "gap";
			/** The first skipped group key. */
			start: bigint;
			/** The group key after the last skipped one. */
			end: bigint;
			/** What a read of the skipped groups would have ended with. */
			error: Error;
			/** When the latest skipped group landed here; undefined when none did or the cache evicted it. */
			landed?: Instant;
			/** Always absent, so `item?.group` reads a group or nothing. */
			group?: never;
	  };

/** A run of group keys `[start, end)` the publisher declared skipped. */
export interface Skip {
	/** The first skipped group key (inclusive). */
	start: bigint;
	/** One past the last skipped group key (exclusive). */
	end: bigint;
}

// What an ordered skip read found: a skip run, or idle/done.
type SkipRecv = ({ kind: "skip" } & Skip) | { kind: "idle" } | { kind: "done" };

// Shared queue and bounded reported-run set for {@link Ordered.nextSkip}, decoupled from
// `#reported`/`#floor` so late skips overriding earlier gaps are still reported.
class SkipQueue {
	queued: Run[] = [];
	reported = new Runs<Run>(() => true);

	queue(start: bigint, end: bigint, spanStart: bigint, spanEnd: bigint, placed: Run[]): void {
		const from = max(start, spanStart);
		const to = min(end, spanEnd);
		if (from >= to) return;
		for (const part of intersect(placed, from, to)) {
			for (const fresh of runGaps(this.reported.overlapping(part.start, part.end), part.start, part.end)) {
				insertRun(this.queued, fresh.start, fresh.end);
			}
		}
	}

	pop(): Run | undefined {
		const run = this.queued.shift();
		if (!run) return undefined;
		this.reported.set(run.start, run.end, { start: run.start, end: run.end });
		if (this.reported.size > MAX_RUNS) {
			this.reported.clear(this.reported.all.slice(0, this.reported.size - MAX_RUNS));
		}
		return run;
	}
}

// Opt-in skip-run cursor for a plain subscriber. Mirrors the Rust `SkipSource::Plain`.
class PlainSkipCursor extends SkipQueue {
	seen = 0;
	scanned?: { start: bigint; end?: bigint; revision: number; final?: bigint };
}

// Opt-in skip-run cursor for a front/resumed subscriber. Mirrors the Rust `SkipSource::Resume`.
class ResumeSkipCursor extends SkipQueue implements SkipRunCursor {
	routeSeen = 0;
	frontView?: string;
	copies = new WeakMap<Subscriber, SkipsSeenState>();
}

// What an ordered read found: an item, or the same idle, end, and error as a group read.
type ItemRecv = Item | { kind: "idle" } | { kind: "done" } | { kind: "error"; error: Error };

// The unset priority, the midpoint of the signed range: moq-lite carries it as 128 and
// moq-transport as 127, one urgency on both.
const DEFAULT_PRIORITY = 0;

// The errors this cache closes a group with when it evicts it unfinished: an aged-out group,
// not a failed one. Mirrors Rust's cache-policy aborts in `group::Handle::commit_abort`.
const EVICTED = new WeakSet<Error>();

// Whether `successor`'s copy failed: closed with an error other than its eviction from this
// cache. Read from the copy, since a reader's own verdict (an eviction's gap, a stale group)
// says nothing about whether the group arrived.
function failed(successor: Successor): boolean {
	const abort = successor.fate();
	return abort !== undefined && !EVICTED.has(abort);
}

// A shed mirror still marks the cached live edge until a reader takes it. It is only a failure
// once handed out, when the reader can board a flight or report the eviction.
function failedGroup(group: GroupConsumer): Error | undefined {
	const failure = hooks.groupFailed(group);
	return failure !== undefined && hooks.groupShed(group) ? undefined : failure;
}

/**
 * A position within a track: a group's key and a frame's index inside it.
 *
 * As a track's end it is exclusive: `{ group: 90, frame: 0 }` ends before group 90, and
 * `{ group: 89, frame: 5 }` ends group 89 after its frames 0 to 4. Mirrors the Rust
 * `track::Position`.
 */
export interface Position {
	/** The group's sequence number within the track. */
	group: bigint;
	/** The frame's index within that group. */
	frame: number;
}

/**
 * How a track's frames are compressed, mirroring the Rust `track::Compression`: `"deflate"` makes
 * each group one DEFLATE stream (draft-lcurley-moq-flate), which suits small, repetitive frames
 * like JSON.
 */
export type Compression = "none" | "deflate";

/**
 * A track's immutable publisher properties, fixed for the lifetime of the track.
 *
 * A producer declares these once from an {@link InfoInit} (when created);
 * a consumer awaits them via {@link Subscriber.info}
 * (resolved from the wire TRACK_INFO on lite-05+). They map 1:1 onto TRACK_INFO.
 */
export interface Info {
	/** How frame payloads are compressed per group on lite-07; other sessions receive plain frames. */
	compression: Compression;
	/**
	 * Units per second for this track's frame timestamps, or `null` for a scale-less (untimed)
	 * track, whose frames carry no time: each one's timestamp is {@link Timestamp.unscaled} at
	 * its group's key.
	 *
	 * A timed track declares its scale, such as {@link Timescale | Timescale.MILLI}, or
	 * {@link Timescale | Timescale.MICRO} for media that needs sub-millisecond timing. Reported in
	 * TRACK_INFO on Lite05+ and as the ID_TIMESCALE (0x40B70) property on moq-transport. A track
	 * received without one (moq-lite before Lite05, or moq-transport without ID_TIMESCALE) is untimed,
	 * and stays untimed when served onward.
	 */
	timescale: Timescale | null;
	/**
	 * Publisher Max Age: how long, in milliseconds, a superseded group stays fresh, or `null` for
	 * no publisher limit. It is stale once either clock reaches the budget: the wall-clock time
	 * since its successor arrived at this hop, or how far its end (for a whole group) or the
	 * lowest known timestamp above it trails the live edge. The newest group is never stale.
	 * An untimed track is judged by the wall clock alone. Reported in TRACK_INFO (Lite05+) so
	 * relays re-serve with the same bound. A track received without one has no limit. Zero
	 * serves only the live edge.
	 * This clamps each subscriber budget. A freshness bound, not retention: a hop's cache bounds
	 * the bytes it keeps with its own window.
	 */
	maxAge: Duration | null;
	/** Tie-break priority between subscriptions of equal subscriber priority (`-128..=127`, higher first). */
	priority: number;
	/** When a reader asks for a new group: on a live join, on a {@link Subscriber.refresh}, or both. See {@link Refresh}. */
	refresh: Refresh;
	/** The original moq-transport publisher's draft. @internal */
	ietf?: IetfVersion;
}

/**
 * When a reader of a track asks its publisher for a new group, which TRACK_INFO carries on
 * lite-07. Mirrors the Rust `track::Refresh`.
 *
 * A track opting in starts each group with an independent frame (a snapshot or a keyframe)
 * that the frames after it build on, so a new group is something the publisher can make on
 * request. A request asks for a group starting past the newest one; every hop judges it
 * against its own cache, which holds the same group, and requests made while one is pending
 * coalesce into it. The reader still receives the cached group while the new one is pending.
 *
 * A live join asks when the newest group outweighs {@link Refresh.ratio} (any join without one).
 * {@link Subscriber.refresh} asks regardless of the ratio on a track with an {@link Refresh.interval},
 * and like a join otherwise. Either request waits out the interval: it takes effect only once
 * the newest group arrived at least that long ago, so the interval caps how often the
 * publisher makes groups however many readers ask. A track with no group asks for its first at
 * once. Both `null` (the default) asks for nothing.
 */
export interface Refresh {
	/**
	 * How many times its first frame a group's later bytes may grow before a live join asks for
	 * a new group, or `null` to judge no ratio: then any join asks, if the track sets an interval.
	 * `0` asks on any join once a delta follows the first frame. An integer in `0..2^32`.
	 */
	ratio: number | null;
	/**
	 * How long after the newest group arrived a request may ask for another, or `null` for at
	 * once. Measured on each hop's own clock from when the group reached it (or, at the
	 * publisher, was created), as {@link Info.maxAge} expiry measures it. A request made sooner
	 * waits until then. Carried as milliseconds like {@link Info.maxAge}.
	 */
	interval: Duration | null;
}

/**
 * What an author supplies to create a track: any {@link Info} field. `compression` defaults to
 * `"none"`, `timescale` to `null`, `refresh` to never, `priority` to `0`, and `maxAge` to
 * zero. A received {@link Info} serves onward unchanged.
 */
export interface InfoInit extends Partial<Omit<Info, "refresh">> {
	/**
	 * When a reader asks for a new group; see {@link Info.refresh}. An omitted field is `null`.
	 * The interval is rounded up to a whole millisecond like {@link maxAge}.
	 */
	refresh?: Partial<Refresh>;
	/**
	 * The publisher max age; see {@link Info.maxAge}. Omitted is zero, so readers get only the
	 * live edge; `null` sets no publisher limit (the wire omits it). A track whose readers reach
	 * back for superseded groups sets it explicitly. Rounded up to a whole millisecond; a
	 * negative or non-finite value, or one past `Number.MAX_SAFE_INTEGER`, is refused.
	 */
	maxAge?: Duration | null;
}

/**
 * Resolve an author's {@link InfoInit} into the {@link Info} a producer commits, validating each field.
 * @internal
 */
export function authoredInfo(init: InfoInit = {}): Info {
	if (init.compression !== undefined && init.compression !== "none" && init.compression !== "deflate")
		throw new TypeError(`unknown compression: ${init.compression}`);
	const maxAge = init.maxAge === undefined ? Duration.ZERO : init.maxAge;
	return {
		compression: init.compression ?? "none",
		timescale: init.timescale == null ? null : Timescale(init.timescale),
		maxAge: maxAge === null ? null : wireMillis("maxAge", maxAge),
		priority: priorityValue(init.priority ?? DEFAULT_PRIORITY),
		refresh: authoredRefresh(init.refresh),
		...(init.ietf === undefined ? {} : { ietf: init.ietf }),
	};
}

function sameInfo(a: Info, b: Info): boolean {
	return (
		a.compression === b.compression &&
		a.timescale === b.timescale &&
		a.priority === b.priority &&
		(a.maxAge === null ? b.maxAge === null : b.maxAge !== null && a.maxAge.eq(b.maxAge)) &&
		a.refresh.ratio === b.refresh.ratio &&
		(a.refresh.interval === null
			? b.refresh.interval === null
			: b.refresh.interval !== null && a.refresh.interval.eq(b.refresh.interval)) &&
		a.ietf === b.ietf
	);
}

function priorityValue(value: number): number {
	if (!Number.isInteger(value) || value < -128 || value > 127) {
		throw new RangeError(`priority must be an integer in -128..=127: ${value}`);
	}
	return value;
}

function authoredRefresh(init: Partial<Refresh> = {}): Refresh {
	const ratio = init.ratio ?? null;
	if (ratio !== null && (!Number.isInteger(ratio) || ratio < 0 || ratio > 0xffff_ffff)) {
		throw new RangeError(`refresh ratio must be an integer in 0..2^32: ${ratio}`);
	}
	const interval = init.interval == null ? null : wireMillis("refresh interval", init.interval);
	return { ratio, interval };
}

// Whether a track asks for new groups at all.
function refreshes(refresh: Refresh): boolean {
	return refresh.ratio !== null || refresh.interval !== null;
}

/** An explicitly included or excluded group key. @internal */
export type Bound = { included: bigint; excluded?: never } | { excluded: bigint; included?: never };

/** Group limits for {@link Subscriber.withRange}; an omitted endpoint is unbounded. @internal */
export interface Groups {
	/** The first group boundary. */
	start?: Bound;
	/** The last group boundary. */
	end?: Bound;
}

/**
 * A span of a track to deliver: from where {@link Range.start} places it through the group
 * containing `end`, a time in the track's timescale (a bare group start on a track without one).
 * Mirrors the Rust `Range`.
 *
 * Every range names whole groups: a subscription always starts at a group's first frame, since a
 * group is the unit of decodability, and an end includes its group. `{ start: 2n, end: 6n }`
 * delivers every group from the one containing time 2 through the one containing time 6. An end
 * before a time start is empty. Each end resolves at the hop that serves it, once, when the range
 * is placed.
 *
 * Each range carries its own priority and group order, so one subscription can ask for the live
 * edge urgently and backfill history in the background. Changing only those on a range already
 * live keeps where it started, both here and upstream.
 */
export interface Range {
	/** Where delivery starts; see {@link Start}. Omitted for the oldest group. */
	start?: Start;
	/** Where delivery stops, as a time including its group, or onward when omitted. */
	end?: bigint;
	/**
	 * Delivery priority relative to this session's other ranges (`-128..=127`, higher first).
	 * Defaults to `0`.
	 *
	 * A group several ranges ask for goes out at the highest of their priorities. moq-lite before
	 * 07 and moq-transport carry one priority per subscription: the highest among its ranges.
	 */
	priority?: number;
	/**
	 * Which of this range's groups comes first, as the publisher sends them. Defaults to
	 * `"descending"`. {@link Subscriber.recvGroup} returns the groups it holds in the order of its
	 * most urgent ranges: newest first if any range at the highest priority asks for it.
	 *
	 * Carried by moq-lite 07 and moq-transport (fixed at subscribe time there, which takes the order
	 * of the most urgent ranges); older moq-lite versions are served newest first whatever this
	 * says. A relay serving ranges of both orders at one priority from one upstream subscription asks
	 * newest first, keeping its live subscribers fresh, and still serves each subscriber in its own
	 * order.
	 */
	order?: Order;
}

/**
 * Where a {@link Range} starts, the `Start` Anchor on the moq-lite wire. Mirrors the Rust `Start`:
 *
 * - omitted, the oldest group the publisher still holds: a floor for history, whose groups are
 *   delivered in full, bounded only by how long the publisher keeps them ({@link Info.maxAge}).
 * - a time, the group containing it: the newest one starting at or before it, unless that group
 *   ended whole at or before the time ({@link GroupProducer.finishAt}): a time past a whole group's
 *   span lies in a pause no group contains, so the range starts at the next group. A floor for
 *   history, like an omitted start: its groups never go stale. A time resolves at the hop that
 *   serves it, from the starts of the groups it holds. When none does, a hop whose fill handler
 *   serves its history asks it for the group containing the time (see {@link FillGroups.floor}),
 *   reading nothing until it answers; otherwise, or when the handler can't tell, it reaches back to
 *   the oldest group. While no group is held at all it waits for one, reading only the groups from
 *   its time meanwhile. A relay copy that can't tell which group contains a time asks its upstream
 *   and waits for the answer.
 * - `{ live }`, a live join, reaching back over every group still within `max` of the live edge,
 *   that waits for a missing or unfinished group until it falls `max` behind it; see {@link Live}.
 */
export type Start =
	| bigint
	| {
			/** A live join and its staleness bound; see {@link Live}. */
			live: Live;
	  };

/**
 * A live join: how far behind the live edge its groups are worth waiting for. Mirrors the fields of
 * the Rust `Start::Live`. Each is rounded up to a whole
 * millisecond, as the wire carries it; a negative or non-finite one, or one past
 * `Number.MAX_SAFE_INTEGER` milliseconds after rounding, is refused. moq-lite before 07 and
 * moq-transport cannot carry a live join, so it goes out as an omitted start there, under the one
 * subscription-wide max age those wires carry instead.
 *
 * Only a group reached through a live join alone can go stale, and one with something to read is
 * delivered however stale. A group several ranges cover takes
 * the largest `max` among them, and never goes stale while any history range covers it.
 */
export interface Live {
	/**
	 * Deprecated and ignored: {@link max} alone decides which groups a live join delivers, so set
	 * `null`. A `max` of zero joins at the latest group, and a reader that must keep every group from
	 * there on joins with it, then moves to a time start once that group is known.
	 */
	min: Duration | null;
	/**
	 * How long a superseded group is worth waiting for, measured from the live edge by the same
	 * two clocks as {@link Info.maxAge}: once its successor arrived this long ago, or once its end
	 * (for a whole group), else the lowest known timestamp above it, trails the live edge this far.
	 *
	 * A group is skipped only to avoid blocking on data that is not here, never when it can be read
	 * now: every group that landed since the join is delivered, and every frame of it that arrived,
	 * however far newer ones ran ahead, unless it is past the publisher's {@link Info.maxAge} or
	 * evicted from the cache.
	 *
	 * Omitted means `0`, joining at the latest group and never waiting once a newer one is here,
	 * timed or not; `null` sets no subscriber limit, joining at the oldest group, so the publisher's
	 * {@link Info.maxAge} alone bounds it. A larger budget joins at the oldest group still within it,
	 * tolerates that much reordering before giving up, and never adds delay. Read in order, see
	 * {@link Ordered} for where a long one can block.
	 *
	 * Widening `max` on a range already live, with {@link Subscriber.update}, brings the groups skipped
	 * that the wider one reaches. Enforced at both ends: a session publishing to a peer skips what
	 * the most tolerant subscriber's budget convicts, since a superseded group on the wire delays a
	 * newer one, and each subscriber applies its own again to what it waits for.
	 */
	max?: Duration | null;
}

/**
 * Per-subscription options, requested when a subscription opens and adjustable later via
 * {@link Subscriber.update}. Mirrors the Rust `Subscription`.
 * The obsolete `delay`, `maxAge`, and `maxDelay` fields are refused at runtime: a live range's
 * {@link Live.max} replaces them.
 */
export interface Subscription {
	/**
	 * The spans of the track to deliver; see {@link Range}.
	 *
	 * Defaults to one range from `{ live: { min: null, max: Duration.ZERO } }`: the latest group, then
	 * each one that arrives, never waiting on a group once a newer one is here. An empty list asks for
	 * nothing. A range whose start is a time or omitted is history, delivered in full; a live join
	 * gives up a group it would have to wait for past its {@link Live.max}. A read whose ranges all end finishes once nothing in them is left to deliver,
	 * as in Rust, while one left open follows the live edge.
	 *
	 * A request to the publisher, aggregated across every live subscriber as the union of their
	 * ranges, and this subscriber's read filter: it reads only the groups its own ranges cover,
	 * whatever another subscriber widens the union to.
	 */
	ranges?: Range[];
	/**
	 * The group each live join among {@link ranges} was already placed at, by its index there: a
	 * route switch asks a new copy for a join an earlier copy placed, which starts at that group as a
	 * time start would and still goes stale past its max. moq-lite-07 carries
	 * one as a `Joined` start; older wires as a time start under the one max age, which takes its
	 * max. Mirrors the Rust `Subscription::placed`.
	 * @internal
	 */
	placed?: ReadonlyMap<number, bigint>;
}

/**
 * Which of a subscription's groups comes first, as the publisher sends its pending groups and
 * {@link Subscriber.recvGroup} hands out the groups it holds: `"descending"` (newest first, so
 * congestion sheds the backlog rather than the live edge) or `"ascending"` (oldest first, draining
 * a backlog in sequence order).
 *
 * An order only: it never decides whether a group is delivered. A history range
 * delivers every group it covers, and a live join every one that lands from where it joined, unless
 * the read would have to wait for it past its {@link Live.max}. An ascending subscriber that wants a
 * backlog from before it joined drains it from a history range or a `max` that covers it.
 */
export type Order = "ascending" | "descending";

/** Constructors for {@link Subscription}. */
export const Subscription: {
	/**
	 * The default subscription, used when none is passed: one range joining at the latest group at
	 * priority `0`, newest first, which never waits on a superseded group. Mirrors the Rust
	 * `Subscription::default()`.
	 */
	default(): Subscription;
} = {
	default: () => ({ ranges: [latest()] }),
};

// The default range: a live join at the latest group that never waits on a superseded one.
// Mirrors the Rust `Start::LATEST`.
function latest(): Range {
	return { start: liveStart(0) };
}

// Materialize the defaults at the model boundary so every layer observes a complete
// subscription rather than interpreting an omitted field differently.
function subscriptionDefaults(subscription: Subscription = Subscription.default()): Subscription {
	if ("delay" in subscription || "maxAge" in subscription || "maxDelay" in subscription) {
		throw new TypeError("Subscription delay, maxAge, and maxDelay are unsupported; use a live range's max");
	}
	if ("groups" in subscription) throw new TypeError("Subscription groups is unsupported; use ranges");
	// Refused rather than ignored, so a caller still setting them learns they moved onto each range.
	if ("priority" in subscription || "order" in subscription)
		throw new TypeError("Subscription priority and order are unsupported; set them on each range");
	const out: Subscription = {
		ranges: subscription.ranges === undefined ? [latest()] : rangesOf(subscription.ranges),
	};
	if (subscription.placed !== undefined && subscription.placed.size > 0) out.placed = subscription.placed;
	return out;
}

/**
 * A request for a track, delivered to the publisher by its broadcast.
 *
 * Created internally by the broadcast when a subscription (or info lookup) needs a track
 * served; answer it with {@link accept} or {@link reject}.
 */
export class Request {
	/** The requested track name. */
	readonly name: string;
	/** Whether it asks for the track's metadata copy, each frame's header alone, rather than its payload. */
	readonly meta: boolean;

	#producer: Producer;
	#pending: Set<Request>;
	#renew?: () => boolean;
	#handlers = new Set<Requests>();
	// Count a handler across renewal, so outgoing handlers never settle unclaimed history.
	#bridge?: Requests;
	#lookups?: TrackRequestOptions["lookups"];

	private constructor(options: TrackRequestOptions) {
		this.name = options.name;
		this.meta = options.meta ?? false;
		this.#producer = options.producer;
		this.#pending = options.pending;
		this.#renew = options.renew;
		if (this.#renew && hooks.acceptedInfo(this.#producer)) this.#bridge = this.#producer.requests();
		this.#lookups = options.lookups;
		this.#pending.add(this);
	}

	static {
		hooks.failRequest = (request, err) => request.#fail(err);
		hooks.dropRequest = (request) => request.#drop();
		hooks.queuedRequestProducer = (request) => request.#producer;
		hooks.makeRequest = (options) => new Request(options);
		hooks.claimRequest = (request, application) => {
			hooks.onTrackIdle(request.#producer);
			if (application && request.#lookups) request.#lookups.opened = false;
			if (!application) request.#renew = undefined;
		};
		hooks.stageRequest = (request, info) => request.#stage(info);
		hooks.requestConflicts = (request, info) => {
			const accepted = hooks.acceptedInfo(request.#producer);
			return accepted !== undefined && !sameInfo(accepted, info);
		};
		hooks.keepRequest = (request) => {
			if (request.#lookups) request.#lookups.opened = false;
		};
	}

	/** Open fill service before accepting, keeping unresolved history and queued fills across renewal. */
	requests(): Requests {
		if (!this.#pending.has(this)) throw new Error("track request already answered");
		return hooks.requestFills(this.#producer, this.#handlers);
	}

	/** Watch the subscribers and info lookups waiting for this request. */
	demand(): Demand {
		return this.#producer.demand();
	}

	/**
	 * The aggregate subscription requested for this track, one-shot fetches included except those
	 * reading only history the track already reached.
	 */
	get subscription(): Readonly<Subscription> {
		return hooks.requested(this.#producer).peek() ?? subscriptionDefaults();
	}

	/** The subscriber's priority for this track: the highest any range asks. */
	get priority(): number {
		return rangesPolicy(this.subscription?.ranges ?? []).priority;
	}

	/**
	 * Accept the request, committing the track's immutable {@link Info}; an omitted `maxAge` is
	 * zero, the live edge only. Throws, rejecting the request, if `info` is invalid.
	 */
	accept(info: InfoInit = {}): Producer {
		return this.#stage(info).commit();
	}

	#stage(info: InfoInit): StagedTrack {
		if (!this.#pending.delete(this) && hooks.trackReleased(this.#producer).peek() === undefined)
			throw new Error("track request already answered");
		const producer = this.#producer;
		return {
			producer,
			commit: () => {
				try {
					const resolved = authoredInfo(info);
					const accepted = hooks.acceptedInfo(producer);
					if (accepted !== undefined && !sameInfo(accepted, resolved)) {
						throw new StreamError(StreamCode.MalformedTrack, {
							message: `track ${this.name} info changed on renewal`,
						});
					}
					if (accepted === undefined) producer.accept(resolved);
					return this.#renew ? hooks.serveTrack(producer, this.#renew, this.#handlers) : producer;
				} catch (err) {
					// Refused, so its subscribers see the error instead of waiting on an open request.
					this.#fail(err instanceof Error ? err : new Error(String(err)));
					throw err;
				} finally {
					this.#bridge?.close();
					this.#bridge = undefined;
				}
			},
		};
	}

	/**
	 * Reject the request with the error its subscribers receive. `NotFound` says the broadcast has
	 * no track of this name, so a session offering the name as another kind, such as a datagram
	 * track, may answer with that instead.
	 */
	reject(err: Error): void {
		if (this.#pending.has(this)) this.#fail(err);
	}

	#fail(err: Error): void {
		this.#pending.delete(this);
		// The one place a refusal's error is read, so every lookup, local or relayed, reports
		// absence the same way.
		if (err instanceof StreamError && err.code === StreamCode.NotFound) hooks.absentTrack(this.#producer, err);
		else hooks.abortTrack(this.#producer, err);
		this.#bridge?.close();
		this.#bridge = undefined;
		for (const handler of this.#handlers) handler.close();
	}

	#drop(): void {
		if (!this.#pending.delete(this)) return;
		hooks.onTrackIdle(this.#producer);
		this.#bridge?.close();
		this.#bridge = undefined;
		for (const handler of this.#handlers) handler.close();
		this.#producer.close();
	}
}

/** Options for {@link Consumer.info}. */
export interface InfoOptions {
	/** Abandons the lookup, rejecting with the signal's reason; aborting after it resolves has no effect. */
	signal?: AbortSignal;
}

/** Options for {@link Subscriber.refresh}. */
export interface RefreshOptions {
	/**
	 * Withdraws this caller's request if it is not sent yet, rejecting with the signal's reason.
	 * An already-aborted signal rejects before anything is asked, and aborting after it resolves
	 * has no effect.
	 */
	signal?: AbortSignal;
}

/** Options for {@link Consumer.fetchGroup}. */
export interface FetchGroupOptions {
	/** Delivery priority for the fetch stream. Defaults to `0`. */
	priority?: number;

	/**
	 * Abandons this fetch, rejecting with the signal's reason. Concurrent fetches of the same
	 * group share one stream, cancelled only once every caller has left. An already-aborted
	 * signal rejects before anything is sent, and aborting after the group resolves has no
	 * effect; close the group instead.
	 */
	signal?: AbortSignal;

	/**
	 * Fetch only the first `frameLimit` frames, which the returned group ends after. A positive
	 * integer; defaults to the whole group.
	 *
	 * A source that serves part of a group sends no more than this, so reading a video group's
	 * keyframe alone never downloads the frames after it. An older one sends the whole group.
	 */
	frameLimit?: number;
}

/**
 * A lazy handle to a track on a consumed broadcast.
 *
 * @public
 */
export class Consumer {
	/** The track name. */
	readonly name: string;

	#broadcast: BroadcastWire;

	private constructor(name: string, broadcast: BroadcastWire) {
		this.name = name;
		this.#broadcast = broadcast;
	}

	static {
		registerTrackConsumer((name, broadcast) => new Consumer(name, broadcast));
		hooks.consumeIn = (consumer, options, audience) =>
			consumer.#broadcast.subscribe(consumer.name, options, audience);
	}

	/**
	 * Open a live subscription to the track.
	 *
	 * It reads only the groups its {@link Subscription.ranges} cover. A live range delivers every
	 * group that lands from where it joined, and gives up one it would have to wait for once its
	 * {@link Live.max} convicts it. Without options this is {@link Subscription.default}, one live
	 * range whose max of zero starts at the latest group and never blocks behind a newer one; a
	 * larger max reaches back over what it can still use, and a history range (a key start) delivers
	 * every group the publisher's {@link Info.maxAge} still considers fresh.
	 */
	subscribe(options?: Subscription): Subscriber {
		return this.#broadcast.subscribe(this.name, options);
	}

	/**
	 * Fetch the track's immutable publisher properties without subscribing. It waits for as long
	 * as the publisher takes to answer: abort `options.signal` to give up.
	 */
	info(options?: InfoOptions): Promise<Info> {
		const signal = options?.signal;
		const found = (info: Info | undefined) => {
			if (info === undefined) throw new NotFound(`track ${this.name}`);
			return info;
		};
		if (!signal) return this.#broadcast.resolveTrackInfo(this.name).then(found);
		if (signal.aborted) return Promise.reject(signal.reason);
		// Held only until the answer, so the signal abandons the lookup but never keeps the track.
		const answered = new AbortController();
		return this.#broadcast
			.resolveTrackInfo(this.name, AbortSignal.any([signal, answered.signal]))
			.then(found)
			.finally(() => answered.abort());
	}

	/** Fetch a single group by key without holding a live subscription. */
	fetchGroup(key: bigint, options?: FetchGroupOptions): Promise<GroupConsumer> {
		try {
			checkKey(key);
			const limit = options?.frameLimit;
			if (limit !== undefined && (!Number.isSafeInteger(limit) || limit < 1))
				throw new RangeError(`frameLimit must be a positive integer: ${limit}`);
		} catch (err) {
			return Promise.reject(err);
		}
		if (!this.#broadcast.fetchGroup) {
			return Promise.reject(new Error("fetch group is not supported by this session's version"));
		}
		return this.#broadcast.fetchGroup(this.name, key, options);
	}
}

// What a subscriber asks fills about keys its reader owes but does not read: the keys asked about
// last, the part of them a fill took, the part given up as stale with the budget each was judged
// under, and the asker its fills know it by.
type KeptOut = { asker: Asker; unproven: Run[]; asked: Run[]; stale: (Run & { budget: number })[] };

// Record `[start, end)` as given up under `budget` in sorted, disjoint `stale`, replacing what it
// overlaps.
function insertStale(stale: (Run & { budget: number })[], start: bigint, end: bigint, budget: number): void {
	const kept = removeRun(stale, start, end);
	kept.splice(runsFrom(kept, start), 0, { start, end, budget });
	stale.splice(0, stale.length, ...kept);
}

// What `kept` needs not ask again: what a fill took, and what it gave up as stale.
function keptDone(kept: KeptOut): Run[] {
	const done = [...kept.asked];
	for (const run of kept.stale) insertRun(done, run.start, run.end);
	return done;
}

// The parts of sorted, disjoint `runs` inside `[start, end)`.
function intersect(runs: readonly Run[], start: bigint, end: bigint): Run[] {
	const found: Run[] = [];
	for (let i = runsFrom(runs, start); i < runs.length && runs[i].start < end; i++)
		found.push({ start: max(runs[i].start, start), end: min(runs[i].end, end) });
	return found;
}

// How many runs a sink's `lost`, or one of its `moves`, keeps apart before folding them into one span.
const LOST_KEPT = 16;

function keepRun(runs: Run[], start: bigint, end: bigint): void {
	insertRun(runs, start, end);
	if (runs.length > LOST_KEPT) runs.splice(0, runs.length, { start: runs[0].start, end: (runs.at(-1) as Run).end });
}

// Record that a group in `[key, end)` landed in `sink`'s timeline, left it, started, or ended.
function move(sink: TrackState, key: bigint, end = key + 1n): void {
	for (const moves of sink.moves) keepRun(moves, key, end);
}

// Record that `sink`'s timeline lost group `key`, or gained it or saw it start below its newest, for its
// reader's fill probe: each moves the reach of the keys below it.
function lose(sink: TrackState, key: bigint, end = key + 1n): void {
	move(sink, key, end);
	const lost = sink.lost;
	if (!lost) return;
	keepRun(lost, key, end);
	sink.lostChanged.update((revision) => revision + 1);
}

// Take a group's mirror out of `sink`, so its subscriber can no longer receive it.
function unlinkMirror(sink: TrackState, mirror: GroupConsumer): void {
	sink.groups.mutate((groups) => {
		const i = groups.indexOf(mirror);
		if (i >= 0) groups.splice(i, 1);
	});
	forget(sink, mirror);
	lose(sink, mirror.start);
}

// Take `group` out of the timeline of `sink`, returning whether it was there.
function forget(sink: TrackState, group: GroupConsumer): boolean {
	const index = lowerBound(sink.timeline, group.start);
	if (sink.timeline[index] !== group) return false;
	sink.timeline.splice(index, 1);
	return true;
}

/**
 * Whether a read of `ranges` lies wholly below `edge`, where a track was cut: every range is empty,
 * or ends below it and is no live join, unless one `placed` at its group already, so the read wants
 * nothing a live feed would bring. Mirrors the Rust `Subscription::below`.
 */
function below(ranges: readonly Range[], placed: ReadonlyMap<number, bigint> | undefined, edge: bigint): boolean {
	return ranges.every((range, index) => {
		if (typeof range.start === "bigint" && range.end !== undefined && range.end < range.start) return true;
		const joins = typeof range.start === "object" && !placed?.has(index);
		return !joins && range.end !== undefined && range.end < edge;
	});
}

// Whether `next` asks for the same groups as `was`: only its policy may differ. Mirrors the span the
// Rust `widens` compares.
function sameSpan(was: HeldRange, next: HeldRange): boolean {
	return sameSpans([was.range], [next.range]) && was.placed === next.placed;
}

type Keyed = bigint | { start: bigint };

// The index of the first of the start-sorted `items` at or after `key`.
function lowerBound(items: readonly { start: bigint }[], key: bigint): number {
	let lo = 0;
	let hi = items.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (items[mid].start < key) lo = mid + 1;
		else hi = mid;
	}
	return lo;
}

// The index of the first of the sorted `keys` at or after `key`. Kept apart from `lowerBound`
// so each search stays monomorphic: one loop over both shapes halves its speed.
function keyIndex(keys: readonly bigint[], key: bigint): number {
	let lo = 0;
	let hi = keys.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if (keys[mid] < key) lo = mid + 1;
		else hi = mid;
	}
	return lo;
}

function keyOf(item: Keyed): bigint {
	return typeof item === "bigint" ? item : item.start;
}

function sortedIndex(items: readonly Keyed[], key: bigint): number {
	return typeof items[0] === "bigint"
		? keyIndex(items as bigint[], key)
		: lowerBound(items as { start: bigint }[], key);
}

// Add `item` to the key-sorted `items`, replacing any with the same key. Items usually
// arrive in order, so the append is checked first.
function sortedInsert<T extends Keyed>(items: T[], item: T): void {
	const key = keyOf(item);
	const last = items.at(-1);
	if (last === undefined || keyOf(last) < key) {
		items.push(item);
		return;
	}
	const index = sortedIndex(items, key);
	if (keyOf(items[index]) === key) items[index] = item;
	else items.splice(index, 0, item);
}

// Remove the item with `key` from the key-sorted `items`, if there.
function sortedRemove(items: Keyed[], key: bigint): void {
	const index = sortedIndex(items, key);
	if (index < items.length && keyOf(items[index]) === key) items.splice(index, 1);
}

// Add a group to a sink's key-sorted unread buffer, after any group with the same
// key, as a stable sort would. Checked for the usual in-order append first, so neither a
// replayed cache nor a growing backlog re-sorts the buffer on every arrival.
function bufferInsert(groups: GroupConsumer[], group: GroupConsumer): void {
	const last = groups.at(-1);
	if (!last || last.start <= group.start) groups.push(group);
	else groups.splice(lowerBound(groups, group.start + 1n), 0, group);
}

// How many keys just below `key` the publisher declared it never produced: the skip run that
// ends at `key`. Mirrors the Rust `TrackState::skipped_below`.
function skippedBelow(state: TrackState, key: bigint): bigint {
	if (key === 0n) return 0n;
	const run = state.drops.at(key - 1n);
	return run?.reason === "skip" ? key - run.start : 0n;
}

// Where the run of keys from `key` that no group can arrive at ends: a skip, or with `dropped` a
// drop given up for good, undefined for neither. Mirrors the Rust `TrackState::hole_end`.
function holeEnd(drops: DropSet, key: bigint, dropped: boolean): bigint | undefined {
	const run = drops.at(key);
	if (!run) return undefined;
	return run.reason === "skip" || (dropped && run.maxAge === undefined) ? run.end : undefined;
}

// The parts of `[start, end)` declared skipped, never to be produced. Mirrors the Rust
// `TrackState::skipped_in`.
function skippedIn(drops: DropSet, start: bigint, end: bigint): Run[] {
	return drops
		.overlapping(start, end)
		.filter((run) => run.reason === "skip")
		.map((run) => ({ start: max(run.start, start), end: min(run.end, end) }));
}

// The first key of `runs`, lowest first, that `end` says no hole covers: each hole it names is
// stepped past whole. Mirrors the Rust `first_open`.
function firstOpen(runs: readonly Run[], end: (key: bigint) => bigint | undefined): bigint | undefined {
	let floor = 0n;
	for (const run of runs) {
		let key = max(run.start, floor);
		while (key < run.end) {
			const past = end(key);
			if (past === undefined) return key;
			key = past;
		}
		floor = key;
	}
	return undefined;
}

// The shared state behind a Producer / Subscriber pair. Package-internal
// wiring, unexported so it never appears in the published type declarations.
class TrackState {
	/** The producer fanning into this sink, so a subscriber can mint a sibling of itself. */
	producer?: Producer;
	/** Stop telling the producer once this sink closes, as it moves to another. */
	detach?: Dispose;
	/** This sink's reader as the producer's fills know it, once it asked one. */
	asker?: Asker;
	/** The same for the kept-out keys its reader asks about (see `KeptOut`), once it asked. */
	keptOut: Asker[] = [];
	/**
	 * Whether this sink's reader will still read group `key`: only a buffered group it will
	 * read keeps its source wanted. Set once the reader exists.
	 */
	reads?: (key: bigint) => boolean;
	groups = new Signal<GroupConsumer[]>([]);
	// The keys where a finished group cached before this sink joined is still missing from `groups`:
	// `timeline` holds its shared observer until a read reaches it (see `Producer.#buffer`).
	deferred?: Run;
	// How many groups were mirrored or deferred in, whatever this sink reads: one arriving after its
	// reader ran out is still in flight below the end.
	arrived = 0;
	// Keys the upstream publisher gave up, with why: an incoming SUBSCRIBE_SKIP or
	// SUBSCRIBE_DROP, or a producer cut. Kept apart from the cache so reclaim cannot
	// erase a disposition a downstream publisher still has to forward, and as runs so a wide
	// DROP costs one entry. A sink shares its producer's, which the pool's idle window forgets.
	drops = new DropSet();
	// Shared like drops, but only until the failed slot is replaced or evicted.
	failedLive = new Set<bigint>();
	// The runs this sink's own fills refused, which it reads as given up beside `drops`.
	refused = new Signal<readonly DropRun[]>([]);
	// Every group still in the producer's replay cache, including groups this
	// subscriber already consumed, sorted by key. Drift anchors have the same
	// lifetime as content. Sorted so the latency guard, evaluated per group and per
	// arrival, searches it instead of scanning the whole retained window.
	timeline: GroupConsumer[] = [];
	// The groups `timeline` lost since this sink's reader last probed its fills (evicted, withheld,
	// or failed), or gained or started below its newest, which its probe judges again; undefined until
	// it first probes. Past LOST_KEPT runs they fold into the span covering them all, judged again whole.
	lost?: Run[];
	// Where each of its reader's waits on handed-out groups going stale collects the keys that moved
	// since it last judged them, each of which may move how far the keys up to it reach, or when they
	// were superseded. Whatever changes either without a signal of its own records it here.
	moves = new Set<Run[]>();
	// Bumped whenever `lost` records a group, so a parked read probes its fills again.
	lostChanged = new Signal(0);
	// First timestamps mutate group state rather than track state, so held groups
	// watch this revision as well as arrivals when enforcing latency after handoff.
	timelineChanged = new Signal(0);
	// A copy received over a wire without ranges: see `hooks.dropAnchors`.
	dropsAnchors = new Signal(false);
	// Frames wake the key cursor only while an owed hole holds it.
	waitingOrdered = false;
	// The time starts its reader waits on that it counts in the producer's demand; see `countAsks`.
	asks: bigint[] = [];
	// The stable callback its reader registers for each outstanding time start.
	refuseTime?: (time: bigint, error: Error) => void;
	// One-shot group reads need FETCH, even when metadata has not reported a live edge. A failed
	// fill answer is a fetch's outcome, as a Rust fetch hears its fill's, so it is not withheld.
	fetch = false;
	// When this sink last asked for groups it had not: a cached group that arrived since may be the answer
	// to its read, so {@link Producer} never expires it for this sink.
	opened?: Instant;
	// Bumped when a wire subscription declares or resolves where its live feed starts, so a
	// publisher holding its first group for that answer wakes.
	startChanged = new Signal(0);
	latest?: bigint;
	// One past the highest group received, including evicted content.
	received = new Signal(0n);
	/**
	 * The declared end, by {@link Producer.finishAt} or a clean close at the head of the key after
	 * the highest produced. Mirrors the Rust `End`.
	 */
	end = new Signal<End | undefined>(undefined);
	// A wire subscription's pending tail still owes a group below the end, so reaching the
	// end does not end readers yet. Mirrors the Rust `awaits_tail`.
	owed = new Signal(false);
	closed = new Once<Error | null>();
	// Refused as a name its broadcast has no track of, which `closed` reports as `NotFound`.
	// Mirrors the Rust `Refusal::Absent`, so nothing reads the error to tell.
	absent = false;
	// The abort that closed the track after its declared end settled, which ends readers cleanly:
	// it still says the route failed, so a group it closed short may hold more on another route.
	// Mirrors the Rust `Outcome::Aborted` keeping its error past a settled end.
	aborted?: Error;
	// The producer's outcome, settled by its close or by a reached and settled end, whichever
	// is first. A legacy feed can finish its readers while still serving their recoveries.
	outcome = new Once<Error | null>();
	update: Prefs;
	/** Resolved once the producer commits the immutable properties. */
	info = new Signal<Info | undefined>(undefined);
	/** Newest group head, frame, or location reported by the publisher. */
	largest = new Signal<Position | undefined>(undefined);
	// The group {@link largest} first named, where a live join resolved before any group
	// existed starts.
	first?: bigint;
	// Set once {@link largest} can no longer advance while the track stays open.
	largestEnded = new Signal(false);
	// An aborted copy stays open, since the group can be recreated or fetched.
	largestGroup: "open" | "finished" | "skipped" = "open";

	constructor(subscription?: Subscription) {
		this.update = new Prefs(subscription === undefined ? undefined : subscriptionDefaults(subscription));
	}
}

// A track's declared end. Mirrors the Rust `End`.
type End = {
	// The exclusive end: no frame at or past it exists.
	at: Position;
	// A received end, declared ahead of the group streams below it that QUIC may deliver in any
	// order: readers wait for a hole below it to fill, or for the track to close, rather than end
	// at the boundary with groups still to arrive. Once the subscription feeding the copy ends
	// cleanly (`settled`), nothing is owed and readers end at the boundary. `local` on a local
	// track, which owes no tail. `drainedFrom` once the copy aborted after its subscription settled, with
	// earlier groups unfinished: from that key to the end, nothing the wire promised was still in flight.
	// Mirrors the Rust `End::tail`.
	tail: "local" | "pending" | "settled" | { drainedFrom: bigint };
};

// The wire subscription feeding a received copy, and what it declared. Ending the subscription
// drops it whole, so nothing it declared outlives it.
type Wire = {
	// How its start bounds the fills readers ask below it.
	starts: FillStarts;
	// Keys this feed gave up on its own subscription, or whose verdict the track forgot, eligible for a fill.
	dropped?: Run[];
	// The first group its live feed serves (see `hooks.startTrack`), unset until its START
	// resolves it, null for a resolved-empty range, and the floor its SUBSCRIBE requested.
	// `resolved` when the publisher placed the start itself, whatever the wire, `limited` when it was
	// asked under a max age, below which more may be held, and `restated` once an update had it
	// placed afresh (see `hooks.restateTrack`).
	served?: {
		start?: bigint | null;
		requested?: bigint;
		resolved?: boolean;
		limited?: boolean;
		restated?: boolean;
		// Whether a pre-lite-07 SUBSCRIBE span is finite.
		bounded?: boolean;
		feed?: readonly Run[];
		// What ranges yet to be placed may still deliver beside `feed`; see `hooks.startTrack`.
		unplaced?: readonly Run[];
	};
	// Its upstream said where the live feed is (see `hooks.answerEdge`).
	edge?: true;
};

// End flight `group` once its last rider leaves, so its handler's next write fails and it stops
// serving: the riders board as the handler accepts it, before this first looks. Settles once the
// flight ends either way.
async function abandon(group: GroupProducer): Promise<void> {
	await Promise.resolve();
	const demand = group.demand();
	while (group.closed.peek() === undefined) {
		if (!demand.wanted.peek()) {
			hooks.abortGroup(group, new StreamError(StreamCode.Cancel, { message: "no rider left" }));
			return;
		}
		await Signal.race(demand.wanted, group.closed);
	}
}

// Settle a track state's closed Once. Idempotent: Once.set throws on a second settle, and a
// Producer closing its sinks races the Subscriber closing itself (the sink is only removed from
// #sinks a microtask later, via the closed subscription below).
function closeTrackState(state: TrackState, abort?: Error): boolean {
	if (state.closed.peek() !== undefined) return false;
	state.closed.set(abort ?? null);
	if (state.outcome.peek() === undefined) state.outcome.set(abort ?? null);
	return true;
}

// Resolve the track's immutable publisher properties, or reject if it closes first.
// On a producer this resolves once info is committed (at accept time); on a consumer
// once the wire layer commits the properties it received (TRACK_INFO on lite-05+,
// SUBSCRIBE_OK on moq-transport) or an untimed default (older lite drafts), so awaiting it
// never yields a placeholder.
async function resolveInfo(state: TrackState): Promise<Info> {
	for (;;) {
		const info = state.info.peek();
		if (info) return info;

		const closed = state.closed.peek();
		if (closed instanceof Error) throw closed;
		if (closed !== undefined) throw new Error("track closed before info was known");

		await Signal.race(state.info, state.closed);
	}
}

// A source group retained in the producer cache, with the mirror handed to each sink
// so eviction can drop them together, and its last access, which the cache pool ages it by.
// `arrived` is when the group joined this track, which its mirrors age a predecessor from.
// `bound` marks one whose frame 0 fit between its neighbors', so its span (see `Span`) bounds
// theirs; `unverified` marks one accepted below the eviction watermark instead.
// `fetched` marks one a fill answered, which the feed never promised.
// `observer` dates a received copy even when its reader discarded the header. It also stands
// in for a deferred mirror on replay. No reader gets it and it buffers no frames.
// `lapsed` marks one that got past the track's max age before a feed or a successor started its clock
// over (see `Producer.#markLapsed`).
type CachedGroup = {
	group: GroupProducer;
	charge: cache.Charge;
	mirrors: Map<TrackState, GroupConsumer>;
	observer?: GroupConsumer;
	arrived: Instant;
	bound?: boolean;
	unverified?: boolean;
	fetched?: boolean;
	lapsed?: boolean;
};

// Whether the feed's `entry` starts the wall clock of the group before it: a fetched one says nothing of
// where the feed is. Mirrors the Rust `Slot::succeeds`.
function succeeds(entry: CachedGroup): boolean {
	return !entry.fetched && !(entry.group.closed.peek() instanceof Error);
}

// Arrival clocks include empty groups. Media bounds stay at their own keys.
interface Departed {
	start: bigint;
	arrived: Instant;
}

// Where the group at key `start` starts presenting. A `held` stamp goes with the cached copy; any other
// outlives it: a live group's that `departed` the cache, or a `fetched` one's its key proves. Mirrors
// the Rust `StampFrom`.
type Stamp = { start: bigint; stamp: Timestamp; from: "held" | "departed" | "fetched" };

// A checked group's span, kept by key (`start`): where its frame 0 landed, its latest frame, and the
// end it finished at (`first` until then). Raw counts in the track's timescale, or keys on a
// scale-less track. Mirrors the Rust `track::Spans`.
interface Span {
	start: bigint;
	first: bigint;
	latest: bigint;
	end: bigint;
}

// Only an untyped legacy drop leaves the reason for a lost delivery unknown.
function legacyDrop(hole: Hole | undefined, producer?: Producer): boolean {
	return (
		hole?.reason === "old" &&
		(hole.maxAge === undefined || !!(producer && receivedCopy(producer) && !provenOf(producer)))
	);
}

// A fresh read handle on a group the producer still caches; assigned in its static block.
let cachedMirror: (producer: Producer, key: bigint, from: number) => GroupConsumer | undefined;
// As `cachedMirror`, for a group reset short whose copy still holds frame `index` whole.
let resetMirror: (producer: Producer, key: bigint, index: number) => GroupConsumer | undefined;
let resetHolds: (producer: Producer, key: bigint, index: number) => boolean;
// The copy of a group the producer caches, even a failed one; assigned in its static block.
let cachedAny: (producer: Producer, key: bigint) => GroupProducer | undefined;
let cachedSource: (producer: Producer, key: bigint) => GroupProducer | undefined;
// Whether the producer still caches a group that has not failed, with `whole` only one held from
// its first frame; assigned in its static block.
let cachedHolds: (producer: Producer, key: bigint, whole?: boolean) => boolean;
// Whether the producer is a copy a session receives, whose handler fetches by group alone.
let receivedCopy: (producer: Producer) => boolean;
// The largest group a received copy's upstream reported, undefined where its keys say nothing of time;
// assigned in its static block.
let reportedKey: (producer: Producer) => bigint | undefined;
// The newest group this producer received from its live feed, excluding fetched history;
// assigned in its static block.
let newestProduced: (producer: Producer) => bigint | undefined;
// Whether another live reader's finite range stops before `key`; assigned in its static block.
let hasBoundedSink: (producer: Producer, current: TrackState, key: bigint) => boolean;
// Whether a received pre-lite-07 copy still has a bounded feed; assigned in its static block.
let boundedFeedSeen: (producer: Producer) => boolean;
// Whether a received pre-lite-07 copy still needs its bounded feed widened; assigned in its static block.
let legacyBounded: (producer: Producer, current: TrackState, key: bigint) => boolean;
// Whether a producer's upstream is an IETF copy, whose sequence keys do not carry the legacy edge proof.
let ietfCopy: (producer: Producer) => boolean;
// A received copy stays a copy even after cacheTrack detaches its wire.
let ownPublisher: (producer: Producer) => boolean;
// The runs of `[start, end)` a publisher's own history settles, even once its cache lets the groups
// go: every key below its last append, and each key since that it produced, or gave up and forgot.
// Mirrors the Rust production floor and arrivals, which `TrackState::unfed` judges by.
let produced: (producer: Producer, start: bigint, end: bigint) => Run[];
// Whether `produced` finds any run in `[start, end)`, without building them.
let producedIn: (producer: Producer, start: bigint, end: bigint) => boolean;
// One past a publisher's last append: every key below it arrived, was given up, or was skipped.
let appended: (producer: Producer) => bigint;
// The keys in `[start, end)` the producer caches, unsorted, costing the smaller of the span
// and the cache; assigned in its static block.
let cachedIn: (producer: Producer, start: bigint, end: bigint) => bigint[];
// When the latest group the producer caches in `[start, end)` landed, undefined when it caches
// none; assigned in its static block.
let cachedLanded: (producer: Producer, start: bigint, end: bigint) => Instant | undefined;
// Mirror the cached groups in `[start, end)` that `offer` accepts into a sink again, cut ones
// included as a fresh sink gets them, for a reader whose floor moved below them; assigned in
// the producer's static block.
let reofferCached: (
	producer: Producer,
	sink: TrackState,
	start: bigint,
	end: bigint,
	offer: (key: bigint) => boolean,
) => void;
// Mirror the cached groups at `keys` into a sink again, for a reader whose budget widened
// past the one it skipped them under; assigned in the producer's static block.
let reofferKeys: (producer: Producer, sink: TrackState, keys: readonly bigint[]) => void;
// Buffer the cached groups from `from` up whose mirrors a sink's join deferred; assigned in the
// producer's static block.
let bufferCached: (producer: Producer, sink: TrackState, from: bigint) => void;
// Let a cached group go that expired unfed for a read opened at `opened`, returning whether it did;
// assigned in the producer's static block.
let expireUnfed: (producer: Producer, key: bigint, opened: Instant) => boolean;
// Whether a group may still land on the producer's live feed; assigned in its static block.
let mayLand: (producer: Producer, land: Land) => boolean;
let provenOf: (producer: Producer) => boolean;
let absentOf: (producer: Producer) => boolean;
// Take a sink that just became a fetch out of the producer's live aggregate; assigned in its
// static block.
let unlive: (producer: Producer, sink: TrackState) => void;
// Count a wire fetch's sink in no demand while it reads only history, or in it again; assigned in
// its static block.
let apart: (producer: Producer, sink: TrackState, history: boolean) => void;
// Where a session's live feed starts owing groups, if known: it owes none below.
let feedFloor: (producer: Producer) => bigint | undefined;
let owedRuns: (producer: Producer, start: bigint, end: bigint) => Iterable<Run & { folds?: Instant }>;
// What the live ranges can still deliver, even below their aggregate START when demand widened.
let unsettledFeedRuns: (producer: Producer, start: bigint, end: bigint) => IterableIterator<Run>;
// Whether a wire subscription feeds the producer, so it owes every group it has not accounted for.
let wireFed: (producer: Producer) => boolean;
let owedGroup: (producer: Producer, start: bigint, end: bigint) => { key: bigint; folds?: Instant } | undefined;
// The runs of `[start, end)` the feed has yet to account for, as #owedRuns finds them, but on a
// local producer too, whose ledger waits for its gaps the same way: a key that arrived, was
// evicted, or was given up and since forgotten is accounted. Mirrors the Rust `TrackState::unfed`.
let awaitedRuns: (producer: Producer, start: bigint, end: bigint) => Iterable<Run & { folds?: Instant }>;
// The runs of `[start, end)` a received copy's live feed may still deliver, until each one's grace
// folds: below its first arrival and its declared start too, which promises nothing. Mirrors the
// awaited part of the Rust `TrackState::unfed`.
let unfedRuns: (producer: Producer, start: bigint, end: bigint) => Iterable<Run & { folds?: Instant }>;
let fillEdge: (producer: Producer) => bigint | undefined;
// For a wire fetch on a received copy ending at `end`, how far its holes are misses at once and the
// groups below that a subscription still feeds; see `Producer.#boundedMisses`.
type BoundedMisses = {
	// One past the last key whose hole is a miss at once.
	end: bigint;
	// The groups below `end` a subscription still feeds above the newest received.
	awaited: Run[];
	// Every group a subscription's ranges feed: no other arrives but by a fill.
	fed: readonly Run[];
};
let boundedMisses: (producer: Producer, end: bigint) => BoundedMisses | undefined;
// One past the highest group the track's own publisher dropped above its newest one, which
// bounds the history a fill may answer as a produced group would. None on a received copy, whose
// drops leave its edge alone.
let ownDroppedEdge: (producer: Producer) => bigint | undefined;
let scopedDrops: (producer: Producer) => readonly Run[];
let sourceStart: (producer: Producer) => bigint | "pending" | undefined;
// The lowest group a reader's live join starts at, by where the producer's upstream said its feed
// starts, unless a max age picked that start.
let joinFloor: (producer: Producer) => bigint | "pending" | undefined;
// The first group the producer's feed vouches for; see `Producer.#vouchedFeed`.
let vouchedFeed: (producer: Producer) => bigint | "pending" | undefined;
let knowsEdge: (producer: Producer) => boolean;
let vouchesEdge: (producer: Producer) => boolean;
// The runs a reader naming `named` under the budget `asked` asks no fill for; see `Producer.#unasked`.
let unaskedRuns: (producer: Producer, named: bigint | undefined, asked: Budget) => Run[];
// The keys of the groups the producer caches, sorted: what time starts and live joins resolve
// against, as the Rust `TrackState::lookup` keys; assigned in its static block.
let keysOf: (producer: Producer) => readonly bigint[];
// The live groups the producer's cache let go of, sorted by key, and the newest one with its newest
// frame; assigned in its static block.
let stampsOf: (producer: Producer) => readonly Stamp[];
let departedOf: (producer: Producer) => readonly Departed[];
// The span of the held group finished whole that holds `key` strictly past its start, undefined
// when none does; assigned in its static block.
let wholeAround: (producer: Producer, key: bigint) => Run | undefined;
// The `closed` signal of a still-open held group strictly below `key`; assigned in its static block.
let openAround: (producer: Producer, key: bigint) => Getter<unknown> | undefined;
// Where the held group at `key` ends, once finished whole; assigned in its static block.
let wholeAt: (producer: Producer, key: bigint) => bigint | undefined;
// The runs of `[start, end)` outside every cached whole group's span; assigned in its static block.
let outsideSpans: (producer: Producer, start: bigint, end: bigint) => Run[];
// The lowest key the producer's live feed ever accounted for; assigned in its static block.
let lowestArrival: (producer: Producer) => bigint | undefined;
// The runs of `[start, end)` the producer's live feed accounted for; assigned in its static block.
let arrivedIn: (producer: Producer, start: bigint, end: bigint) => Run[];
// The first time the held group at `key` can't place, undefined once it finished, and 0 with none
// held. Mirrors the Rust `Slot::unplaced_from`; assigned in its static block.
let unplacedFromAt: (producer: Producer, key: bigint) => bigint | undefined;
// Whether a fill wrote the held group at `key`. Mirrors the Rust `Slot::filled`; assigned in its
// static block.
let filledAt: (producer: Producer, key: bigint) => boolean;

// The group a lookup's floor is past: the held one just below it, or a whole one ending there.
// Assigned in its static block.
let belowFloor: (producer: Producer, floor: bigint) => { key: bigint; group: GroupProducer } | undefined;
// The held group at or before `time` that doesn't place it yet: a frame past the time or the group
// ending places it, changing only the group. Assigned in its static block.
let unplacingAt: (producer: Producer, time: bigint) => GroupProducer | undefined;

// Whether the held group at `key` places `time`: finished, or holding a frame past it.
function placesAt(producer: Producer, key: bigint, time: bigint): boolean {
	const from = unplacedFromAt(producer, key);
	return from === undefined || time < from;
}
// The first key past the group held at `key` that its own End does not give up: its End once whole,
// even after the skip its GROUP_END recorded expired, else the next key. Mirrors the Rust
// `TrackState::past_span`.
function pastSpan(producer: Producer, key: bigint): bigint {
	const end = wholeAt(producer, key);
	return end === undefined ? key + 1n : max(end, key + 1n);
}

// Where a time start a reader looks up through a fill stands. Each way out places the time where the
// origin would, whatever the cache holds meanwhile. Mirrors the Rust `Look`.
type Look =
	// The fill is out, or absent with no handler to answer. `below` is the group held just under the
	// floor when it was asked, the one the floor is past: should the fill find no group from the
	// floor, that group's span places the time.
	| { kind: "asked"; lookup?: Lookup; below?: { key: bigint; group: GroupProducer } }
	// Answered by a group starting below the time, or by none above `below`: that group's span places
	// the time, once it holds a frame past it or ends.
	| { kind: "placing"; probe: Probe };

// A reader of the group whose span places a looked-up time. It takes each frame as it lands, reading
// none, so a writer pacing on its readers goes on, and holds the group's End once the cache lets it
// go. Mirrors the Rust `Probe`.
interface Probe {
	key: bigint;
	group: GroupProducer;
	reader: GroupConsumer;
}

// Where `time` falls once the probed group places it, or the abort that left where it ends unknown;
// undefined until then. Mirrors the Rust `Probe::poll`.
function probed(probe: Probe, time: bigint): Found | Error | undefined {
	hooks.skipGroupFrames(probe.reader);
	const from = hooks.groupUnplacedFrom(probe.group);
	if (from !== undefined && time >= from) return probe.group.closed.peek() ?? undefined;
	return foundFrom(probe.key, reached(probe.key, time, hooks.groupWholeEnd(probe.group)));
}

// Stop a lookup: leave its fill, or close its probe.
function leaveLook(stage: Look): void {
	if (stage.kind === "asked") stage.lookup?.leave();
	else stage.probe.reader.close();
}

// Where a range from `time` starts, the group at `key` being the newest starting at or before it and
// `end` where it ended whole, if it did: there, unless it ended at or before the time, then at its
// End, so at the next group, since no group contains a time past a whole group's span. A time at the
// group's start names it whatever its End. Mirrors the Rust `reached`.
function reached(key: bigint, time: bigint, end: bigint | undefined): bigint {
	return end !== undefined && time > key && end <= time ? max(end, key + 1n) : key;
}

// Whether an upstream's answer for ranges reaching `through` takes in a live join ending at `end`,
// undefined for no end.
function covers({ through }: { through?: bigint }, end: bigint | undefined): boolean {
	return through === undefined || (end !== undefined && end <= through);
}

// How a received copy resolves its readers' time anchors, as its wire tells it; assigned in the
// producer's static block. See `hooks.startsAtKeys` and `hooks.timeStarts`.
let timeAnchors: (producer: Producer) => {
	atKeys: boolean;
	starts: ReadonlyMap<bigint, TimeStart>;
	/** Whether its upstream's answer alone says where the live feed is: a lite-07 copy. See `hooks.awaitEdge`. */
	answersEdge: boolean;
	/** Whether only its upstream says which group is the oldest: {@link answersEdge}, until its end is reached. */
	awaitsOldest: boolean;
	/** The oldest group its upstream said it holds; see `hooks.reportOldest`. */
	oldest: Oldest | undefined;
	/** How far the live ranges its upstream answered follow the live edge; see `hooks.reportLatest`. */
	latest: Latest | undefined;
	/** The latest group as the upstream answered {@link latest}. */
	latestFrom: bigint | undefined;
	/** Bumped whenever the others, or whether the producer is a received copy, change. */
	placing: number;
};

/**
 * How a received copy's publisher answered the ranges asked from one time: `start`, the lowest
 * group one started at, and `past`, whether one was answered with no group at or before the time.
 * The publisher starts a history range at the group containing the time, or the oldest it holds
 * past it, so a start at or before the time is that group. A start past the time is where a range
 * from it starts: the time lies in the pause past a whole group, or no group at or before it is
 * left. No group to deliver says none at or before it is left. Mirrors the Rust `TimeStart`.
 */
type TimeStart = { start?: bigint; past: boolean };

// Where `time` falls by what `reported` answered for it, undefined when no answer proves it.
// Mirrors the Rust `TimeStart::containing`.
function timeStartContaining(reported: TimeStart | undefined, time: bigint): Containing | undefined {
	if (reported?.start !== undefined && reported.start <= time) return { at: reported.start };
	if (!reported?.past) return undefined;
	// A start past the time is where a range from it starts: not before every group, since a whole
	// one before the time may end short of it, and the oldest group this copy holds says nothing.
	return reported.start === undefined ? "before" : { at: reported.start };
}

// Where `time` falls among the groups `producer`, a received copy, holds: placed from a held span and
// the publisher's skips in `drops`, or by the upstream's answers in `starts`. A reader giving up a key
// says nothing about where a group started. Mirrors the Rust `TrackState::containing_received`.
function containingReceived(
	producer: Producer,
	drops: DropSet,
	starts: ReadonlyMap<bigint, TimeStart>,
	time: bigint,
): Containing {
	const keys = keysOf(producer);
	const index = keyIndex(keys, time + 1n);
	const below = index > 0 ? keys[index - 1] : undefined;
	// An open group's End may yet land at or before the time, so only a frame past it, or the group
	// finishing, proves the group reaches it: an aborted copy may have lost its End.
	if (
		below !== undefined &&
		(below === time || placesAt(producer, below, time)) &&
		drops.skipsCover(pastSpan(producer, below), time + 1n)
	)
		return { at: reached(below, time, wholeAt(producer, below)) };
	const reported = timeStartContaining(starts.get(time), time);
	// The group it names may have ended short of the time since.
	if (typeof reported === "object") return { at: reached(reported.at, time, wholeAt(producer, reported.at)) };
	if (reported !== undefined) return reported;
	if (below === undefined && drops.skipsCover(0n, time + 1n)) return "before";
	return "unknown";
}

// The times an ended copy's upstream still has to place before its final group is known (see
// `Producer.#tailAsks`), and those `window` waits on. Assigned in the producer's static block.
let tailAsks: (producer: Producer) => bigint[];
let tailAsksOf: (producer: Producer, window: Window) => bigint[];

// Whether a received copy's range asked from `time` had no group at or before it: the live feed
// brings it none of the range's groups there. Assigned in the producer's static block. Mirrors the
// Rust `TrackState::answered_empty`.
let answeredEmpty: (producer: Producer, time: bigint) => boolean;

// Count `times`, each a time start a reader on a received lite-07 copy waits on, in the copy's
// demand instead of those `sink` counted: the session asks its upstream to place each with a range
// of its own. Assigned in the producer's static block. Mirrors the Rust `Asked::set`.
let countAsks: (producer: Producer, sink: TrackState, times: readonly bigint[]) => void;

// The lowest key of `[start, end)` a received copy's live feed has not accounted for a reader, with
// when its gap's grace folds; see `Producer.#unaccounted`. `settled` gives the runs of a gap that
// reader has a verdict on. Unlike {@link mayLand}, a key below where the feed starts counts. Mirrors
// the Rust `TrackState::unaccounted`.
let unaccounted: (
	producer: Producer,
	start: bigint,
	end: bigint,
	settled: (start: bigint, end: bigint) => Run[],
) => { folds?: Instant } | undefined;

/** Whether two coverages hold the same groups and cap. */
function sameCoverage(a: Coverage, b: Coverage): boolean {
	if (a === undefined || b === undefined) return a === b;
	return (
		a.cap === b.cap &&
		a.runs.length === b.runs.length &&
		a.runs.every((run, i) => run.start === b.runs[i].start && run.end === b.runs[i].end)
	);
}

// A run of the drop set and the pool tick it outlives the idle window at.
interface Born extends Run {
	expires: number;
	stale: boolean;
}

const MAX_FINAL_RUNS = 1024;

// Publisher deadlines outlive idle expiry and need not align with coalesced verdicts.
// Round up from the first insert to keep about 64 dates per contiguous lifetime.
class Fresh {
	readonly runs = new Runs<Run & { until: Instant }>((a, b) => a.until.eq(b.until));
	#anchor?: Instant;
	#oldest?: Instant;
	// Only fresh verdicts below here. An insert or expiry can lower it again.
	#scanFrom = 0n;

	changed(start: bigint): void {
		this.#scanFrom = min(start, this.#scanFrom);
	}

	expired(at: Instant): boolean {
		return this.#oldest?.le(at) ?? false;
	}

	prune(at: Instant): void {
		if (!this.expired(at)) return;
		let oldest: Instant | undefined;
		const expired: Run[] = [];
		for (const run of this.runs.all) {
			if (run.until.le(at)) {
				this.changed(run.start);
				expired.push(run);
			} else oldest = oldest?.min(run.until) ?? run.until;
		}
		this.#oldest = oldest;
		this.runs.clear(expired);
	}

	protect(run: Run, at: Instant, age: Duration, arrived?: Instant): void {
		this.prune(at);
		let until: Instant;
		if (arrived) {
			// Eviction cannot extend a finished group's original lifetime.
			until = arrived.saturatingAdd(age);
		} else {
			this.#anchor ??= at;
			const bucket = Math.max(1_000_000, Math.floor(age.asNanos() / 64));
			const elapsed = at.since(this.#anchor).asNanos();
			until = at.saturatingAdd(age).saturatingAdd(Duration.nanos((bucket - (elapsed % bucket)) % bucket));
		}
		if (until.gt(at)) this.#insert(run, until);
	}

	#insert({ start, end }: Run, until: Instant): void {
		this.runs.set(start, end, { start, end, until });
		this.#oldest = this.#oldest?.min(until) ?? until;
	}

	// Each part of a skip changing hands keeps its original deadline.
	transfer(start: bigint, end: bigint, to: Fresh, at: Instant): void {
		this.prune(at);
		to.prune(at);
		to.changed(start);
		if (!this.runs.size) return;
		for (const run of this.runs.walk(start, end))
			to.#insert({ start: max(start, run.start), end: min(end, run.end) }, run.until);
		this.runs.set(start, end);
	}

	// A fresh prefix or tail can share a verdict with expired keys. Keep a handler's
	// answer long enough for its waiting reader to take it.
	victim(runs: readonly Run[], kept: bigint, answer?: { span: Run; key: bigint }): Run | undefined {
		// Avoid rescanning the whole fresh prefix on every append.
		let first: bigint | undefined;
		let fallback: Run | undefined;
		for (let i = runsFrom(runs, this.#scanFrom); i < runs.length; i++) {
			const run = runs[i];
			if (run.start >= kept) break;
			for (const gap of runGaps(this.runs.all, run.start, min(run.end, kept))) {
				first ??= gap.start;
				if (answer && gap.start < answer.span.end && gap.end > answer.span.start) {
					// A fill wider than the window still evicts its own older answers.
					if (answer.key < gap.start || answer.key >= gap.end) fallback ??= gap;
					continue;
				}
				this.#scanFrom = first;
				return gap;
			}
		}
		this.#scanFrom = first ?? kept;
		return fallback;
	}
}

// Keep the highest keys in each class independently, even when a low replay splits a run.
// Both indexes are sorted, but refreshing part of a verdict can split only its expiry.
function excessDrops(runs: readonly (DropRun | Born)[]): Run[] {
	const excess: Run[] = [];
	let finals = MAX_FINAL_RUNS;
	let hints = MAX_RUNS;
	for (let i = runs.length - 1; i >= 0; i--) {
		const run = runs[i];
		const stale = "expires" in run ? run.stale : run.maxAge !== undefined;
		if ((stale ? --hints : --finals) < 0) excess.push(run);
	}
	return excess.reverse();
}

// Whether `a` and `b` give a key up alike, however each was folded in.
function sameVerdict(a: DropRun, b: DropRun): boolean {
	return sameHole({ ...a, received: undefined }, { ...b, received: undefined });
}

// The parts of `drops` that settle the reader and of its own `refused` in `[start, end)`, lowest
// first. A drop hides the refusals it covers where it settles: the track's verdict wins, as in Rust,
// but a stale one the reader rejects is no verdict for it.
function givenUp(
	drops: DropSet,
	refused: readonly DropRun[],
	start: bigint,
	end: bigint,
	budget: Budget,
	coverage: Coverage,
): DropRun[] {
	const clip = (run: DropRun): DropRun => ({ ...run, start: max(run.start, start), end: min(run.end, end) });
	const found = drops.overlapping(start, end).flatMap((run) => settled(clip(run), budget, coverage));
	if (refused.length === 0) return found;
	const own: DropRun[] = [];
	for (let i = runsFrom(refused, start); i < refused.length && refused[i].start < end; i++)
		own.push(...settled(clip(refused[i]), budget, coverage));
	for (const run of subtractRuns(own, [...found])) found.push(run);
	return found.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
}

// Whether the live edge reached `end`, counting a gap up to it that was wholly given up, or a
// received end's tail decides it instead: what it misses below is owed only while the feed may
// still deliver it. Mirrors the Rust `TrackState::reaches`.
function reaches(received: bigint, drops: DropSet, end: End, refused: readonly Run[] = []): boolean {
	if (end.tail !== "local") return true;
	const final = finalKey(end.at);
	if (received >= final) return true;
	const given: Run[] = [];
	for (const run of [...drops.overlapping(received, final), ...refused]) insertRun(given, run.start, run.end);
	return runGaps(given, received, final).length === 0;
}

// The parts of `drops` within `[start, end)`, each clipped there.
function intersectDrops(drops: readonly DropRun[], start: bigint, end: bigint): DropRun[] {
	const out: DropRun[] = [];
	for (let i = runsFrom(drops, start); i < drops.length && drops[i].start < end; i++) {
		out.push({ ...drops[i], start: max(drops[i].start, start), end: min(drops[i].end, end) });
	}
	return out;
}

// Actual object metadata outlives cached payloads, unlike empty group heads in model largest.
let objectLargest: (producer: Producer) => Position | undefined;
let reportedObject: (producer: Producer) => MessageLocation | undefined;
let written: (producer: Producer) => Position | undefined;
// The budget a copy's upstream may judge a group too old under; see `Producer.#judging`.
let judgingOf: (producer: Producer) => number | undefined;
// The fills serving the producer's misses; assigned in its static block.
let fillsOf: (producer: Producer) => FillState;
// What a reader of group `key` boards past a shed front, asking flights at `priority`.
let flightsOf: (producer: Producer, key: bigint, priority: () => number, shed: () => void) => Flights;

// The key-order cursor lives inside `Subscriber` (it shares the group buffer and the
// drift anchor with the arrival cursor), so `Ordered` reaches it through this bridge,
// assigned in the class's static block.
let makeOrdered: (subscriber: Subscriber) => Ordered;
let ordered_: {
	nextGroup(subscriber: Subscriber): Promise<GroupConsumer | undefined>;
	nextItem(subscriber: Subscriber): Promise<Item | undefined>;
	tryItem(subscriber: Subscriber): ItemRecv;
	nextSkip(subscriber: Subscriber): Promise<Skip | undefined>;
	trySkip(subscriber: Subscriber): Skip | undefined;
	readFrame(subscriber: Subscriber): Promise<({ group: bigint; frame: number } & Frame) | undefined>;
};

// A pending request for a group past every key written. Mirrors the Rust `demand::Pending`.
interface PendingRefresh {
	// When it takes effect: at once, or once the track's refresh interval has passed.
	at: Instant;
	// {@link Subscriber.refresh} callers waiting for it to be sent. The last to abort before then
	// withdraws it, unless it is `kept`.
	callers: number;
	// A join, a shed read, or a peer asked too, and none of those withdraws.
	kept: boolean;
	// Whatever serves the track (an upstream session or the local publisher) read it.
	sent: boolean;
	// Settles each waiting caller: resolves it, or rejects it with the track's close.
	settles: Set<(err?: Error) => void>;
}

// A getter that reports each value read from it, so a pending refresh is sent once whatever
// serves the track reads it.
class Read<T> implements Getter<T> {
	#source: Getter<T>;
	#read: (value: T) => void;

	constructor(source: Getter<T>, read: (value: T) => void) {
		this.#source = source;
		this.#read = read;
	}

	peek(): T {
		const value = this.#source.peek();
		this.#read(value);
		return value;
	}

	changed(): Promise<T>;
	changed(fn: (value: T) => void): Dispose;
	changed(fn?: (value: T) => void): Promise<T> | Dispose {
		if (!fn) {
			return this.#source.changed().then((value) => {
				this.#read(value);
				return value;
			});
		}
		return this.#source.changed((value) => {
			this.#read(value);
			fn(value);
		});
	}

	subscribe(fn: (value: T) => void): Dispose {
		return this.#source.subscribe((value) => {
			this.#read(value);
			fn(value);
		});
	}

	watch(fn: (value: T) => void): Dispose {
		return this.#source.watch((value) => {
			this.#read(value);
			fn(value);
		});
	}
}

// Constructs a Demand from within this module; assigned in the class's static block.
let makeDemand: (name: string, signals: DemandSignals, state: TrackState) => Demand;

// What a producer reports through its {@link Demand}.
interface DemandSignals {
	wanted: Getter<boolean>;
	// Whether a subscriber, not just an info lookup, is attached.
	subscribed: () => boolean;
	refresh: Getter<boolean>;
	asked: Getter<bigint | undefined>;
	// `asked` without marking the request sent; see `hooks.demandPending`.
	pending: Getter<bigint | undefined>;
	// How many subscriptions each audience holds; see `hooks.demandSeated`.
	seated: Getter<ReadonlyMap<Audience, number>>;
}

/**
 * A watch-only view of a track's subscriber demand, from {@link Producer.demand}. Mirrors the
 * Rust `Demand`.
 *
 * Lets a publisher gate work (on-demand capture or encoding) on whether anyone is subscribed,
 * and open a group when a reader asks for one, without the ability to write groups or close the
 * track. The consumer wire watches it to tear an idle upstream subscription down instead of
 * downloading to nobody.
 */
export class Demand {
	/** The track name. */
	readonly name: string;

	#signals: DemandSignals;
	#state: TrackState;

	private constructor(name: string, signals: DemandSignals, state: TrackState) {
		this.name = name;
		this.#signals = signals;
		this.#state = state;
	}

	static {
		makeDemand = (name, signals, state) => new Demand(name, signals, state);
		hooks.demandPriority = (demand) => demand.#state.info.peek()?.priority ?? DEFAULT_PRIORITY;
		hooks.demandReleased = (demand) => demand.#state.closed;
		hooks.demandAsked = (demand) => demand.#signals.asked;
		hooks.demandPending = (demand) => demand.#signals.pending;
		hooks.demandSubscribed = (demand) => demand.#signals.subscribed();
		hooks.demandSeated = (demand) => demand.#signals.seated;
	}

	/**
	 * Whether anyone subscribes to the open track, or holds an info lookup on it, such as a relay
	 * answering a downstream TRACK. Watch it (`effect.get` / `.peek()`) to follow demand.
	 */
	get wanted(): Getter<boolean> {
		return this.#signals.wanted;
	}

	/**
	 * Whether a subscriber asks for a new group: the first group of a track with none written, or
	 * a live join or {@link Subscriber.refresh} judged by {@link Info.refresh}, once its interval
	 * has passed. The next group appended clears it, so a publisher waits for it to turn true,
	 * opens a group (a keyframe or a snapshot), and waits again.
	 */
	get refresh(): Getter<boolean> {
		return this.#signals.refresh;
	}

	/**
	 * Settles once the track's outcome is final: `null` once its declared end is reached and
	 * settled, or on a clean release, else the abort {@link Error}. Never because readers left.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#state.outcome;
	}
}

// Constructs a Subscriber from within this module without exposing a public
// constructor that would leak the unexported TrackState. Assigned in the class's
// static block.
let makeSubscriber: (name: string, state: TrackState) => Subscriber;

// The info a producer is built with while its info waits on a request's acceptance or the wire.
// Not exported, so only this package builds a producer without its info.
const PENDING: InfoInit = Object.freeze({});

/**
 * The write side of a track, mirroring the Rust `Producer`.
 *
 * A producer is a fan-out source: every {@link subscribe} (including each wire
 * subscription the publisher serves from it) gets an independent
 * {@link Subscriber} that receives a full copy of the groups, each with its own
 * read cursor. Groups are mirrored into every live subscriber and retained for the
 * idle cache window so a late subscriber can replay groups within its media budget.
 *
 * Obtained from `Broadcast.Producer.createTrack`, or constructed directly for an in-process
 * track.
 *
 * @example
 * ```ts
 * import * as Moq from "@moq/net";
 * const track = new Moq.Track.Producer("chat", {});
 * const group = track.appendGroup({
 *     payload: new TextEncoder().encode("hello"),
 *     timestamp: Moq.Time.Timestamp.unscaled(0n),
 * });
 * group.finishAt(group.start + 1n);
 * track.finish();
 * track.close();
 * ```
 */
export class Producer {
	/** The track name. */
	readonly name: string;

	// The producer's own state is the source of truth (info/closed); subscribers
	// read mirrored sinks, never this state directly.
	#state = new TrackState();
	// One past the highest group this producer received, like the Rust
	// `max_sequence`, and where the next append lands.
	#received = 0n;
	#subscribing = new Signal(false);
	// The aggregate across every subscriber, fetches included but for those in `#apart`: what the
	// wire asks for.
	#requested = new Subscriptions();
	// The aggregate across live subscribers only. A fetch's preferences judge just the group it
	// asks for, so a publisher sizing what it serves (such as how much retained media to replay)
	// must not see them. The wire's aggregate, `#requested`, keeps them, but for those in `#apart`.
	#live = new Subscriptions();
	// The sinks counted in `#live`.
	#counted = new Set<TrackState>();
	// The sinks of wire fetches reading only history this track reached, which count in no demand, as
	// an in-process fetch is never seen live. Mirrors the Rust `Registration::Apart`.
	#apart = new Set<TrackState>();

	// Recently written source groups, in arrival order, retained for replay to late subscribers
	// until the cache pool evicts them once idle. A set, so evicting a run of
	// them is linear. Each entry tracks the mirror it handed to every sink so eviction can drop
	// them too: otherwise a slow consumer that never reads would pin old groups (and their frame
	// bytes) forever.
	#cache = new Set<CachedGroup>();
	// The same entries by key, so a write finds a duplicate without a scan.
	#cached = new Map<bigint, CachedGroup>();
	// The last upstream verdict that left nothing more to record, so repeating it costs a comparison
	// however many groups it names: every key given up as `hole` ("lost" for a drop scoped to its
	// subscription), skipped, or finished here. Only the last one, never a history, forgotten once a
	// run or cached group it names changes. Mirrors the Rust `Drops::last`.
	#lastVerdict?: Run & { hole: Hole | "lost"; expires?: number };
	// Groups a newer copy replaced while still open, for a teardown to end: the readers draining
	// one keep it after it leaves the cache. Pruned of closed ones as it doubles. Mirrors the Rust
	// `detach`.
	#detached = new Set<GroupProducer>();
	#detachedKept = 0;
	// The flights of each group: copies of their own, from a frame the cached copy shed, for the
	// readers riding them. Kept while a rider reads one, so the last rider leaving lets it go.
	// Mirrors the Rust `TrackState::flights`.
	#flights = new Map<bigint, GroupProducer[]>();
	// The keys from the lowest through the highest whose live copy failed unfinished for now and left
	// the cache: an end above an unresolved one never settles clean, leaving the outcome to the
	// track's own abort or close, as the entry would have had it stayed. A key resolves once a copy of
	// it finishes or it is given up for good, which retires both ends past it while the record still
	// shows it (#retireCut). One span, so nothing grows with the groups given up. The cost: a key
	// inside it that resolved and left the cache before either end reached it still holds the end, so a
	// later track abort reports its error rather than a clean end. Mirrors the Rust `TrackState::cut`.
	#cut: Run | undefined;
	// The cached groups' checked spans, sorted by key, so a frame finds its neighbors' with a
	// search.
	#bounds: Span[] = [];
	// The keys of the cached groups, sorted: what time starts and live joins resolve against, as
	// the Rust `TrackState::lookup` keys them.
	#keys: bigint[] = [];
	// A received copy's readers start a time anchor at the group starting there, held or not:
	// its wire's publisher starts one at the first group at or after it, and a copy holding part
	// of the track cannot tell which earlier group contains the time. Mirrors the Rust
	// `TrackState::starts_at_keys`.
	#startsAtKeys = false;
	// The largest group a received copy's upstream reported, which may not have landed. Unlike `largest`,
	// no group arriving raises it. Mirrors the Rust `Cache::reported_largest`.
	#reportedLargest?: bigint;
	// `#reportedLargest`, once skipped: never produced, so no live edge, even after the skip is forgotten.
	// Mirrors the Rust `Upstream::skipped_largest`.
	#skippedLargest?: bigint;
	// The newest group received from the live feed, excluding fetched history. Mirrors Rust's
	// `newest_produced`, which remains an edge witness after the cache evicts the group.
	#newestProduced?: bigint;
	// A pre-lite-07 edge's feed state. A bounded feed keeps live joins waiting until an open feed
	// delivers its first group, or until the copy completes.
	#legacyFeed: "unknown" | "bounded" | "open" = "unknown";
	// The newest group held when the bounded feed was observed. The widened feed must deliver a
	// newer group before it can establish the live edge.
	#boundedLatest?: bigint;
	// Where the upstream publisher started each of a lite-07 copy's live wire ranges, by the time
	// it asked from. Mirrors the Rust `TrackState::time_starts`.
	#timeStarts = new Map<bigint, TimeStart>();
	// The times `#timeStarts` places at a group containing them, by that group, so skipping one finds its
	// times without reading every answer.
	readonly #startedAt = new Map<bigint, bigint[]>();
	// Bumped as one of `#timeStarts` is withdrawn; see `hooks.retractions`. Mirrors the Rust
	// `Subscriptions::retractions`.
	readonly #retractions = new Signal(0);
	// The times asked for an ended copy's final group that its upstream answered (see #tailAsks): it
	// learns that group once, as a cold one does, where another answer stands only while a reader asks.
	// Mirrors the Rust `Upstream::tail_answered`.
	readonly #tailAnswered = new Set<bigint>();
	// The oldest group the upstream publisher said it holds, answering a lite-07 copy's live range that
	// reaches back as far as its max age allows: where a reader's live join starts. Undefined while no
	// live range reaches back, or its answer is still out: a feed of the latest group alone, or from a
	// group on, says nothing of the ones below it. Mirrors the Rust `Upstream::oldest`.
	#oldest?: Oldest;
	// How far the live ranges a lite-07 copy's upstream answered follow the live edge, undefined while
	// none does: a live join past it waits for an answer of its own. Mirrors the Rust `Upstream::latest`.
	#latest?: Latest;
	// The live edge this copy knew of as the upstream last answered {@link #latest}, where a live join
	// that waited on it starts. Mirrors the Rust `Upstream::latest_from`.
	#latestFrom?: bigint;
	// Whether the upstream's answer alone says where the live feed is; see `hooks.awaitEdge`. Mirrors
	// the Rust `EdgeSource::Answer`.
	#answersEdge = false;
	// Counts changes to how a time start is placed other than by groups arriving or drops: the wire,
	// `#timeStarts`, and `#startsAtKeys`. Mirrors the Rust `TrackState::placing`.
	#placing = 0;
	// The highest-key checked span evicted. Eviction is not a key prefix, so a group above it is
	// checked against it as well as its cached neighbors; one at or below it may have lost its
	// lower bound. One entry, so nothing grows with the cache.
	#evicted?: Span;
	// The live groups the cache let go of, sorted by key: only the lowest between two cached groups,
	// still the immediate successor of the group below it, which a read judges by and a time start
	// past it is not placed in. Mirrors the Rust `TrackState::departed`.
	#departed: Departed[] = [];
	// Verified first timestamps, plus the lowest departed stamp per cache gap.
	#stamps: Stamp[] = [];
	// This track's account against its broadcast's cache pool (a pool of its own when it has no
	// broadcast), which evicts the cached groups once idle.
	#account: cache.Track<CachedGroup>;
	// Publisher Max Age protects fresh skips independently of idle expiry.
	#freshSkips = new Fresh();
	// The pool tick at which each verdict can expire. Undated live-only skips
	// stay with the producer until trimming or collection, including after close.
	#dropsBorn = new Runs<Born>((a, b) => a.expires === b.expires && a.stale === b.stale);
	// At most the lowest tick in `#dropsBorn`, so an idle scan finds nothing to forget without
	// walking it.
	#dropsOldest?: number;

	// One independent downstream state per live subscriber.
	#sinks = new Set<TrackState>();
	// The sinks whose timelines hold observers (see `CachedGroup`), which outlive a clean close
	// with the buffered mirrors.
	#observing = new Set<TrackState>();
	/** The audience each seated sink counts in; see {@link #seat}. */
	#seats = new Map<TrackState, Audience>();
	/** How many sinks each audience holds, which {@link Demand} reports to allocators. */
	#seated = new Signal<Map<Audience, number>>(new Map());

	// Whether any subscriber or held info lookup is attached, watched through {@link demand}.
	#wanted = new Signal(false);
	// Told of each change to #wanted; see `hooks.onTrackWanted`.
	#onWanted?: (wanted: boolean) => void;
	// The info lookups holding the track, which count as demand as subscribers do.
	#holds = 0;
	// The created track that took over whoever waited on this request; see `hooks.handOver`.
	#successor?: Producer;
	// Whether one asks for a new group now; see {@link Demand.refresh}.
	#refreshing = new Signal(false);
	// The group start asked for while it is past every key written; see `hooks.demandAsked`.
	#asked = new Signal<bigint | undefined>(undefined);
	// The lowest group they want while no refresh is pending, never lowered.
	#floor = 0n;
	// A request for a group past every key written, until a group answers it or its callers
	// withdraw it. Read against `#received` rather than stored as a key, so a key written
	// without answering it can never leave the ask behind.
	#pending?: PendingRefresh;
	// The last pending refresh {@link #refreshing} notified as due.
	#announced?: PendingRefresh;
	// Wakes a deferred refresh once it comes due.
	#refreshTimer?: { at: Instant; abort: AbortController };
	#demand: Demand;
	// Only real objects or upstream metadata advance this, never the head of an empty group.
	#objectLargest?: Position;
	#reportedObject?: MessageLocation;
	// How far the track was written; see `hooks.written`.
	#written?: Position;

	// The wire subscription feeding this copy, from `hooks.receiveTrack` until `hooks.cacheTrack`
	// ends it: only a copy one feeds owes missing groups. Unset on a track's own publisher.
	#wire?: Wire;
	// Lite-07: the wire names every start, so a gap waits for it however long that takes.
	#proven = false;
	// Peek the shared signal so a broadcast and track closed in the same turn observe close order.
	#broadcastClosed?: GetPromise<null>;
	// Told as this producer is released, before its track closes; see `hooks.onTrackRelease`.
	#onRelease: ((finished: boolean) => void)[] = [];
	// A copy some wire subscription fed, which knows the live feed only from its upstream's answer,
	// even between feeds; never set on a track's own publisher.
	#copy = false;
	// The narrowest budget in milliseconds any upstream subscription feeding this copy asked,
	// undefined while none asked one: a group whose stream that upstream reset as too old may have
	// been judged under it, so the verdict stands only for a reader no wider (see `hooks.judgeUnder`).
	#judging?: number;
	// The misses its readers asked of a {@link Requests} handle.
	#fills: FillState;
	// The broadcast that inserted this track, which keeps it for its history once released; see
	// `hooks.homeTrack`. Mirrors the Rust `Alive::home`.
	#home?: GetPromise<null>;
	// Whether its fill handlers still serve its history once released: from a release while homed
	// in an open broadcast with a handler open, until the last handler or that broadcast closes.
	// Mirrors the Rust `FillState::serves_history`.
	#servesHistory = false;
	// Where a release cut the track: its declared end, or one past its newest group or its own drop
	// above that. Nothing at or past it is ever served. Mirrors the Rust `Outcome::Dropped::edge`.
	#edge?: bigint;
	// Settles once no fill can be served any more: released, and its history, if any, over.
	#fillsEnded = new Once<null>();
	// Told once its history ends; see `hooks.onHistoryEnd`.
	#onHistoryEnd: (() => void)[] = [];
	// Told once, released, it keeps nothing to read; see `hooks.onUnkept`.
	#onUnkept: (() => void)[] = [];
	// Called on whatever may lower what this copy owes; see `hooks.watchDebt`.
	#debtWatchers = new Set<(committed: boolean) => void>();
	// Ends its history once its broadcast closes, disposed as the history ends otherwise.
	#homeWatch?: () => void;
	// The keys the live feed delivered as a group, and the drops a reclaim forgot, which `drops`
	// no longer holds: what a pending tail is judged by. Eviction never touches it. A gap folds away a
	// subscription's grace after a later arrival opened it, as the session's tail does, so this
	// holds only the gaps still worth waiting for.
	#arrivals = new Ledger();
	// What this track's own publisher produced since its last append, which skips every
	// key below it that never arrived and was not given up: the producer moved on. The
	// arrivals cannot say so, since a gap folds into them once nobody waits for it. Only
	// keys at or above `#appended` are kept. Mirrors the Rust `produced`.
	#produced: Run[] = [];
	// One past the last append: every key below it arrived, was given up, or was skipped.
	#appended?: bigint;
	// A history read asks its handler again. Write admission fails open beyond
	// this window so old produced groups stay writable.
	#retiredSkips: Run[] = [];
	#retiredFresh = new Fresh();
	// Exact runs at or above `#appended` this track's own publisher dropped through fills. They
	// collapse to one conservative span after the cap.
	#fillDrops: Run[] = [];
	// A metadata copy, whose groups hold each frame's header alone: a broadcast entry apart from
	// the payload copy, which no payload reader is ever handed. Fixed before any group.
	#meta = false;
	#withdrawQueued?: () => void;
	// A returning reader replenishes one retry. A failed handler cannot spin forever.
	#renewed = false;

	/**
	 * An in-process track named `name`, committing its immutable {@link Info} from `info`; an
	 * omitted `maxAge` is zero, the live edge only (see {@link InfoInit.maxAge}), so `{}` takes
	 * every default.
	 */
	constructor(name: string, info: InfoInit) {
		// Plain JavaScript can still omit it, which would otherwise commit the defaults unasked.
		if (info === undefined) throw new TypeError("Track.Producer needs its info: pass {} for the defaults");
		checkName(name);
		this.name = name;
		// Whatever serves the track reading a request sends it.
		this.#demand = makeDemand(
			name,
			{
				wanted: this.#wanted,
				subscribed: () => this.#sinks.size > this.#apart.size,
				refresh: new Read(this.#refreshing, (asking) => asking && this.#sent()),
				asked: new Read(this.#asked, (asked) => asked !== undefined && this.#sent()),
				pending: this.#asked,
				seated: this.#seated,
			},
			this.#state,
		);
		this.#fills = new FillState({
			name,
			accept: (key, info) => {
				if (info !== undefined && this.#state.info.peek() === undefined) this.accept(info);
				return this.#createGroup(key, 0, { fetched: true });
			},
			drop: (start, end, answer) => {
				// A drop the publisher's own fill gave is never later called a skip, even once the
				// cache forgets it. Trimming spares the fill's answers until its readers take them.
				const span = { start: answer.start, end: answer.end };
				for (const run of this.#drop(start, end, dropHole(), undefined, span))
					this.#recordLost(run.start, run.end);
			},
			holds: (key) => {
				const entry = this.#cached.get(key);
				if (entry === undefined || entry.group.closed.peek() instanceof Error) return false;
				return hooks.groupHeadless(entry.group) ? "headless" : true;
			},
			cached: (key) => this.#cached.get(key)?.group,
			flight: (key, frame, info) => {
				if (info !== undefined && this.#state.info.peek() === undefined) this.accept(info);
				if (!this.#takes(key)) throw new Error("track is closed");
				const group = this.#newGroup(key);
				hooks.startGroup(group, frame);
				this.#bind(group);
				this.#cap(group);
				// Forget every flight nobody rides any more, so only flights still read are kept.
				for (const k of [...this.#flights.keys()]) this.#ridden(k);
				const flights = this.#flights.get(key) ?? [];
				flights.push(group);
				this.#flights.set(key, flights);
				// Forgotten once it ends, so the track holds no flight's frames past its riders.
				void abandon(group).then(() => this.#ridden(key));
				return group;
			},
			closed: () => this.#fillsEnded.peek() !== undefined,
			released: this.#fillsEnded,
			createGroup: (frame) => this.#create(frame),
			createHeader: (info) => {
				this.#checkFirst(info.size, true);
				const group = this.#createGroup(this.#keyOf(info.timestamp), 0, { replace: true, first: true });
				return opened(group, () => {
					group.writeHeader(info);
					return group;
				});
			},
			createFrame: (info) => {
				this.#checkFirst(info.size);
				const group = this.#createGroup(this.#keyOf(info.timestamp), 0, { replace: true, first: true });
				return opened(group, () => group.createFrame(info));
			},
			dropGroups: (start, end) => {
				// Nothing at or past the declared end exists to give up, refused as a write there is. A
				// copy forgets a wire verdict there instead (see `#drop`), since refusing it would fail the
				// session every broadcast on it shares.
				const declared = this.#state.end.peek();
				if (start < end && declared !== undefined && end > finalKey(declared.at)) {
					throw new Error(
						`groups ${start}..${end} reach past the track's end ${declared.at.group}/${declared.at.frame}`,
					);
				}
				// A closed track records nothing, as the Rust `drop_local`, so readers still draining it
				// see no new gap.
				if (this.#state.closed.peek() !== undefined) return;
				this.#keepSettled(start, end);
				this.#drop(start, end, dropHole(), "abort");
			},
			skipGroups: (start, end) => {
				this.#skipReceived(start, end, "answer");
			},
			skipUnclaimed: (taken) => this.#skipUnclaimed(taken),
			idle: () => {
				if (this.#state.closed.peek() !== undefined) this.#endHistory();
			},
		});
		this.#account = this.#openAccount(new cache.Pool({ expiry: cache.DEFAULT_EXPIRY }));
		if (info !== PENDING) this.accept(info);
	}

	// Open this track's account against `pool`, evicting through this producer's cache.
	#openAccount(pool: cache.Pool, edges?: cache.Edges): cache.Track<CachedGroup> {
		const owner: cache.Owner<CachedGroup> = {
			protects: (entry) => this.#protects(entry),
			evict: (entry) => this.#letGo(entry, true),
			settle: () => this.#settle(),
			shed: ({ group, mirrors }, options) => {
				hooks.shedGroup(group, options);
				// A shed group no longer tees into released readers, so cut every lagging mirror too.
				for (const mirror of mirrors.values()) hooks.cutGroup(mirror, group);
			},
			expireDrops: (now) => this.#expireDrops(now),
			holdsDrops: () =>
				(this.#state.closed.peek() === undefined &&
					(this.#freshSkips.runs.size > 0 || this.#retiredFresh.runs.size > 0)) ||
				(this.#dropsBorn.all[0]?.start ?? UNBOUNDED) < this.#keptDrops(),
		};
		return new cache.Track(pool, owner, edges);
	}

	// Rank the live edge in its session's budget as delivery ranks the subscription: the
	// subscriber's priority always dominates the publisher's.
	#rankEdge(): void {
		const { priority } = rangesPolicy(this.#requested.peek()?.ranges ?? []);
		this.#account.rerank(priority * 256 + this.priority);
	}

	// Take a cached group out of the cache for good: out of every sink that has not read it, failing
	// the readers that hold it when `abort`, and recorded departed for the groups below it. Mirrors
	// the Rust `TrackState::let_go`.
	#letGo(entry: CachedGroup, abort: boolean): void {
		const span = hooks.groupSpan(entry.group);
		const wholeEnd = hooks.groupWholeEnd(entry.group);
		if (abort) this.#evict(entry);
		else this.#unlink(entry);
		this.#uncache(entry, true);
		if (wholeEnd !== undefined && wholeEnd > entry.group.start + 1n)
			for (const gap of runGaps(this.#retiredSkips, entry.group.start + 1n, wholeEnd))
				this.#skipReceived(gap.start, gap.end, entry.arrived);
		if (!entry.fetched && span.started && !span.failed) this.#depart(entry, entry.unverified ? {} : span);
	}

	// Whether cached group `entry` outlived the track's max age by its own arrival here with nothing
	// that would ever judge it against the publisher's live edge: no subscription feeds this copy past
	// it and no successor arrived or departed. Upstream may since have moved on,
	// so the group expires from new reads into a miss rather than this copy answering it stale. A feed or
	// a successor since does not make it fresh again (see {@link #markLapsed}). Judged for a read opened at
	// `opened`: a group that arrived since may be the answer to it, so it stays. Mirrors the Rust
	// `TrackState::unfed_expired`.
	#unfedExpired(entry: CachedGroup, opened: Instant): boolean {
		// A closed copy can ask for nothing again, so it serves what it holds: `#answers` judged its age
		// before the read got here.
		if (this.#state.closed.peek() !== undefined || !entry.arrived.lt(opened)) return false;
		return (
			entry.lapsed === true ||
			(this.#arrivedAbove(entry.group.start) === undefined && this.#lapses(entry, () => undefined))
		);
	}

	// When the immediate successor of `key` arrived: the live group cached above it, or one the cache let
	// go of below that. Mirrors the Rust `TrackState::arrived_above`.
	#arrivedAbove(key: bigint): Instant | undefined {
		let above: CachedGroup | undefined;
		const keys = this.#keys;
		for (let i = keyIndex(keys, key + 1n); i < keys.length && !above; i++) {
			// Only a live group succeeds it: a fetched one says nothing of where the feed is.
			const entry = this.#cached.get(keys[i]);
			if (entry && succeeds(entry)) above = entry;
		}
		return this.#arrivedBelow(key, above);
	}

	// {@link #arrivedAbove}, whose live group cached above `key` is `above`.
	#arrivedBelow(key: bigint, above: CachedGroup | undefined): Instant | undefined {
		const gone = this.#departed[lowerBound(this.#departed, key + 1n)];
		return gone && (!above || gone.start < above.group.start) ? gone.arrived : above?.arrived;
	}

	// Whether cached group `entry` is past the track's max age now: since its successor arrived, at `above`,
	// looked up only for a group that could be, or since it did with no successor and no feed past it. One
	// still arriving is the publisher's to finish, except for the declared final group, which no
	// subscription can feed the copy past.
	//
	// Only on a copy whose wire answers a range by its start, which can ask for the group again: over an
	// older wire, a subscription starts at the latest group, so a miss would lose it instead. Mirrors the
	// Rust `TrackState::lapses`.
	#lapses(entry: CachedGroup, successor: () => Instant | undefined): boolean {
		const maxAge = this.#state.info.peek()?.maxAge;
		if (!this.#wire || !this.#proven || !maxAge) return false;
		const end = this.#state.end.peek()?.at;
		if (
			!entry.fetched &&
			entry.group.closed.peek() === undefined &&
			end &&
			finalKey(end) === entry.group.start + 1n
		)
			return !now().since(entry.arrived).lt(maxAge);
		if (entry.group.closed.peek() !== null) return false;
		const above = successor();
		if (above === undefined && this.#feedsFrom(entry.group.start)) return false;
		return !now()
			.since(above ?? entry.arrived)
			.lt(maxAge);
	}

	// Remember which groups cached below `below` are past the track's max age, before a group landing
	// there starts their clock over. Costs only the groups whose successor a landing at `below` becomes.
	// Mirrors the Rust `TrackState::mark_lapsed`.
	#markLapsed(below: bigint): void {
		if (!this.#wire || !this.#proven || !this.#state.info.peek()?.maxAge) return;
		const keys = this.#keys;
		for (let i = keyIndex(keys, below) - 1; i >= 0; i--) {
			const entry = this.#cached.get(keys[i]);
			if (!entry) continue;
			if (!entry.lapsed && this.#lapses(entry, () => this.#arrivedAbove(keys[i]))) entry.lapsed = true;
			if (succeeds(entry)) return;
		}
	}

	// Remember which groups that sat here with no feed past them are past the track's max age, before a
	// new feed takes over: upstream may have moved on from any of them, not only the newest. One a feed
	// already reaches past is judged against that feed's live edge instead. Walks down from the newest, so
	// each finds its successor at once. Mirrors the Rust `TrackState::mark_unfed_lapsed`.
	#markUnfedLapsed(): void {
		if (!this.#wire || !this.#proven || !this.#state.info.peek()?.maxAge) return;
		const feed = this.#wire.served?.feed;
		const fed = feed ? feed.find((run) => run.end === UNBOUNDED)?.start : 0n;
		let successor: CachedGroup | undefined;
		for (const key of this.#keys.toReversed()) {
			const entry = this.#cached.get(key);
			if (!entry) continue;
			if (!entry.lapsed && (fed === undefined || key < fed))
				entry.lapsed = this.#lapses(entry, () => this.#arrivedBelow(key, successor));
			if (succeeds(entry)) successor = entry;
		}
	}

	// Whether this closed copy no longer answers a new read for cached group `key`, which goes upstream
	// instead: the group is past the track's max age by what reached the copy. Nothing feeds it any more,
	// so one with no successor counts from its own arrival. Mirrors the Rust `TrackState::lapsed`.
	#lapsed(key: bigint): boolean {
		const maxAge = this.#state.info.peek()?.maxAge;
		const entry = this.#cached.get(key);
		if (!this.#proven || !maxAge || !entry) return false;
		if (entry.lapsed) return true;
		if (
			!now()
				.since(this.#arrivedAbove(key) ?? entry.arrived)
				.lt(maxAge)
		)
			return true;
		// The media clock: the newest content above presents a whole max age past where the group ends.
		const edge = this.#mediaEdge(key);
		const reach = this.#mediaReach(entry);
		return edge !== undefined && reach !== undefined && edge - reach >= maxAge.asMillis();
	}

	// The newest timestamp above `key`, in milliseconds: the newest live group's latest frame, or the start
	// of a later one upstream reported. Mirrors the Rust `TrackState::live_edge`.
	#mediaEdge(key: bigint): number | undefined {
		const scale = this.#state.info.peek()?.timescale;
		if (scale == null) return undefined;
		let edge: number | undefined;
		const keys = this.#keys;
		for (let i = keys.length - 1; i >= 0 && keys[i] > key && edge === undefined; i--) {
			const entry = this.#cached.get(keys[i]);
			if (entry && succeeds(entry)) edge = hooks.groupSpan(entry.group).latest?.asMillis();
		}
		const reported = this.#state.dropsAnchors.peek() ? undefined : reportedKey(this);
		if (reported === undefined || reported <= key || this.#state.drops.at(reported)?.reason === "skip") return edge;
		return Math.max(edge ?? 0, (Number(reported) * 1000) / scale);
	}

	// Where cached group `entry` stops presenting, in milliseconds: its own end, or else the first start
	// above it. Mirrors the Rust `TrackState::reach`.
	#mediaReach(entry: CachedGroup): number | undefined {
		const scale = this.#state.info.peek()?.timescale;
		const end = hooks.groupWholeEnd(entry.group);
		if (end !== undefined && scale != null) return (Number(end) * 1000) / scale;
		const stamps = this.#stamps;
		for (let i = lowerBound(stamps, entry.group.start + 1n); i < stamps.length; i++) {
			const above = this.#cached.get(stamps[i].start);
			if (stamps[i].from !== "held" || (above && !(above.group.closed.peek() instanceof Error)))
				return stamps[i].stamp.asMillis();
		}
		return undefined;
	}

	// Whether a live subscription feeds this copy from `key` onward, which brings its successor or
	// says the track ended. A run the feed serves to an end does not, nor does a copy no wire feeds.
	// Mirrors the Rust `Fed::feeds_from`.
	#feedsFrom(key: bigint): boolean {
		if (!this.#wire) return false;
		if (this.#wire.served?.bounded === true) return false;
		const feed = this.#wire.served?.feed;
		return feed === undefined || feed.some((run) => run.start <= key && run.end === UNBOUNDED);
	}

	// Let cached group `key` go if it expired unfed for a read opened at `opened` (see
	// {@link #unfedExpired}), leaving readers already holding it to read on. Returns whether it did.
	#expireUnfed(key: bigint, opened: Instant): boolean {
		const entry = this.#cached.get(key);
		if (!entry || !this.#unfedExpired(entry, opened)) return false;
		this.#letGo(entry, false);
		if (entry.group.closed.peek() === undefined) this.#detach(entry.group);
		return true;
	}

	// The pool tick a run given up now expires at, undefined when none does. Rounded up to a quarter
	// of the window, so runs given up together stay one entry and a run is forgotten no sooner than
	// the window after it was given up. Mirrors the Rust `Drops::expiry`.
	#dropExpiry(): number | undefined {
		const pool = this.#account.pool;
		const window = pool.expiryTicks;
		if (window === undefined) return undefined;
		const quarter = Math.max(1, Math.floor(window / 4));
		return (Math.floor(pool.now() / quarter) + 1) * quarter + window;
	}

	// Whether giving `[start, end)` up as `hole` now repeats the last verdict.
	#repeats(start: bigint, end: bigint, hole: Hole | "lost"): boolean {
		const last = this.#lastVerdict;
		if (!last || start < last.start || last.end < end) return false;
		if (last.hole === "lost" || hole === "lost") return last.hole === hole;
		const run = { start, end };
		return sameHole({ ...last.hole, ...run }, { ...hole, ...run }) && last.expires === this.#dropExpiry();
	}

	// Forget the last verdict if it names any of `[start, end)`, which changes.
	#forgetVerdict(start: bigint, end: bigint): void {
		const last = this.#lastVerdict;
		if (last && last.start < end && start < last.end) this.#lastVerdict = undefined;
	}

	// The runs in `[start, end)` an upstream drop saying `hole` now would leave as they are: they
	// carry it already, for as long as saying it now keeps it. Mirrors the Rust `Drops::unnamed`.
	#carrying(start: bigint, end: bigint, hole: Hole): Run[] {
		const same: DropRun = { ...hole, start, end };
		const held = this.#state.drops.overlapping(start, end).filter((run) => sameHole(run, same));
		const expires = this.#dropExpiry();
		if (expires === undefined) return held;
		return held.flatMap((run) =>
			this.#dropsBorn
				.overlapping(run.start, run.end)
				.filter((born) => born.expires >= expires)
				.map((born) => ({ start: max(born.start, run.start), end: min(born.end, run.end) })),
		);
	}

	// Give up `[start, end)` as `hole` says, or forget it without one, dating each run against the
	// pool's idle window. Mirrors the Rust
	// `TrackState::change_drops`.
	#setDrops(start: bigint, end: bigint, hole?: Hole, source?: Run | Instant): void {
		this.#forgetVerdict(start, end);
		const skip = !this.#copy && hole?.reason === "skip";
		// A drop the publisher now calls a skip is a new verdict, even below the append boundary.
		const superseded =
			skip && !(source instanceof Instant)
				? this.#state.drops.overlapping(start, end).filter((run) => run.reason !== "skip")
				: [];
		this.#state.drops.set(start, end, hole);
		if (hole) this.#freshSkips.changed(start);
		if (skip) {
			const at = now();
			const age = this.#state.info.peek()?.maxAge;
			if (age?.gt(Duration.ZERO)) {
				// Retracting a live group is a new skip even below the append boundary.
				const from = source === undefined ? start : max(start, this.#appended ?? 0n);
				for (const gap of runGaps(this.#retiredSkips, from, end))
					this.#freshSkips.protect(gap, at, age, source instanceof Instant ? source : undefined);
				for (const run of superseded) {
					const below = { start: max(run.start, start), end: min(run.end, from) };
					if (below.start < below.end) this.#freshSkips.protect(below, at, age);
				}
			}
			this.#retiredFresh.transfer(start, end, this.#freshSkips, at);
			cutRun(this.#retiredSkips, start, end);
		} else if (!hole) this.#freshSkips.runs.set(start, end);
		this.#retireCut();
		if (hole?.reason === "skip") {
			const largest = this.#state.largest.peek()?.group;
			if (largest !== undefined && start <= largest && largest < end && this.#state.largestGroup === "open") {
				for (const state of [this.#state, ...this.#sinks]) state.largestGroup = "skipped";
			}
		}
		const expires = this.#dropExpiry();
		if (!hole) this.#dropsBorn.set(start, end);
		else if (expires !== undefined) {
			this.#dropsBorn.set(start, end, { start, end, expires, stale: hole.maxAge !== undefined });
			this.#dropsOldest = Math.min(this.#dropsOldest ?? expires, expires);
		}
		this.#trimDrops(source && !(source instanceof Instant) ? { span: source, key: start } : undefined);
		this.#account.dropsChanged();
		if (hole) this.#debtChanged();
	}

	#debtChanged(committed = false): void {
		for (const fn of this.#debtWatchers) fn(committed);
	}

	// Keep the highest runs below the edge. Which payloads are still cached
	// must not decide which skips a late reader sees.
	#trimDrops(answer?: { span: Run; key: bigint }): void {
		if (this.#wire) {
			if (this.#state.drops.size > MAX_FINAL_RUNS) this.#forgetDrops(excessDrops(this.#state.drops.all));
			if (this.#dropsBorn.size > MAX_FINAL_RUNS) this.#forgetDrops(excessDrops(this.#dropsBorn.all));
			return;
		}
		if (this.#copy) return;
		const at = now();
		this.#freshSkips.prune(at);
		this.#trimRetired(at);
		const drops = this.#state.drops;
		while (Math.max(drops.size, this.#dropsBorn.size) > MAX_FINAL_RUNS) {
			const run = this.#freshSkips.victim(drops.all, this.#received, answer);
			if (!run) break;
			if (drops.size <= MAX_FINAL_RUNS) run.end = min(run.end, this.#dropsBorn.at(run.start)?.end ?? run.end);
			this.#forgetDrops([run]);
		}
	}

	#trimRetired(at: Instant): void {
		this.#retiredFresh.prune(at);
		while (this.#retiredSkips.length > MAX_FINAL_RUNS) {
			const run = this.#retiredFresh.victim(this.#retiredSkips, UNBOUNDED);
			if (!run) break;
			cutRun(this.#retiredSkips, run.start, run.end);
		}
	}

	// Forget the runs given up longer than the pool's idle window before tick `now`; walks the set
	// only once its oldest run is due, which a quarter of the window separates from the next.
	#expireDrops(tick: number): boolean {
		const at = now();
		const revision = this.#state.drops.revision;
		if (this.#dropsOldest === undefined || tick < this.#dropsOldest) {
			if (this.#freshSkips.expired(at) || this.#retiredFresh.expired(at)) this.#trimDrops();
			return revision !== this.#state.drops.revision;
		}
		const kept = this.#keptDrops();
		const expired = this.#dropsBorn.all
			.filter((run) => tick >= run.expires && run.start < kept && !this.#pinsDrops(run.start))
			.map(({ start, end }) => ({ start, end: min(end, kept) }));
		// An expiry tick may span both drops and skips. Without a history handler
		// keep the skips in the bounded map and stop dating them against idle time,
		// through close too, as in Rust: undated, they no longer hold the pool account.
		const liveOnly = !this.#copy && !this.#fills.serving;
		const forgotten = liveOnly
			? expired.flatMap(({ start, end }) =>
					runGaps(
						this.#state.drops.overlapping(start, end).filter((held) => held.reason === "skip"),
						start,
						end,
					),
				)
			: expired;
		if (liveOnly && expired.length) this.#dropsBorn.clear(expired);
		this.#forgetDrops(forgotten);
		// Expiring the middle of a verdict can leave two runs.
		this.#trimDrops();
		this.#dropsOldest = undefined;
		for (const run of this.#dropsBorn.all) {
			if (run.start < kept && !this.#pinsDrops(run.start))
				this.#dropsOldest = Math.min(this.#dropsOldest ?? run.expires, run.expires);
		}
		return revision !== this.#state.drops.revision;
	}

	// Read the skips before clearing them. Only the publisher's writer remembers
	// retired skips. Readers ask its history handler for an authoritative answer.
	#forgetDrops(runs: readonly Run[]): void {
		if (!runs.length) return;
		if (runs.length === 1) this.#dropsBorn.set(runs[0].start, runs[0].end);
		else this.#dropsBorn.clear(runs);
		const at = now();
		const forgotten = runs.map(({ start, end }) => {
			const skipped =
				this.#proven || !this.#copy
					? this.#state.drops
							.overlapping(start, end)
							.filter((held) => held.reason === "skip")
							.map((held) => ({ start: max(held.start, start), end: min(held.end, end) }))
					: [];
			if (!this.#copy) {
				for (const skip of skipped) {
					cutRun(this.#produced, skip.start, skip.end);
					insertRun(this.#retiredSkips, skip.start, skip.end);
					this.#freshSkips.transfer(skip.start, skip.end, this.#retiredFresh, at);
				}
			}
			return { start, end, skipped: this.#proven ? skipped : [] };
		});
		if (!this.#copy) this.#trimRetired(at);
		for (const run of runs) {
			this.#forgetVerdict(run.start, run.end);
			// Below the newest group received, a fill is asked for it already.
			this.#recoverable(max(run.start, this.#received), run.end);
		}
		if (runs.length === 1) this.#state.drops.set(runs[0].start, runs[0].end);
		else this.#state.drops.clear(runs);
		this.#forgot(forgotten);
	}

	// Whether a cached group protects the run above it, which holds `key`, from idle expiry, up to
	// the track-wide limit, so two cached groups never lose what lies between them. A received copy
	// keeps only a skip, which no upstream takes back: forgotten between groups it still serves, each
	// gap would cost its readers a request. It can ask upstream again about any other verdict.
	// Mirrors the Rust `TrackState::pins_drops`.
	#pinsDrops(key: bigint): boolean {
		const run = this.#pinnable(key);
		return run !== undefined && run.start > 0n && this.#cached.has(run.start - 1n);
	}

	// The run holding `key` that a cached group directly below it keeps; see `#pinsDrops`.
	#pinnable(key: bigint): Run | undefined {
		if (!this.#wire) return this.#state.drops.keysAt(key);
		const run = this.#state.drops.at(key);
		return run?.reason === "skip" ? run : undefined;
	}

	// Account `forgotten`, runs a reclaim took out of the drop set, in the arrivals as an evicted
	// group stays: the publisher accounted for them, so neither the tail nor a reader waits on
	// them again, and a reader that wants one asks a fill or judges it by its budget. On a copy
	// whose wire names every start the run alone is accounted, since a gap below it is still owed.
	// Otherwise a reclaim never adds a run to the arrivals: a run touching no accounted one takes
	// the gap below it too, given up early as a fold would. Nothing below the tail's floor is
	// accounted, since accounting it would lower the floor onto gaps nobody waited for. Without a
	// declared start the lowest arrival stands in for that floor, which a lower one still moves
	// down, so a run reaching it extends it down instead: that opens no gap. A proven copy accounts
	// the keys of each run's `skipped`, its skips, under its floor too, leaving the lowest arrival where
	// the feed began: a start moved below them owes the live feed none of them, since the publisher
	// reported them already. Only a skip, which is final: a newer upstream subscription
	// judges a drop there afresh. Mirrors the Rust `TrackState::forget_drops`.
	#forgot(forgotten: readonly (Run & { skipped: readonly Run[] })[]): void {
		const at = now();
		let accounted = false;
		for (const run of forgotten) {
			const floor = this.#tailFloor();
			const lowest = this.#arrivals.lowest();
			const reaches =
				this.#feedStart() === undefined && lowest !== undefined && run.start < lowest && lowest <= run.end;
			let start = reaches ? run.start : max(run.start, floor);
			if (start < run.end) {
				// The highest run starting at or below the run's end touches it when it ends at or past
				// its start; otherwise it is the run below.
				const below = this.#arrivals.endBelow(run.end);
				if (!this.#proven && (below === undefined || below < start))
					start = below === undefined ? floor : max(below, floor);
			}
			const cut = min(run.end, floor);
			const under = run.skipped
				.filter((skip) => skip.start < cut)
				.map((skip) => ({ start: skip.start, end: min(skip.end, cut) }));
			// A skip reaching the run joins it in one insertion: inserted alone at the arrivals' bound,
			// it would be the lowest run, forgotten at once with every key under it.
			let joined = start;
			for (let last = under.at(-1); start < run.end && last && last.end >= joined; last = under.at(-1)) {
				joined = min(joined, last.start);
				under.pop();
			}
			if (start < run.end) under.push({ start: joined, end: run.end });
			// Only the keys from the start of the run itself move the lowest arrival.
			for (const keys of under) this.#arrivals.accountUnder(keys.start, keys.end, start, at);
			accounted ||= under.length > 0;
		}
		if (!accounted) return;
		// Only a gap folds, so an in-order feed never reads the subscription.
		if (this.#arrivals.hasGaps()) this.#arrivals.expire(at, this.#grace());
		this.#owe();
	}

	// Where the runs a reclaim may forget end: every run on a received copy, but only those below an
	// open local track's edge, since one above it is what lets its declared end be reached (see
	// `reaches`). A local producer gives up only what it chose to. Mirrors the Rust `kept_drops`,
	// except that a closed track's dated runs can all expire here too.
	#keptDrops(): bigint {
		return this.#wire || this.#state.closed.peek() !== undefined ? UNBOUNDED : this.#received;
	}

	// The runs in `[from, to)` below `#keptDrops` were kept and are now reclaimable: date the oldest
	// so the next idle scan finds it, and have the sweep visit the track for them.
	#rearmDrops(from: bigint, to = UNBOUNDED): void {
		const end = min(to, this.#keptDrops());
		if (from >= end) return;
		const runs = this.#dropsBorn.overlapping(from, end);
		for (const run of runs) this.#dropsOldest = Math.min(this.#dropsOldest ?? run.expires, run.expires);
		if (this.#state.drops.overlapping(from, end).length > 0) this.#account.pool.register(this.#account);
	}

	static {
		hooks.pendingTrack = (name, broadcastClosed) => {
			const producer = new Producer(name, PENDING);
			producer.#broadcastClosed = broadcastClosed;
			return producer;
		};
		hooks.subscribeIn = (producer, options = Subscription.default(), audience) => {
			const sink = new TrackState(options);
			producer.#addSink(sink, audience);
			return makeSubscriber(producer.name, sink);
		};
		hooks.producedRuns = (producer) => producer.#produced.length;
		hooks.fillDropRuns = (producer) => producer.#fillDrops.length;
		hooks.poolTrack = (producer, pool, edges) => {
			if (!producer.#account.empty || producer.#state.drops.size > 0)
				throw new Error("track already caches groups");
			producer.#account = producer.#openAccount(pool, edges);
			if (!edges) return;
			// Each lives as long as the producer, so neither is disposed.
			producer.#requested.subscribe(() => producer.#rankEdge());
			producer.#state.info.subscribe(() => producer.#rankEdge());
			producer.#rankEdge();
		};
		hooks.metaTrack = (producer) => {
			if (producer.#cache.size > 0 || producer.#received > 0n) throw new Error("track already holds groups");
			producer.#meta = true;
		};
		hooks.payloadTrack = (producer) => {
			if (producer.#state.info.peek()) throw new Error("track already accepted");
			producer.#meta = false;
		};
		hooks.handOver = (from, to) => from.#handOver(to);
		hooks.subscribing = (producer) => producer.#subscribing;
		hooks.requested = (producer) => producer.#requested;
		unlive = (producer, sink) => producer.#unlive(sink);
		apart = (producer, sink, history) => producer.#history(sink, history);
		hooks.historyTrack = (producer) => {
			producer.#copy = true;
		};
		hooks.cacheTrack = (producer) => {
			producer.#wire = undefined;
			// The next feed says again how far back it reaches, and that it follows the live edge.
			producer.#oldest = undefined;
			producer.#latest = undefined;
			producer.#latestFrom = undefined;
			producer.#placing++;
			// Nothing feeds the tail anymore, so it owes nothing and readers end at the boundary.
			for (const state of [producer.#state, ...producer.#sinks]) {
				state.owed.set(false);
				state.startChanged.update((rev) => rev + 1);
			}
			producer.#endLargest();
		};
		hooks.refuseLive = (producer, edge, error) => {
			for (const sink of producer.#sinks) {
				if (sink.fetch) continue;
				const ranges = sink.update.peek()?.ranges ?? [{}];
				const span = wireSpan(ranges);
				if (bounded(ranges) && span.end !== undefined && span.end <= edge) continue;
				closeTrackState(sink, error);
			}
		};
		fillEdge = (producer) =>
			(!producer.#wire && producer.#state.info.peek()?.ietf !== undefined) || producer.#complete()
				? producer.#state.largest.peek()?.group
				: undefined;
		ownDroppedEdge = (producer) => producer.#ownDroppedEnd(producer.#received);
		boundedMisses = (producer, end) => producer.#boundedMisses(end);
		scopedDrops = (producer) => producer.#wire?.dropped ?? [];
		hooks.receiveTrack = (producer, starts = {}) => {
			// A new feed's answer says afresh where the live feed is.
			producer.#wire = { starts, served: producer.#wire?.served };
			producer.#lastVerdict = undefined;
			producer.#copy = true;
			producer.#placing++;
		};
		hooks.judgeUnder = (producer, budget) => {
			producer.#judging = Math.min(producer.#judging ?? budget, budget);
		};
		judgingOf = (producer) => producer.#judging;
		hooks.answerEdge = (producer) => {
			if (!producer.#wire || producer.#wire.edge) return;
			producer.#wire.edge = true;
			for (const state of [producer.#state, ...producer.#sinks]) state.startChanged.update((rev) => rev + 1);
		};
		knowsEdge = (producer) =>
			(!producer.#copy && producer.#state.info.peek() !== undefined) ||
			producer.#wire?.edge === true ||
			producer.#state.closed.peek() !== undefined ||
			producer.#state.end.peek() !== undefined;
		vouchesEdge = (producer) =>
			(!producer.#copy && producer.#state.info.peek() !== undefined) ||
			producer.#wire?.edge === true ||
			producer.#endProvesEdge();
		hooks.receiveGroup = (producer, { start: sequence, offset: start, fill }) =>
			producer.#createGroup(sequence, start, { fetched: fill !== undefined, budget: fill });
		hooks.arrivingGroup = (producer, key) => {
			const group = producer.#cached.get(key)?.group;
			if (!group || group.closed.peek() !== undefined) return undefined;
			return { settled: group.closed, release: hooks.holdGroup(group) };
		};
		hooks.skippedOn = (producer, start, end) => skippedIn(producer.#state.drops, start, end);
		hooks.unprovenOn = (producer, start, end) => intersect(scopedDrops(producer), start, end);
		hooks.arrivingIn = (producer, start, end) =>
			cachedIn(producer, start, end).filter(
				(key) => producer.#cached.get(key)?.group.closed.peek() === undefined,
			);
		sourceStart = (producer) => producer.#wire?.served && producer.#feedStart();
		joinFloor = (producer) => (producer.#wire?.served?.limited ? undefined : sourceStart(producer));
		vouchedFeed = (producer) => producer.#wire?.served && producer.#vouchedFeed();
		unaskedRuns = (producer, named, asked) => producer.#unasked(named, asked);
		keysOf = (producer) => producer.#keys;
		stampsOf = (producer) => producer.#stamps;
		departedOf = (producer) => producer.#departed;
		wholeAt = (producer, key) => {
			const entry = producer.#cached.get(key);
			return entry && hooks.groupWholeEnd(entry.group);
		};
		belowFloor = (producer, floor) => {
			const keys = producer.#keys;
			const key = keys[keyIndex(keys, floor) - 1];
			const entry = key === undefined ? undefined : producer.#cached.get(key);
			if (key === undefined || entry === undefined) return undefined;
			if (key + 1n !== floor && hooks.groupWholeEnd(entry.group) !== floor) return undefined;
			return { key, group: entry.group };
		};
		unplacingAt = (producer, time) => {
			const keys = producer.#keys;
			const key = keys[keyIndex(keys, time + 1n) - 1];
			const entry = key === undefined ? undefined : producer.#cached.get(key);
			return entry && !placesAt(producer, entry.group.start, time) ? entry.group : undefined;
		};
		filledAt = (producer, key) => producer.#cached.get(key)?.fetched === true;
		unplacedFromAt = (producer, key) => {
			const entry = producer.#cached.get(key);
			return entry === undefined ? 0n : hooks.groupUnplacedFrom(entry.group);
		};
		wholeAround = (producer, key) => {
			const keys = producer.#keys;
			const index = keyIndex(keys, key);
			if (index === 0 || keys[index] === key) return undefined;
			const start = keys[index - 1];
			const end = wholeAt(producer, start);
			return end !== undefined && key < end ? { start, end } : undefined;
		};
		openAround = (producer, key) => {
			const keys = producer.#keys;
			const index = keyIndex(keys, key);
			if (index === 0 || keys[index] === key) return undefined;
			const group = producer.#cached.get(keys[index - 1])?.group;
			return group && group.closed.peek() === undefined ? group.closed : undefined;
		};
		outsideSpans = (producer, start, end) => producer.#outsideSpans(start, end);
		lowestArrival = (producer) => producer.#arrivals.lowest();
		arrivedIn = (producer, start, end) => producer.#arrivals.accounted(start, end);
		timeAnchors = (producer) => ({
			atKeys: producer.#startsAtKeys,
			starts: producer.#timeStarts,
			answersEdge: producer.#answersEdge,
			// Until the end is reached with its tail settled, the session may still ask, and a publisher may
			// answer a range as late as the end: a live join waits on its answer for exactly as long as the
			// read cannot end. Mirrors the Rust `TrackState::awaits_oldest`.
			awaitsOldest:
				producer.#answersEdge && producer.#state.outcome.peek() === undefined && !producer.#complete(),
			oldest: producer.#oldest,
			latest: producer.#latest,
			latestFrom: producer.#latestFrom,
			placing: producer.#placing,
		});
		tailAsks = (producer) => producer.#tailAsks();
		tailAsksOf = (producer, window) => {
			const end = producer.#state.end.peek();
			return end !== undefined && window.wantsTail(finalKey(end.at) - 1n) ? producer.#tailAsks() : [];
		};
		hooks.startsAtKeys = (producer) => {
			producer.#startsAtKeys = true;
			producer.#placing++;
		};
		hooks.timeStarts = (producer, starts) => {
			const merged = new Map<bigint, TimeStart>();
			for (const [time, start] of starts) {
				const held = merged.get(time) ?? { past: false };
				merged.set(time, held);
				if (start !== undefined) held.start = held.start === undefined ? start : min(held.start, start);
				if (start === undefined || start > time) held.past = true;
			}
			const last = producer.#timeStarts;
			const same =
				merged.size === last.size &&
				[...merged].every(([time, held]) => {
					const was = last.get(time);
					return was?.start === held.start && was?.past === held.past;
				});
			const answered = producer
				.#tailAsks()
				.filter((time) => timeStartContaining(merged.get(time), time) !== undefined);
			// An ended copy's probe may repeat what the live subscription said before the end.
			if (same && answered.length === 0) return;
			for (const time of answered) producer.#tailAnswered.add(time);
			// One below the largest is never asked again, so an upstream naming ever later ones holds none.
			const largest = producer.#state.largest.peek()?.group ?? 0n;
			for (const time of producer.#tailAnswered) if (time < largest) producer.#tailAnswered.delete(time);
			producer.#timeStarts = merged;
			producer.#startedAt.clear();
			for (const [time, { start }] of merged) {
				if (start === undefined || start > time) continue;
				const times = producer.#startedAt.get(start);
				if (times) times.push(time);
				else producer.#startedAt.set(start, [time]);
			}
			producer.#placing++;
			// The answer may place a time start an ordered read waits at.
			for (const state of [producer.#state, ...producer.#sinks]) state.timelineChanged.update((rev) => rev + 1);
			producer.#endLargest();
		};
		hooks.dropsRevision = (producer) => producer.#state.drops.revision;
		hooks.skippedSince = (producer, group, revision) => producer.#state.drops.skippedSince(group, revision);
		hooks.watchSkips = (producer, groups) => producer.#state.drops.watchSkips(groups);
		hooks.askAgain = (producer) => producer.#retractions.update((count) => count + 1);
		hooks.retractions = (producer) => producer.#retractions;
		answeredEmpty = (producer, time) => timeStartContaining(producer.#timeStarts.get(time), time) === "before";
		countAsks = (producer, sink, times) => producer.#countAsks(sink, times);
		hooks.awaitEdge = (producer) => {
			producer.#answersEdge = true;
		};
		hooks.reportOldest = (producer, oldest) => {
			const held = producer.#oldest;
			// Unchanged wakes nobody.
			if (held?.group === oldest?.group && held?.through === oldest?.through) return;
			producer.#oldest = oldest;
			// A reader's join waiting on the upstream's answer places now.
			for (const state of [producer.#state, ...producer.#sinks]) state.startChanged.update((rev) => rev + 1);
		};
		hooks.reportLatest = (producer, latest) => {
			const held = producer.#latest;
			// Unchanged wakes nobody.
			if ((held === undefined) === (latest === undefined) && held?.through === latest?.through) return;
			producer.#latest = latest;
			producer.#latestFrom = producer.#state.largest.peek()?.group;
			// A reader's join waiting on the upstream's answer places now.
			for (const state of [producer.#state, ...producer.#sinks]) state.startChanged.update((rev) => rev + 1);
		};
		hooks.producerLargest = (producer) => producer.#state.largest;
		hooks.askProducer = (producer, ask) => producer.#ask(ask);
		hooks.requestProducer = (producer, signal) => producer.#request(signal);
		hooks.endTrack = (producer, end) => producer.#endPending(end);
		hooks.settleTail = (producer) => producer.#settleTail();
		hooks.finishReaders = (producer) => {
			for (const sink of producer.#sinks) {
				if (sink.outcome.peek() === undefined) sink.outcome.set(null);
			}
		};
		hooks.tailGrace = (producer) => producer.#grace();
		hooks.proveTrack = (producer) => {
			producer.#proven = true;
			producer.#arrivals.prove();
		};
		provenOf = (producer) => producer.#proven;
		absentOf = (producer) => producer.#state.absent;
		hooks.onTrackIdle = (producer, withdraw) => {
			producer.#withdrawQueued = withdraw;
		};
		hooks.requestFills = (producer, handlers) => requestsOf(producer.#fills, handlers);
		hooks.serveTrack = (producer, renew, handlers) => producer.#serve(renew, handlers);
		hooks.releaseTrack = (producer) => producer.#close(undefined, true);
		hooks.abortTrack = (producer, error) => producer.#close(error);
		hooks.cutTrack = (producer, error) => producer.#close(error, false, true);
		hooks.absentTrack = (producer, error) => {
			if (producer.#state.closed.peek() !== undefined) return;
			producer.#state.absent = true;
			producer.#close(error ?? new NotFound(`track ${producer.name}`));
		};
		hooks.trackReleased = (producer) => producer.#state.closed;
		hooks.trackFinished = (producer) => producer.#state.end.peek() !== undefined;
		hooks.onTrackRelease = (producer, listener) => producer.#onRelease.push(listener);
		hooks.homeTrack = (producer, closed) => {
			producer.#home = closed;
		};
		hooks.trackCut = (producer) => {
			if (!producer.#servesHistory) return undefined;
			const closed = producer.#state.closed.peek();
			return { edge: producer.#edge ?? 0n, error: closed instanceof Error ? closed : undefined };
		};
		hooks.onHistoryEnd = (producer, fn) => {
			if (producer.#fillsEnded.peek() !== undefined) fn();
			else producer.#onHistoryEnd.push(fn);
		};
		hooks.onUnkept = (producer, fn) => {
			producer.#onUnkept.push(fn);
			producer.#checkUnkept();
		};
		hooks.trackAnswers = (producer, read, handled) => producer.#answers(read, handled);
		hooks.legacyGap = (producer, start, end) => producer.#drop(start, end, { reason: "old" }, "preserve");
		hooks.dropTrackGroups = (producer, start, end, hole) => producer.#drop(start, end, hole, "abort");
		hooks.skipHistory = (producer) => ({
			fresh: producer.#freshSkips.runs.size + producer.#retiredFresh.runs.size,
			retired: producer.#retiredSkips.length,
		});
		hooks.skipTrackGroups = (producer, start, end) => producer.#skipReceived(start, end, "received");
		hooks.loseTrackGroups = (producer, start, end) => producer.#lose(start, end);
		hooks.fillsOwe = (producer, start, end) => producer.#fills.owing(start, end);
		hooks.hasScopedDrops = (producer) => scopedDrops(producer).length > 0;
		hooks.appendNext = (producer) => producer.#appendAt(producer.#received);
		hooks.createEmpty = (producer, key) => producer.#createGroup(key, 0, { replace: true });
		hooks.createFetched = (producer, key) => producer.#createGroup(key, 0, { fetched: true });
		hooks.createGroup = (producer, frame) => producer.#create(frame);
		hooks.appendEmpty = (producer, start) => producer.#appendAt(producer.#keyOf(start));
		hooks.supersedeStale = (producer) => {
			const held = producer.#state.drops.all.filter((run) => run.maxAge !== undefined);
			for (const run of held) producer.#setDrops(run.start, run.end);
		};
		hooks.dropAnchors = (producer) => {
			for (const state of [producer.#state, ...producer.#sinks]) state.dropsAnchors.set(true);
		};
		hooks.startTrack = (producer, served) => {
			if (!producer.#wire) throw new Error("only a wire subscription declares a start");
			producer.#settle();
			// What sat here unfed may be long past at the publisher, whatever this feed brings.
			producer.#markUnfedLapsed();
			producer.#wire.served =
				Object.keys(served).length === 1 && served.bounded !== undefined
					? { ...producer.#wire.served, ...served }
					: served;
			if (producer.#wire.starts.fillsFromStart === true && served.bounded !== undefined) {
				if (served.bounded) {
					producer.#legacyFeed = "bounded";
					producer.#boundedLatest = producer.#newestProduced;
				} else if (producer.#legacyFeed !== "bounded") {
					producer.#legacyFeed = "open";
					producer.#boundedLatest = undefined;
				}
			} else if (served.feed !== undefined && served.feed.length > 0) {
				const open = served.feed.find((run) => run.end === UNBOUNDED);
				if (open !== undefined) {
					if (
						producer.#legacyFeed !== "bounded" ||
						(producer.#boundedLatest !== undefined && open.start <= producer.#boundedLatest)
					) {
						producer.#legacyFeed = "open";
						producer.#boundedLatest = undefined;
					}
				} else {
					producer.#legacyFeed = "bounded";
					producer.#boundedLatest = producer.#newestProduced;
				}
			}
			producer.#owe();
			for (const state of [producer.#state, ...producer.#sinks]) state.startChanged.update((rev) => rev + 1);
			// The feed it declares may not cover a key owed until now.
			producer.#debtChanged();
		};
		hooks.restateTrack = (producer) => {
			const served = producer.#wire?.served;
			if (!served || served.restated) return;
			// The feed now reaches below the old START, so its gaps there are waited for afresh.
			if (typeof served.start === "bigint") producer.#arrivals.demand(0n, served.start, now());
			hooks.startTrack(producer, { ...served, restated: true });
		};
		hooks.cachedLargest = (producer, timescale) => producer.#cachedLargest(timescale);
		hooks.fetchState = (producer) => {
			const state = producer.#state;
			const end = state.end.peek()?.at;
			const latestKey = state.latest;
			const isLive = state.closed.peek() === undefined && (!producer.#copy || !!producer.#wire);
			const at = producer.#objectLargest;
			const timescale = state.info.peek()?.timescale;
			const group = at && cachedSource(producer, at.group);
			// groupLastTimedId can estimate from a headless copy. Never promise that bound.
			const object =
				at &&
				(!timescale
					? BigInt(at.frame)
					: group && !hooks.groupHeadless(group) && hooks.groupFrameCount(group) === at.frame + 1
						? hooks.groupLastTimedId(group, timescale)
						: undefined);
			// A finished empty group has one wire object and no frame ordinal.
			const latest =
				timescale && latestKey !== undefined && (!at || at.group < latestKey)
					? cachedSource(producer, latestKey)
					: undefined;
			const groupEnd = latest && hooks.groupWholeEnd(latest);
			const largest =
				latest && groupEnd !== undefined && hooks.groupFrameCount(latest) === 0
					? { group: latest.start, object: groupEnd - latest.start }
					: at && object !== undefined
						? { group: at.group, object }
						: undefined;
			return {
				isLive,
				latestKey,
				finalKey: end && finalKey(end),
				largest,
				reported: producer.#copy ? state.largest.peek() : undefined,
				skippedBelow: (key) => skippedBelow(state, key),
				sourced: fillsOf(producer).serving,
				keys: (start, end) => {
					const keys = keysOf(producer);
					return keys.slice(keyIndex(keys, start), keyIndex(keys, end));
				},
				group: (key) => cachedSource(producer, key),
			};
		};
		hooks.cachedDebt = (producer, key, first, last) => {
			const lacking = producer.#owedFrom(key, first);
			const group = producer.#cached.get(key)?.group;
			if (!group) return { lacking, delivered: false };
			// Judged whatever the drops say: a group given up after it delivered still delivered.
			const from = Math.max(first, hooks.groupOffset(group));
			return { lacking, delivered: from <= last && hooks.groupFrameCount(group) > from };
		};
		hooks.watchDebt = (producer, fn) => {
			producer.#debtWatchers.add(fn);
			return () => producer.#debtWatchers.delete(fn);
		};
		hooks.cachedProgress = (producer) => {
			const key = producer.#state.latest;
			const group = key === undefined ? undefined : producer.#cached.get(key)?.group;
			const committed = group ? hooks.groupFrameCount(group) : 0;
			return committed > 0 ? `${key}/${committed}` : undefined;
		};
		hooks.finishedTimedFrame = (producer, key, id, timescale) => {
			const group = producer.#cached.get(key)?.group;
			if (!group || group.closed.peek() !== null) return undefined;
			return hooks.groupTimedFrame(group, id, timescale) ?? hooks.groupFrameCount(group);
		};
		hooks.acceptedInfo = (producer) => producer.#state.info.peek();
		hooks.onTrackWanted = (producer, fn) => {
			producer.#onWanted = fn;
		};
		hooks.holdTrack = (producer) => {
			producer.#renewed = false;
			producer.#holds++;
			producer.#reportWanted();
			return () => {
				const held = producer.#successor ?? producer;
				held.#holds--;
				held.#reportWanted();
			};
		};
		hooks.reportedLargest = (producer, largest, finished) => {
			producer.#advanceObject(largest);
			const current = producer.#state.largest.peek();
			if (finished && current && current.group === largest?.group && current.frame === largest.frame)
				producer.#finishLargest(largest.group);
			else if (producer.#state.largestGroup === "skipped") producer.#endLargest();
			if (!largest || (producer.#reportedLargest ?? -1n) >= largest.group) return;
			producer.#reportedLargest = largest.group;
			// It may convict the reads below it before anything lands above them.
			if (reportedKey(producer) === undefined) return;
			for (const state of [producer.#state, ...producer.#sinks]) state.timelineChanged.update((rev) => rev + 1);
		};
		hooks.reportedGroup = (producer, group, object) => {
			producer.#reportedObject = object === undefined ? undefined : { groupId: group, objectId: object };
			producer.#advanceLargest({ group, frame: 0 });
		};
		objectLargest = (producer) => producer.#objectLargest;
		reportedObject = (producer) => producer.#reportedObject;
		written = (producer) => producer.#written;
		fillsOf = (producer) => producer.#fills;
		flightsOf = (producer, key, priority, shed) => ({
			copies: () => producer.#copies(key),
			fly: (frame, board) =>
				producer.#fills.fly(key, frame, {
					wants: (start, end) => [{ start, end }],
					priority,
					order: () => "ascending",
					// A flight's refusal reaches its rider through its answer.
					refuse: () => {},
					board,
				}),
			flies: () => producer.#fills.serving,
			shed,
		});
		cachedHolds = (producer, key, whole = false) => {
			const entry = producer.#cached.get(key);
			if (entry === undefined || entry.group.closed.peek() instanceof Error) return false;
			return !whole || !hooks.groupHeadless(entry.group);
		};
		hooks.producerHoldsGroup = (producer, key, whole) =>
			cachedHolds(producer, key, whole) && !(whole && producer.#cached.get(key)?.lapsed);
		receivedCopy = (producer) => producer.#wire !== undefined;
		reportedKey = (producer) =>
			producer.#wire !== undefined &&
			!producer.#startsAtKeys &&
			producer.#reportedLargest !== producer.#skippedLargest
				? producer.#reportedLargest
				: undefined;
		newestProduced = (producer) => producer.#newestProduced;
		boundedFeedSeen = (producer) => producer.#legacyFeed === "bounded";
		hasBoundedSink = (producer, current, key) =>
			[...producer.#sinks].some(
				(sink) =>
					sink !== current &&
					sink.closed.peek() === undefined &&
					(rangesEnd(sink.update.peek()?.ranges ?? []) ?? UNBOUNDED) <= key,
			);
		legacyBounded = (producer, current, key) => {
			if (!receivedCopy(producer) || producer.#wire?.starts.fillsFromStart !== true) return false;
			if (producer.#legacyFeed === "bounded") return true;
			if (producer.#legacyFeed === "open") return false;
			if (!hasBoundedSink(producer, current, key)) return false;
			producer.#legacyFeed = "bounded";
			producer.#boundedLatest = producer.#newestProduced;
			return true;
		};
		ietfCopy = (producer) => producer.#state.info.peek()?.ietf !== undefined;
		ownPublisher = (producer) => !producer.#copy;
		appended = (producer) => producer.#appended ?? 0n;
		// `#produced` holds only keys at or above `#appended`, so the runs stay sorted and disjoint.
		produced = (producer, start, end) => {
			const appended = producer.#appended ?? 0n;
			const runs = intersect(producer.#produced, max(start, appended), end);
			if (start < appended) runs.unshift({ start, end: min(end, appended) });
			return runs;
		};
		producedIn = (producer, start, end) => {
			if (start >= end) return false;
			const appended = producer.#appended ?? 0n;
			if (start < appended) return true;
			const runs = producer.#produced;
			const at = runsFrom(runs, start);
			return at < runs.length && runs[at].start < end;
		};
		cachedIn = (producer, start, end) => {
			if (end - start <= BigInt(producer.#cached.size)) {
				const found: bigint[] = [];
				for (let key = start; key < end; key++) if (producer.#cached.has(key)) found.push(key);
				return found;
			}
			return [...producer.#cached.keys()].filter((key) => key >= start && key < end);
		};
		cachedLanded = (producer, start, end) => {
			let landed: Instant | undefined;
			for (const key of cachedIn(producer, start, end)) {
				const arrived = producer.#cached.get(key)?.arrived;
				if (arrived && (!landed || arrived.gt(landed))) landed = arrived;
			}
			return landed;
		};
		cachedSource = (producer, key) => {
			const entry = producer.#cached.get(key);
			return entry && !(entry.group.closed.peek() instanceof Error) ? entry.group : undefined;
		};
		cachedAny = (producer, key) => producer.#cached.get(key)?.group;
		resetHolds = (producer, key, index) => {
			const entry = producer.#cached.get(key);
			return entry !== undefined && hooks.holdsReset(entry.group, index);
		};
		resetMirror = (producer, key, index) => {
			const entry = producer.#cached.get(key);
			const mirror = entry && hooks.resetReader(entry.group, index);
			if (!mirror) return undefined;
			hooks.arriveGroup(mirror, entry.arrived);
			entry.charge.touch();
			return mirror;
		};
		cachedMirror = (producer, key, from) => {
			const entry = producer.#cached.get(key);
			if (!entry || entry.group.closed.peek() instanceof Error) return undefined;
			const mirror = entry.group.mirror();
			if (hooks.groupIndex(mirror) > from) {
				mirror.close();
				return undefined;
			}
			hooks.arriveGroup(mirror, entry.arrived);
			// A cache hit is an access, restarting the group's idle window.
			entry.charge.touch();
			return mirror;
		};
		reofferCached = (producer, sink, start, end, offer) => {
			const held = new Set(sink.groups.peek().map((group) => group.start));
			for (const entry of producer.#cache) {
				const key = entry.group.start;
				if (key < start || key >= end || held.has(key) || !offer(key)) continue;
				producer.#mirror(entry, sink);
			}
		};
		reofferKeys = (producer, sink, keys) => {
			for (const key of keys) producer.#buffer(sink, key);
			const held = new Set(sink.groups.peek().map((group) => group.start));
			for (const key of keys) {
				const entry = producer.#cached.get(key);
				if (entry && !held.has(key)) producer.#mirror(entry, sink);
			}
		};
		bufferCached = (producer, sink, from) => producer.#buffer(sink, from);
		mayLand = (producer, land) => producer.#landable(land) !== undefined;
		expireUnfed = (producer, key, opened) => producer.#expireUnfed(key, opened);
		unaccounted = (producer, start, end, settled) => producer.#unaccounted(start, end, settled);
		wireFed = (producer) => producer.#wire !== undefined;
		feedFloor = (producer) => {
			if (!producer.#wire) return undefined;
			const feed = producer.#feedStart();
			return feed === "pending" ? producer.#wire.served?.requested : feed;
		};
		owedRuns = (producer, start, end) => {
			if (!producer.#wire) return [];
			const floor = feedFloor(producer);
			return producer.#landing({
				start: max(start, floor ?? 0n),
				end,
				floor: floor !== undefined,
				grace: producer.#grace(),
			});
		};
		unsettledFeedRuns = function* (producer, start, end) {
			const feed = producer.#wire?.served?.feed;
			if (feed === undefined) {
				yield* producer.#landing({ start, end, floor: true, grace: undefined });
				return;
			}
			for (const run of intersect(feed, start, end))
				yield* producer.#landing({ ...run, floor: true, grace: undefined }, true);
		};
		// No feed serving the copy owes nothing, as the Rust `TrackState::immediate_misses` finds.
		unfedRuns = (producer, start, end) =>
			producer.#wire ? producer.#landing({ start, end, floor: true, grace: producer.#grace() }, true) : [];
		awaitedRuns = (producer, start, end) =>
			producer.#wire
				? owedRuns(producer, start, end)
				: producer.#landing({ start, end, floor: true, grace: producer.#grace() });
		owedGroup = (producer, start, end) => {
			if (!producer.#wire) return undefined;
			const floor = feedFloor(producer);
			const runs = producer.#landing({
				start: max(start, floor ?? 0n),
				end,
				// A START still pending at no floor is waited on: groups arrive newest first, so the
				// feed may start below the first to arrive. Mirrors the Rust `TrackState::owed`.
				floor: floor !== undefined || producer.#feedStart() === "pending",
				grace: producer.#grace(),
			});
			for (const run of runs) return { key: run.start, folds: run.folds };
			return undefined;
		};
	}

	// The first group that may still land from the live feed, by the rule a pending tail is judged
	// by; see {@link Land}. Mirrors the Rust `TrackState::may_land`.
	#landable(land: Land): { key: bigint; folds?: Instant } | undefined {
		for (const run of this.#landing(land)) {
			if (!land.delivered?.covers(run.start, run.end)) return { key: run.start, folds: run.folds };
		}
		return undefined;
	}

	// The runs of `[start, end)` outside every cached whole group's span, where a group may still
	// start: none starts strictly inside one. Mirrors the Rust `TrackState::outside_spans`.
	#outsideSpans(start: bigint, end: bigint): Run[] {
		const runs: Run[] = [];
		const keys = this.#keys;
		let at = start;
		while (at < end) {
			const idx = keyIndex(keys, at);
			if (idx > 0) {
				const prev = keys[idx - 1];
				const prevEnd = wholeAt(this, prev);
				if (prevEnd !== undefined && prevEnd > at) at = prevEnd;
			}
			if (at >= end) break;
			let next = end;
			for (let i = keyIndex(keys, at); i < keys.length && keys[i] < end; i++) {
				const key = keys[i];
				const keyEnd = wholeAt(this, key);
				if (keyEnd !== undefined && keyEnd > key + 1n) {
					next = key + 1n;
					break;
				}
			}
			if (at < next) runs.push({ start: at, end: next });
			at = next;
		}
		return runs;
	}

	*#landing(land: Land, belowStart = false): Generator<Run & { folds?: Instant }> {
		if (this.#state.closed.peek() !== undefined) return;
		// Its subscription over, only a fill brings what the feed left out, as the Rust
		// `TrackState::immediate_misses` finds.
		if (this.#state.end.peek()?.tail === "settled") return;
		let start = land.start;
		if (!land.floor) {
			const lowest = this.#arrivals.lowest();
			if (lowest === undefined) return;
			start = max(start, lowest);
		}
		// A START bounds the feed only while the demand keeps the floor it answered: a lowered floor
		// asks the feed for the groups below it, which a fill must not duplicate.
		const feed = belowStart ? undefined : this.#feedStart();
		if (typeof feed === "bigint") start = max(start, feed);
		// Below what the arrivals forgot, a group may have arrived already: asked, never waited on.
		start = max(start, this.#arrivals.forgotten ?? 0n);
		const declared = this.#state.end.peek()?.at;
		const end = declared === undefined ? land.end : min(land.end, finalKey(declared));
		const at = now();
		const limit = this.#proven ? undefined : land.grace;
		const drops = this.#state.drops;
		for (const gap of this.#arrivals.gaps(start, end)) {
			const folds = limit && gap.since?.saturatingAdd(limit);
			if (folds !== undefined && at.ge(folds)) continue;
			for (const open of runGaps(drops.overlapping(gap.start, gap.end), gap.start, gap.end)) {
				for (const part of this.#outsideSpans(open.start, open.end)) yield { ...part, folds };
			}
		}
	}

	// The lowest key of `[start, end)` the live feed has not accounted for a reader: not arrived,
	// outside the runs `settled` gives it a verdict on, before the track's end, and in a gap whose
	// grace has not folded. Unlike #landing, a key below where the feed starts counts. Mirrors the
	// Rust `TrackState::unaccounted`.
	#unaccounted(
		start: bigint,
		end: bigint,
		settled: (start: bigint, end: bigint) => Run[],
	): { folds?: Instant } | undefined {
		if (this.#state.closed.peek() !== undefined) return undefined;
		const declared = this.#state.end.peek()?.at;
		if (declared !== undefined) end = min(end, finalKey(declared));
		const at = now();
		const limit = this.#grace();
		start = max(start, this.#arrivals.forgotten ?? 0n);
		for (const gap of this.#arrivals.gaps(start, end)) {
			const folds = limit && gap.since?.saturatingAdd(limit);
			if (folds !== undefined && at.ge(folds)) continue;
			if (runGaps(settled(gap.start, gap.end), gap.start, gap.end).length > 0) return { folds };
		}
		return undefined;
	}

	// The cached groups starting in `[start, end)`, at the cost of those alone.
	#cachedIn(start: bigint, end: bigint): [bigint, CachedGroup][] {
		return this.#keys.slice(keyIndex(this.#keys, start), keyIndex(this.#keys, end)).flatMap((key) => {
			const entry = this.#cached.get(key);
			return entry ? [[key, entry]] : [];
		});
	}

	// Record `[start, end)` given up as `hole` says, returning the runs recorded. A skip is final
	// and the most authoritative verdict, so a drop never replaces one. An upstream drop (`open`)
	// also ends the groups still arriving in it with its error, so their readers settle now
	// rather than once the stream's reset lands. A skip names nothing produced.
	#drop(start: bigint, end: bigint, hole: Hole, open?: "abort" | "preserve", source?: Run | Instant): Run[] {
		// Nothing at or past the end exists to give up, and a reader would ask for it again.
		const declared = this.#state.end.peek()?.at;
		if (hole.reason !== "skip" && declared !== undefined) end = min(end, finalKey(declared));
		if (start >= end || (open && this.#repeats(start, end, hole))) return [];
		const skipped =
			hole.reason === "skip"
				? []
				: this.#state.drops.overlapping(start, end).filter((run) => run.reason === "skip");
		let runs = runGaps(skipped, start, end);
		// An upstream drop the runs already carry says nothing new either, so no reader wakes.
		if (open) runs = subtractRuns(runs, this.#carrying(start, end, hole));
		const arriving: GroupProducer[] = [];
		const fetching: bigint[] = [];
		const final = open === "abort" && hole.maxAge === undefined;
		// A group still arriving may yet fail, which makes a later verdict on it news.
		let settled = open !== undefined;
		if (open && hole.reason !== "skip") {
			// Only the cached groups the drop newly names.
			for (const [key, entry] of runs.flatMap((run) => this.#cachedIn(run.start, run.end))) {
				const closed = entry.group.closed.peek();
				if (closed instanceof Error) continue;
				// A final drop ends a group still arriving, but one that finished here stays whole, as a
				// re-sent copy the subscriber refused leaves it: naming it given up would hide it from
				// every reader. A stale drop settles only the readers its budget covers, so it leaves a
				// group arriving too, which another subscription sharing the copy may be delivering. A
				// drop speaks for the live feed alone, so a fetched copy still arriving may yet complete.
				if (final && closed === undefined && !entry.fetched) arriving.push(entry.group);
				else {
					runs = removeRun(runs, key, key + 1n);
					if (closed === undefined) settled = false;
					if (final && closed === undefined) fetching.push(key);
				}
			}
		}
		// A fill no longer owes what the track gave up for good. A stale verdict settles only
		// the readers it covers, so a fill asked by any other is still owed.
		if (hole.maxAge === undefined) this.#fills.dropped(start, end, holeError(hole));
		for (const run of runs) this.#setDrops(run.start, run.end, hole, source);
		for (const group of arriving) hooks.abortGroup(group, legacyDrop(hole) ? new LegacyDrop() : holeError(hole));
		// The feed is done with these, so a reader asks again if the fetched copy fails.
		for (const key of fetching) this.#arrive(key);
		// A pending tail owes nothing the publisher gave up (see `#owes`). The arrivals leave the
		// run out while it is held, as in Rust: arriving it would open a gap below it, dated now,
		// which folds before a group still landing there arrives.
		this.#owe();
		// Giving up the last keys below the end reaches it, as writing them would.
		this.#endLargest();
		if (settled) this.#lastVerdict = { start, end, hole, expires: this.#dropExpiry() };
		return runs;
	}

	// The upstream subscription dropped `[start, end)` for itself: not delivered on it, which says
	// nothing of whether the groups exist, so the track records no drop. A copy of one still
	// arriving on it is given up for now, as `GroupProducer.abort` gives one up, unless it finished;
	// each key counts as arrived and not cached, as an evicted group does, so a reader that still
	// wants one asks a fill, which another request or route may answer. Mirrors the Rust
	// `Producer::drop_received`.
	#lose(start: bigint, end: bigint): void {
		if (start >= end || this.#state.closed.peek() !== undefined || this.#repeats(start, end, "lost")) return;
		let aborted = false;
		for (const [, entry] of this.#cachedIn(start, end)) {
			if (entry.fetched || entry.group.closed.peek() !== undefined) continue;
			hooks.abortGroup(entry.group, new StreamError(StreamCode.Cancel));
			aborted = true;
		}
		// Nothing at or past the end exists to ask for.
		const declared = this.#state.end.peek()?.at;
		const lost = declared === undefined ? end : min(end, finalKey(declared));
		// Dropped already: nothing changes, so no reader wakes.
		const gaps = start < lost ? runGaps(this.#wire?.dropped ?? [], start, lost) : [];
		this.#lastVerdict = { start, end, hole: "lost" };
		if (!aborted && gaps.length === 0 && this.#arrivals.covers(start, end)) return;
		this.#recoverable(start, lost);
		this.#arrive(start, end);
		// Each reader still missing a key there asks a fill for it now, and an ordered read waiting on
		// the feed for one looks again, rather than on its next change.
		for (const sink of start < lost ? this.#sinks : []) {
			lose(sink, start, lost);
			if (sink.waitingOrdered) sink.timelineChanged.update((revision) => revision + 1);
		}
		this.#endLargest();
	}

	// The feed accounted for `[start, end)` with no verdict left to say so, so a reader still missing
	// one asks a fill for it, though it lies past the newest group received.
	#recoverable(start: bigint, end: bigint): void {
		if (!this.#wire || start >= end) return;
		this.#wire.dropped ??= [];
		const dropped = this.#wire.dropped;
		insertRun(dropped, start, end);
		if (dropped.length > MAX_RUNS) dropped.shift();
	}

	// A whole fill answers an unscoped drop that would hide it from every reader.
	// A budgeted verdict still accounts for the live feed's key after eviction.
	#undrop(group: GroupProducer, fetched: boolean): void {
		const key = group.start;
		const drop = this.#state.drops.at(key);
		if (drop && (!fetched || (drop.maxAge === undefined && !hooks.groupHeadless(group)))) {
			this.#setDrops(key, key + 1n);
		}
		for (const sink of this.#sinks) {
			const refused = sink.refused.peek();
			if (dropAt(refused, key)) sink.refused.set(removeRun(refused, key, key + 1n));
		}
	}

	/**
	 * Resolve this track's immutable publisher properties, committed at accept time.
	 * Rejects if the track is closed before the properties are known.
	 */
	info(): Promise<Info> {
		return resolveInfo(this.#state);
	}

	/**
	 * Publisher priority from the committed {@link Info}, or the default while its info is pending.
	 *
	 * Higher is served first. Hang publishers set this from `Catalog.PRIORITY` so
	 * audio outranks video on the wire and in the bandwidth allocator.
	 */
	get priority(): number {
		return this.#state.info.peek()?.priority ?? DEFAULT_PRIORITY;
	}

	/** The timescale from the committed {@link Info}: `null` when scale-less, undefined while its info is pending. */
	// Read through `Track.Producer`-typed parameters in @moq/hang and @moq/json, which fallow does not link.
	// fallow-ignore-next-line unused-class-member
	get timescale(): Timescale | null | undefined {
		return this.#state.info.peek()?.timescale;
	}

	/**
	 * Settles once the track's outcome is final: `null` once its declared end is reached and
	 * settled (every group below it finished) or on a clean
	 * release, else the abort {@link Error}. The producer stays open after a settled end, serving its cache.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#state.outcome;
	}

	/** The aggregate subscription across live subscribers, or `undefined` when there are none. */
	get subscription(): Getter<Subscription | undefined> {
		return this.#live;
	}

	/**
	 * Commit the immutable publisher properties, resolving {@link info}. An omitted `maxAge` is
	 * zero, the live edge only; see {@link InfoInit.maxAge}. Returns `this`.
	 *
	 * @internal Only for a producer made by `hooks.pendingTrack`: every other one commits its
	 * info when constructed.
	 */
	accept(info: InfoInit = {}): this {
		if (this.#state.closed.peek() !== undefined) return this;
		const resolved = authoredInfo(info);
		// Anything written before accept() must match too. A mismatch closes the track, so
		// nothing waiting on info() hangs on a half-bound cache.
		try {
			for (const { group } of this.#cache) {
				hooks.bindGroupTimed(group, resolved);
				hooks.bindGroupCompression(group, resolved.compression === "deflate");
			}
		} catch (err) {
			this.#close(err instanceof Error ? err : new Error(String(err)));
			throw err;
		}
		this.#state.info.set(resolved);
		// Propagate to any sink handed out before accept (the on-demand path).
		for (const sink of this.#sinks) {
			sink.info.set(resolved);
		}
		// The info bounds the tail's grace, which judges what it still owes.
		this.#settle();
		this.#owe();
		return this;
	}

	/**
	 * An independent {@link Subscriber} reading this track's groups.
	 *
	 * It reads only the groups its {@link Subscription.ranges} cover. A live range delivers every
	 * group that lands from where it joined, and gives up one it would have to wait for once its
	 * {@link Live.max} convicts it. Without options this is {@link Subscription.default}, one live
	 * range whose max of zero starts at the latest group and never blocks behind a newer one; a
	 * larger max reaches back over what it can still use, and a history range (a key start) delivers
	 * every group the publisher's {@link Info.maxAge} still considers fresh.
	 */
	subscribe(options?: Subscription): Subscriber {
		return hooks.subscribeIn(this, options, undefined);
	}

	// Count `sink` in `audience` until it closes, so that audience's allocator claims for this track.
	#seat(sink: TrackState, audience: Audience): void {
		this.#seats.set(sink, audience);
		this.#seated.mutate((seated) => {
			seated.set(audience, (seated.get(audience) ?? 0) + 1);
		});
	}

	#unseat(sink: TrackState): void {
		const audience = this.#seats.get(sink);
		if (audience === undefined) return;
		this.#seats.delete(sink);
		this.#seated.mutate((seated) => {
			const count = (seated.get(audience) ?? 0) - 1;
			if (count > 0) seated.set(audience, count);
			else seated.delete(audience);
		});
	}

	/** A watch-only view of this track's subscriber demand. */
	demand(): Demand {
		return this.#demand;
	}

	/**
	 * Open a {@link Requests} handle serving the groups readers miss: ones their ranges name that
	 * the cache no longer holds, or never did, below the newest group written, and the groups a
	 * fetch ({@link Consumer.fetchGroup}, or a peer's bounded read of named groups) asks for past
	 * it. A handler that may still produce such a group leaves it unanswered while keeping the
	 * fill: the group written answers it. Most producers never need one; a publisher backed by
	 * storage opens one to serve its history. Mirrors the Rust `Producer::requests`.
	 *
	 * While one is open, each run of misses queues a {@link FillGroups}, which readers missing the same
	 * groups share; with none open, a miss is given up and {@link Consumer.fetchGroup} of an
	 * uncached group fails with `NotFound` for a drop or `StreamCode.Skip` for a declared skip. A reader only asks for what its budget still wants,
	 * so a reader at the live edge never asks. The track stays one track: answered groups land
	 * in its cache, and every reader of it sees them.
	 *
	 * A handle is also the only way to create a group below the newest one
	 * ({@link Requests.createGroup}), so the last one closing skips every start below the newest
	 * group this producer never produced, except those a fill already handed out still answers.
	 */
	requests(): Requests {
		return requestsOf(this.#fills);
	}

	// Ask for a group past every key written, judged by the track's refresh: a live join only
	// when the newest group outweighs the ratio, and any request only once the newest group is
	// at least the interval old. A request made sooner is deferred until then, and one made
	// while a request is pending coalesces into it, the earliest taking effect.
	#ask(ask: Ask): void {
		const at = this.#asks(ask);
		if (at !== undefined) this.#pend(at, true);
	}

	// {@link #ask} for a {@link Subscriber.refresh} caller, resolving once the request is sent or
	// a group answers it. Aborting `signal` before then withdraws this caller's request.
	#request(signal?: AbortSignal): Promise<void> {
		if (signal?.aborted) return Promise.reject(signal.reason);
		// A closed track never sends another request, so the caller ends as a pending one would.
		const closed = this.#state.closed.peek();
		if (closed !== undefined) return Promise.reject(closed ?? this.#closedBeforeSent());
		// A caller joining a request already sent has nothing left to wait for.
		if (this.#pending?.sent) return Promise.resolve();
		const at = this.#asks("refresh");
		if (at === undefined) return Promise.resolve();
		const pending = this.#pend(at, false);
		return new Promise((resolve, reject) => {
			const abort = () => {
				pending.settles.delete(settle);
				this.#withdraw(pending);
				reject(signal?.reason);
			};
			const settle = (err?: Error) => {
				signal?.removeEventListener("abort", abort);
				if (err) reject(err);
				else resolve();
			};
			pending.settles.add(settle);
			signal?.addEventListener("abort", abort, { once: true });
		});
	}

	// Coalesce a request taking effect at `at` into the pending one, the earliest taking effect.
	#pend(at: Instant, kept: boolean): PendingRefresh {
		const current = this.#pending;
		const pending = current ?? { at, callers: 0, kept: false, sent: false, settles: new Set() };
		this.#pending = pending;
		pending.kept ||= kept;
		if (!kept) pending.callers++;
		// Only a new request, or an earlier one, changes what is asked for.
		if (current?.at.le(at)) return pending;
		pending.at = at;
		this.#reportWanted();
		return pending;
	}

	// A caller of `pending` gave up: the last caller withdraws a request not yet sent, unless
	// something else that never withdraws asked too.
	#withdraw(pending: PendingRefresh): void {
		if (this.#pending !== pending || pending.sent) return;
		pending.callers--;
		if (pending.callers > 0 || pending.kept) return;
		this.#endRefresh();
		this.#reportWanted();
	}

	// Whatever serves the track read the group asked for: a due refresh is sent, resolving its
	// callers.
	#sent(): void {
		const pending = this.#pending;
		if (!pending || pending.sent || !pending.at.le(now())) return;
		pending.sent = true;
		for (const settle of pending.settles) settle();
		pending.settles.clear();
	}

	// The pending refresh ended, answered or withdrawn, or the track closed with `err`.
	#endRefresh(err?: Error): void {
		const pending = this.#pending;
		this.#pending = undefined;
		for (const settle of pending?.settles ?? []) settle(err);
	}

	// What a refresh caller sees when the track closes cleanly before its request is sent.
	#closedBeforeSent(): Error {
		return new StreamError(StreamCode.Cancel, { message: `track ${this.name} closed before the refresh was sent` });
	}

	// When a request as `ask` takes effect, if the track's refresh lets it ask at all.
	#asks(ask: Ask): Instant | undefined {
		const refresh = this.#state.info.peek()?.refresh;
		const latest = this.#state.latest;
		if (!refresh || !refreshes(refresh) || latest === undefined) return undefined;
		const entry = this.#cached.get(latest);
		// The interval alone judges a refresh on a track that declares one, and a shed read
		// cannot decode on whatever the ratio says.
		const ratio = ask === "join" || (ask === "refresh" && refresh.interval === null) ? refresh.ratio : null;
		if (ratio !== null && !(entry && hooks.overRefresh(entry.group, ratio))) return undefined;
		const current = now();
		if (refresh.interval === null || !entry) return current;
		// `undefined` when no instant reaches it.
		return entry.arrived.checkedAdd(refresh.interval)?.max(current);
	}

	// Report the demand: whether anyone subscribes to or holds the open track, and the group start
	// asked for while it is past every key written, which is the next free key once a pending
	// refresh is due. A deferred one arms a wakeup to report again when it comes due.
	#reportWanted(): void {
		const request = this.#pending;
		const pending = request?.at;
		const due = pending?.le(now()) === true;
		const start = due ? max(this.#received, this.#floor) : this.#floor;
		const asked = start >= this.#received ? start : undefined;
		this.#asked.set(asked);
		// A closed track wants nothing, though a lookup still holds it.
		const open = this.#state.closed.peek() === undefined;
		const subscribed = this.#sinks.size > this.#apart.size;
		// A copy's fetch apart from the demand still reads through the copy, so it keeps the copy and
		// its feed alive until it ends; only a track's own publisher, such as an idle encoder, never
		// sees one.
		const reading = this.#copy && this.#apart.size > 0;
		const wanted = open && (subscribed || reading || this.#holds > 0);
		if (wanted !== this.#wanted.peek()) {
			this.#wanted.set(wanted);
			this.#onWanted?.(wanted);
		}
		if (open && this.#sinks.size === 0 && !this.#holds && this.#withdrawQueued) {
			this.#withdrawQueued();
			return;
		}
		// Only a subscriber reads the group a refresh asks for.
		const refreshing = subscribed && asked !== undefined;
		// A request due in the batch that ended the last one leaves the level unchanged, so it
		// notifies anyway: the publisher must read it to send it.
		if (refreshing && request !== undefined && due && request !== this.#announced) {
			this.#announced = request;
			this.#refreshing.set(true, true);
		} else {
			this.#refreshing.set(refreshing);
		}

		const armed = this.#refreshTimer;
		if (pending !== undefined && !due && armed?.at.eq(pending)) return;
		armed?.abort.abort();
		this.#refreshTimer = undefined;
		if (pending === undefined || due || this.#state.closed.peek() !== undefined) return;
		const timer = { at: pending, abort: new AbortController() };
		this.#refreshTimer = timer;
		// A deferred refresh is never a reason to hold a Node/Bun process open.
		void sleepUntil(pending, { signal: timer.abort.signal, ref: false }).then(
			() => {
				if (this.#refreshTimer !== timer) return;
				this.#refreshTimer = undefined;
				this.#reportWanted();
			},
			() => {},
		);
	}

	// Register a downstream sink: seed its info, replay the retained window, and (while
	// the track is open) mirror future groups into it. A late subscriber to a closed
	// track still drains the buffered groups before seeing the end.
	#addSink(sink: TrackState, audience?: Audience): void {
		sink.producer = this;
		sink.opened = now();
		sink.drops = this.#state.drops;
		sink.failedLive = this.#state.failedLive;
		const info = this.#state.info.peek();
		if (info) sink.info.set(info);
		sink.largest.set(this.#state.largest.peek());
		sink.first = this.#state.largest.peek()?.group;
		sink.largestEnded.set(this.#state.largestEnded.peek());
		sink.largestGroup = this.#state.largestGroup;
		sink.dropsAnchors.set(this.#state.dropsAnchors.peek());

		const closed = this.#state.closed.peek();
		const ranges = sink.update.peek()?.ranges ?? [];
		// Released, it keeps a read open while its history is served, as it keeps a reader from before
		// the release, for the fills below the cut; any other ends once it drained what is held.
		if (closed !== undefined && this.#servesHistory) {
			this.#sinks.add(sink);
			const dispose = sink.closed.subscribe((c) => {
				if (c === undefined) return;
				this.#sinks.delete(sink);
				this.#apart.delete(sink);
				this.#counted.delete(sink);
				if (sink.asker) this.#fills.leave(sink.asker);
				for (const asker of sink.keptOut) this.#fills.leave(asker);
				dispose();
			});
		} else if (closed === undefined) {
			if (joinsLive(ranges)) this.#ask("join");
			// Seated before it counts as wanted, so an allocator never sees it wanted by nobody's.
			if (audience) this.#seat(sink, audience);
			this.#renewed = false;
			this.#sinks.add(sink);
			this.#reportWanted();

			// Count the sink's preferences into the aggregates, which the wire layer (or the serving
			// application) watches, and move them by each change it makes.
			this.#join(sink);

			// Drop the sink once its consumer goes away, closing its mirrors so source
			// groups stop teeing into them, so a long-lived producer doesn't leak. This
			// covers mirrors already handed out via recvGroup (no longer in sink.groups)
			// by closing them through the cache's per-sink tracking.
			const dispose = sink.closed.subscribe((c) => {
				if (c === undefined) return;
				const abort = c instanceof Error ? c : undefined;
				this.#sinks.delete(sink);
				this.#unseat(sink);
				if (sink.asker) this.#fills.leave(sink.asker);
				for (const asker of sink.keptOut) this.#fills.leave(asker);
				this.#leave(sink);
				// Update demand: once the last subscriber leaves, the consumer wire (watching
				// {@link Demand.wanted}) tears the upstream down instead of downloading to nobody.
				this.#reportWanted();
				// A closed track leaves a sink's buffered mirrors readable; they age out
				// with the cache, so a stale consumer can't pin them.
				if (this.#state.closed.peek() !== undefined) {
					dispose();
					return;
				}
				this.#observing.delete(sink);
				for (const entry of this.#cache) {
					const mirror = entry.mirrors.get(sink);
					if (mirror) {
						// A group its recovery moved to another copy no longer reads this one.
						if (hooks.readsMirrored(mirror)) hooks.releaseGroupReader(mirror, abort);
						entry.mirrors.delete(sink);
					}
				}
				for (const group of sink.groups.peek()) hooks.releaseGroupReader(group, abort);
				dispose();
			});
			sink.detach = dispose;
		}

		// Full, unlike a write's bounded scan, so the subscriber gets no group already idled out.
		this.#evictExpired(true);
		if (sink.closed.peek() === undefined) this.#replay(sink);

		sink.received.set(this.#received);
		sink.end.set(this.#state.end.peek());
		sink.owed.set(this.#state.owed.peek());
		if (closed !== undefined && !this.#sinks.has(sink)) {
			sink.aborted = this.#state.aborted;
			closeTrackState(sink, this.#readEnd(sink, closed instanceof Error ? closed : undefined));
		} else if (closed !== undefined) this.#releaseOutcome(sink);
		else if (
			this.#wire &&
			!this.#proven &&
			sink.end.peek()?.tail === "settled" &&
			sink.outcome.peek() === undefined
		)
			sink.outcome.set(null);
	}

	// Move whoever waits on this request, which nobody accepted and so holds no group, to `to`, which
	// answers them now. Mirrors the Rust `track::Request::hand_over`.
	#handOver(to: Producer): void {
		if (this.#state.info.peek()) throw new Error("track already accepted");
		for (const sink of [...this.#sinks]) {
			const audience = this.#seats.get(sink);
			const { asks } = sink;
			sink.detach?.();
			this.#sinks.delete(sink);
			this.#unseat(sink);
			this.#leave(sink);
			to.#addSink(sink, audience);
			to.#countAsks(sink, asks);
		}
		this.#successor = to;
		to.#holds += this.#holds;
		this.#holds = 0;
		to.#reportWanted();
		this.#reportWanted();
		this.#state.info.set(to.#state.info.peek());
	}

	// Count `sink`'s preferences into the aggregates, then move them by each change it makes, so a
	// change costs what it moved rather than every subscriber's ranges. The wire layer observes
	// `#requested` and emits SUBSCRIBE_UPDATE.
	//
	// Each live join's max is the subscribers' own, not clamped to the track's maxAge: the
	// publisher applies its own, as each reader's budget does, so the demand asked upstream is the
	// same before and after the info lands.
	#join(sink: TrackState): void {
		this.#moved(sink, { after: sink.update.given(), gone: [], came: sink.update.held() }, true);
		sink.update.onChange = (change) => {
			// A range asking for other groups asks afresh: a group held from before it was given is
			// judged by it. A retune of one already held keeps when it asked.
			if (change.came.some((held) => !change.gone.some((was) => sameSpan(was, held)))) sink.opened = now();
			this.#moved(sink, change);
		};
		this.#subscribed();
	}

	// Take `sink` out of the aggregates.
	#leave(sink: TrackState): void {
		sink.update.onChange = undefined;
		this.#countAsks(sink, []);
		this.#moved(sink, { before: sink.update.given(), gone: sink.update.held(), came: [] });
		// Only once it moved: an apart sink's ranges were never in `#requested`.
		this.#apart.delete(sink);
		this.#counted.delete(sink);
		this.#subscribed();
	}

	// Count `asked` in the wire's aggregate instead of those `sink` counted; see {@link countAsks}.
	// Each counts once however many of the sink's ranges wait on it: the aggregate counts readers, so
	// a count added once is taken once.
	#countAsks(sink: TrackState, asked: readonly bigint[]): void {
		const times = [...new Set(asked)];
		const held = sink.asks;
		const refuse = sink.refuseTime;
		if (!refuse || (times.length === held.length && times.every((ask, i) => ask === held[i]))) return;
		for (const ask of times) if (!held.includes(ask)) this.#requested.ask(ask, refuse, true);
		for (const ask of held) if (!times.includes(ask)) this.#requested.ask(ask, refuse, false);
		sink.asks = times;
		this.#endLargest();
	}

	// Take a sink that became a fetch out of the live aggregate, before anyone sees it there.
	#unlive(sink: TrackState): void {
		if (!this.#counted.delete(sink)) return;
		this.#live.replace({ before: sink.update.given(), gone: sink.update.held(), came: [] });
		this.#subscribed();
	}

	// Count `sink`, a wire fetch's, in no demand when `history` says it registers reading only
	// history, and this track reached all of it. Any later change counts it in again for good.
	// Mirrors the Rust `Preferences::register`.
	#history(sink: TrackState, history: boolean): void {
		if (history) {
			if (sink.closed.peek() !== undefined || !this.#reached(sink.update.peek()?.ranges ?? [{}])) return;
			if (!this.#counted.has(sink) && !this.#apart.has(sink)) {
				this.#apart.add(sink);
				this.#reportWanted();
				return;
			}
			this.#apart.add(sink);
			this.#unlive(sink);
			this.#settle();
			if (this.#requested.replace({ before: sink.update.given(), gone: sink.update.held(), came: [] }))
				this.#owe();
			this.#reportWanted();
			return;
		}
		if (!this.#apart.delete(sink)) return;
		this.#counted.add(sink);
		this.#settle();
		const change = { after: sink.update.given(), gone: [], came: sink.update.held() };
		const requested = this.#requested.replace(change);
		if (this.#live.replace(change) || requested) this.#owe();
		this.#subscribed();
		this.#reportWanted();
	}

	// Whether `ranges`, a fetch's, read only history this track reached (see #reachedEnd), or any
	// group on a track's own publisher while a handler serves fills, which answers a fetch past the
	// live edge too. Mirrors the Rust `TrackState::reached`.
	#reached(ranges: readonly Range[]): boolean {
		const end = rangesEnd(ranges);
		if (end === undefined || end === 0n) return false;
		if (!this.#copy && this.#fills.serving) return true;
		const reached = this.#reachedEnd();
		return reached !== undefined && end <= reached;
	}

	// One past the history this track reached, undefined before any: below the newest group it
	// received, or a copy's upstream reported, and that group too once it is held whole. The newest
	// group may still be growing, which only a feed delivers, and a key past it may yet be produced.
	// Mirrors the Rust `TrackState::reached_end`.
	#reachedEnd(): bigint | undefined {
		const reported = this.#copy ? this.#state.largest.peek()?.group : undefined;
		const next = reported === undefined ? this.#received : max(this.#received, reported + 1n);
		if (next === 0n) return undefined;
		const newest = next - 1n;
		const entry = this.#cached.get(newest);
		const whole = entry !== undefined && entry.group.closed.peek() === null && !hooks.groupHeadless(entry.group);
		return whole ? next : newest;
	}

	// For a wire fetch ending at `end` on this copy, one past the last key whose hole is a miss at
	// once however far the feed got, and the groups below it a subscription still feeds above the
	// newest group received, awaited instead. A copy's holes in the history it reached that no
	// subscription feeds are such misses, even while the feed's start is unanswered: no start it
	// resolves to delivers them. A key past that history may yet be produced, which the subscription
	// the fetch asks for delivers (see #reached). A copy no subscription feeds yet that reached
	// nothing, such as a cold relay's, holds no such history until it ends. One that ended reached its
	// end, whatever it was told of the groups below it. Undefined for a feed with no ranges, which
	// feeds every group. Mirrors the Rust `TrackState::bounded_misses` for a fetch, the only reader
	// that judges by it here.
	#boundedMisses(end: bigint): BoundedMisses | undefined {
		if (!this.#copy) return undefined;
		const wire = this.#wire;
		const fed = wire ? wire.served?.feed : [];
		if (fed === undefined) return undefined;
		// Once the copy ended, nothing more is produced below its end, so that is how far its history
		// reaches: a feed that asked only past the end says nothing of the groups below it.
		const final = this.#state.end.peek();
		let reached = final && this.#complete() ? finalKey(final.at) : this.#reachedEnd();
		if (reached === undefined) {
			const ended = this.#state.closed.peek() !== undefined || this.#state.end.peek() !== undefined;
			reached = fed.length === 0 && !ended ? 0n : end;
		}
		const bound = min(end, reached);
		const from = this.#received;
		const awaited: Run[] = [];
		if (from < bound) {
			for (const run of intersect(fed, from, bound)) insertRun(awaited, run.start, run.end);
			// A run the subscription gave up never arrives on it, so the fetch asks for it rather than wait.
			for (const dropped of this.#state.drops.overlapping(from, bound))
				cutRun(awaited, dropped.start, dropped.end);
			for (const dropped of intersect(wire?.dropped ?? [], from, bound))
				cutRun(awaited, dropped.start, dropped.end);
			// Past MAX_RUNS the oldest drops are forgotten, but the arrivals still say the feed is past
			// them, or forgot them too, so nothing below the highest is awaited forever. Mirrors the
			// Rust `TrackState::feed_dropped`.
			const told = min(wire?.dropped?.at(-1)?.end ?? 0n, bound);
			for (const dropped of this.#arrivals.accounted(from, told)) cutRun(awaited, dropped.start, dropped.end);
			cutRun(awaited, from, min(this.#arrivals.forgotten ?? 0n, told));
		}
		return { end: bound, awaited, fed };
	}

	// Move the aggregates by `sink`'s `change`, counting it live when `joining` a live sink.
	#moved(sink: TrackState, change: Change, joining = false): void {
		// Settled before the demand moves, which may reopen the outcome.
		this.#settle();
		// A sink apart counts in neither aggregate until it joins again (see #history).
		const requested = !this.#apart.has(sink) && this.#requested.replace(change);
		if (joining && !sink.fetch) this.#counted.add(sink);
		const live = this.#counted.has(sink) && this.#live.replace(change);
		// The requested floor bounds what a pending tail owes.
		if (requested || live) this.#owe();
	}

	// Whether a reader beyond one-shot fetches subscribes.
	#subscribed(): void {
		this.#subscribing.set([...this.#counted].some((sink) => sink.closed.peek() === undefined));
	}

	// Give a joining sink the cached groups. A finished one never changes, so its mirror waits until
	// the read window reaches it and a shared observer dates and bounds its neighbors meanwhile: a
	// join at the live edge copies none of the history below it.
	#replay(sink: TrackState): void {
		// A reader handed over from another track placed its window already, so nothing is deferred.
		const defer = sink.reads === undefined && !this.#servesHistory && this.#state.closed.peek() === undefined;
		let first: bigint | undefined;
		let last = 0n;
		for (const key of this.#keys) {
			const entry = this.#cached.get(key);
			if (!entry) continue;
			if (!defer || entry.group.closed.peek() !== null) {
				this.#mirror(entry, sink);
				continue;
			}
			sink.timeline.push(this.#observerOf(entry));
			sink.arrived++;
			first ??= key;
			last = key;
		}
		if (first === undefined) return;
		sink.latest = max(sink.latest ?? 0n, last);
		sink.deferred = { start: first, end: last + 1n };
		this.#observing.add(sink);
	}

	// Buffer the groups from `from` up that `sink` deferred. A received copy keeps
	// its observer even after the mirror goes to the reader.
	#buffer(sink: TrackState, from: bigint): void {
		const { deferred, timeline } = sink;
		if (!deferred || from >= deferred.end) return;
		const start = max(from, deferred.start);
		const mirrors: GroupConsumer[] = [];
		for (let i = lowerBound(timeline, start); i < timeline.length && timeline[i].start < deferred.end; i++) {
			const entry = this.#cached.get(timeline[i].start);
			if (!entry || timeline[i] !== entry.observer || entry.mirrors.has(sink)) continue;
			const mirror = this.#mirrorOf(entry);
			entry.mirrors.set(sink, mirror);
			if (!this.#copy) timeline[i] = mirror;
			mirrors.push(mirror);
		}
		sink.deferred = deferred.start < start ? { start: deferred.start, end: start } : undefined;
		if (mirrors.length === 0) return;
		sink.groups.mutate((groups) => {
			for (const mirror of mirrors) bufferInsert(groups, mirror);
		});
	}

	#observerOf(entry: CachedGroup): GroupConsumer {
		if (!entry.observer) {
			entry.observer = entry.group.observe(entry.arrived);
			if (entry.unverified) hooks.unverifyGroup(entry.observer);
			// Watch once per source. A stalled copy must not retain sinks that already left.
			if (!hooks.groupStarted(entry.observer)) {
				void hooks.readerChanged(entry.observer).then(() => {
					for (const sink of entry.mirrors.keys()) this.#started(sink, entry.group.start);
				});
			}
		}
		return entry.observer;
	}

	#mirrorOf(entry: CachedGroup): GroupConsumer {
		const mirror = entry.group.mirror();
		hooks.arriveGroup(mirror, entry.arrived);
		if (entry.unverified) hooks.unverifyGroup(mirror);
		return mirror;
	}

	// Mirror a cached source group into a sink. The mirror fills synchronously as the
	// source is written and keeps its own read cursor; frame bytes are shared by
	// reference. Tracked on the entry so eviction can drop it from the sink.
	#mirror(entry: CachedGroup, sink: TrackState): void {
		// A failed copy, a fill answer or an aborted live group, is no new reader's: like an evicted
		// group it holds nothing to read, so the reader misses the key and asks a fill for it.
		if (entry.group.closed.peek() instanceof Error) return;
		const dst = this.#mirrorOf(entry);
		entry.mirrors.set(sink, dst);
		if (sink.reads?.(dst.start) === false) hooks.groupReads(dst, false);
		// A local publisher needs its reader's own expiry verdict. A received copy
		// still bounds the timeline when a reader closes a duplicate before frame one.
		const view = this.#copy ? this.#observerOf(entry) : dst;
		if ((sink.timeline.at(-1)?.start ?? -1n) >= view.start) lose(sink, view.start);
		sortedInsert(sink.timeline, view);
		move(sink, dst.start);
		sink.arrived++;
		if (hooks.groupStarted(view)) this.#started(sink, view.start);
		else if (view === dst) void hooks.readerChanged(dst).then(() => this.#started(sink, dst.start));
		sink.latest = max(sink.latest ?? 0n, dst.start);
		sink.received.set(max(sink.received.peek(), dst.start + 1n));
		sink.groups.mutate((groups) => bufferInsert(groups, dst));
	}

	// Starting, or ending empty, below the newest moves the reach of the keys below it.
	#started(sink: TrackState, key: bigint): void {
		if ((sink.timeline.at(-1)?.start ?? -1n) > key) lose(sink, key);
		sink.timelineChanged.update((revision) => revision + 1);
	}

	// Drop a cached group's mirror from every sink so no consumer can pin it, the cache pool
	// having reclaimed it for idling, or a new copy having replaced it.
	#evict(entry: CachedGroup): void {
		const closed = entry.group.closed.peek();
		const start = entry.group.start;
		if (
			!entry.fetched &&
			closed instanceof Error &&
			!EVICTED.has(closed) &&
			holeEnd(this.#state.drops, start, true) === undefined
		)
			this.#cut = this.#cut
				? { start: min(this.#cut.start, start), end: max(this.#cut.end, start + 1n) }
				: { start, end: start + 1n };
		// Reclaiming a group the publisher never closed ends it as the gap it is, before
		// the mirrors below would otherwise report a clean finish to a reader that had
		// drained it. The usual case, an already-closed group aging out, keeps its own
		// terminal state.
		const lost = new StreamError(StreamCode.Evicted, { message: "group reclaimed by the cache" });
		EVICTED.add(lost);
		if (entry.group.closed.peek() === undefined) hooks.abortGroup(entry.group, lost);
		const mirrors = [...entry.mirrors.values()].filter((mirror) => hooks.evictGroup(mirror, lost, entry.group));
		this.#unlink(entry);
		for (const mirror of mirrors) mirror.close();
	}

	// Only readers that already took the group keep its prefix and terminal error. The
	// cache retains the failed slot until replacement or eviction.
	#withhold(entry: CachedGroup): void {
		for (const [sink, mirror] of entry.mirrors) {
			// A fetch's own outcome.
			if (sink.fetch) continue;
			if (forget(sink, mirror) || (entry.observer && forget(sink, entry.observer))) {
				lose(sink, mirror.start);
				sink.timelineChanged.update((revision) => revision + 1);
			}
			const index = sink.groups.peek().indexOf(mirror);
			if (index < 0) continue;
			sink.groups.mutate((groups) => {
				groups.splice(index, 1);
			});
			entry.mirrors.delete(sink);
			hooks.releaseGroupReader(mirror, undefined);
		}
	}

	// A cached copy skipped: no sink is handed it, the cache lets it go, and the key is recorded
	// skipped for good. A reader already holding it reads the skip. Mirrors the Rust
	// `TrackState::skip_copy`.
	#skipCopy(entry: CachedGroup): void {
		const key = entry.group.start;
		this.#withhold(entry);
		this.#uncache(entry);
		this.#withdrawStarts([key]);
		this.#forgetSkipped(key, key + 1n);
		this.#drop(key, key + 1n, skipHole());
	}

	// The publisher now says it never produced the groups at `keys`, so upstream's answers naming one as
	// the group containing their time place nobody from here on: the session asks again for whoever waits.
	// An answer in a pause names the key it starts at too, which nothing tells apart from a retracted
	// group, so it is asked again once. Mirrors the Rust `TrackState::withdraw_starts`.
	#withdrawStarts(keys: readonly bigint[]): void {
		let withdrawn = false;
		for (const key of keys) {
			for (const time of this.#startedAt.get(key) ?? []) {
				this.#timeStarts.set(time, { past: this.#timeStarts.get(time)?.past ?? false });
				this.#tailAnswered.delete(time);
				withdrawn = true;
			}
			this.#startedAt.delete(key);
		}
		if (!withdrawn) return;
		this.#placing++;
		this.#retractions.update((count) => count + 1);
	}

	// Take a cached group's mirrors out of every sink, so a subscriber can no longer
	// receive them. A reader already holding one keeps it as is.
	#unlink(entry: CachedGroup): void {
		const { observer } = entry;
		for (const [sink, mirror] of entry.mirrors) {
			unlinkMirror(sink, mirror);
			if (observer && forget(sink, observer)) sink.timelineChanged.update((revision) => revision + 1);
		}
		entry.mirrors.clear();
		if (!observer) return;
		entry.observer = undefined;
		for (const sink of this.#observing) {
			if (!forget(sink, observer)) continue;
			lose(sink, observer.start);
			sink.timelineChanged.update((revision) => revision + 1);
		}
	}

	// Take a cached group out of the cache lookups and its track's account.
	#uncache(entry: CachedGroup, evicted = false): void {
		// Judged while the entry still shows whether it finished.
		this.#retireCut();
		this.#cache.delete(entry);
		if (this.#cache.size === 0) this.#observing.clear();
		const key = entry.group.start;
		if (this.#cached.get(key) === entry) {
			this.#cached.delete(key);
			this.#forgetVerdict(key, key + 1n);
			this.#state.failedLive.delete(key);
			sortedRemove(this.#keys, key);
			this.#removeHeldStamp(key);
			this.#trimStamps(key);
			// The groups gone on either side of it now lie between the same two cached groups.
			// At `key` too: a fetched copy keeps the departure of the live group it stands in for.
			const below = this.#departed[lowerBound(this.#departed, key + 1n) - 1];
			const held = this.#keys[keyIndex(this.#keys, key) - 1];
			if (below && (held === undefined || below.start > held)) this.#forgetDepartedAbove(key);
			// The run it kept above it may expire now.
			const above = this.#pinnable(key + 1n);
			if (above?.start === key + 1n) this.#rearmDrops(above.start, above.end);
		}
		this.#unbound(entry, evicted);
		this.#account.remove(entry);
		hooks.chargeGroup(entry.group, undefined);
		// Its last group gone, a released track may keep nothing to read.
		this.#checkUnkept();
	}

	// Whether group `key` proves its own start `stamp`: keys on a time-keyed track are the start,
	// where a sequence number says nothing of it. Mirrors the Rust `TrackState::proves`.
	#proves(key: bigint, stamp: Timestamp): boolean {
		const timescale = this.#state.info.peek()?.timescale;
		return !this.#startsAtKeys && timescale != null && BigInt(floorAt(stamp, timescale)) === key;
	}

	// A fetched copy may share its key with an earlier live departure.
	#removeHeldStamp(key: bigint): void {
		const index = lowerBound(this.#stamps, key);
		const stamp = this.#stamps[index];
		if (stamp?.start === key && stamp.from === "held") this.#stamps.splice(index, 1);
	}

	// Removing a slot joins its gaps. Only the joined gap's lowest live departure survives, and the
	// lowest fetched stamp below it: that one bounds the group under the gap, while the keys between the
	// two are judged by the departure.
	#trimStamps(key: bigint): void {
		const index = keyIndex(this.#keys, key);
		const below = this.#keys[index - 1];
		const above = this.#keys[index];
		const first = below === undefined ? 0 : lowerBound(this.#stamps, below + 1n);
		const end = above === undefined ? this.#stamps.length : lowerBound(this.#stamps, above);
		if (end <= first + 1) return;
		const gap = this.#stamps.slice(first, end);
		const departed = gap.find((stamp) => stamp.from !== "fetched");
		const kept = departed === undefined || departed === gap[0] ? [gap[0]] : [gap[0], departed];
		this.#stamps.splice(first, end - first, ...kept);
	}

	// Forget what `[start, end)`, never produced, said of time: a fetched copy's start, which may outlive
	// its entry, and the largest group the upstream reported. Mirrors the Rust
	// `TrackState::forget_skipped`.
	#forgetSkipped(start: bigint, end: bigint): void {
		for (let i = lowerBound(this.#stamps, start); i < this.#stamps.length && this.#stamps[i].start < end; )
			if (this.#stamps[i].from === "fetched") this.#stamps.splice(i, 1);
			else i++;
		const largest = this.#reportedLargest;
		if (largest !== undefined && start <= largest && largest < end) this.#skippedLargest = largest;
	}

	// The lowest departed arrival and the lowest departed stamp can come from different groups.
	#depart(entry: CachedGroup, span: { first?: Timestamp; latest?: Timestamp }): void {
		const key = entry.group.start;
		const held = this.#keys[keyIndex(this.#keys, key) - 1];
		const departed = this.#departed;
		const at = lowerBound(departed, key);
		if (span.first) {
			sortedInsert(this.#stamps, { start: key, stamp: span.first, from: "departed" });
			this.#trimStamps(key);
		}
		if (at > 0 && (held === undefined || departed[at - 1].start > held)) return;
		departed.splice(at, 0, { start: key, arrived: entry.arrived });
		this.#forgetDepartedAbove(key);
	}

	#forgetDepartedAbove(key: bigint): void {
		const departed = this.#departed;
		const at = lowerBound(departed, key + 1n);
		const above = this.#keys[keyIndex(this.#keys, key + 1n)];
		if (at >= departed.length || (above !== undefined && departed[at].start >= above)) return;
		const [shadowed] = departed.splice(at, 1);
		// A wait above the evicted key can still depend on the forgotten arrival. Invalidate
		// its cached deadline even when the eviction itself already signalled a change.
		for (const sink of this.#sinks) {
			move(sink, shadowed.start);
			sink.timelineChanged.update((revision) => revision + 1);
		}
	}

	// Where group `key` must start and the start above it its frames and end stay below: the
	// nearest checked spans cached on either side, since groups land out of key order, and the
	// eviction watermark. A group at or below the watermark is late: its floor may be gone, so the
	// watermark caps it instead. Mirrors the Rust `Spans::neighbors`.
	#neighbors(key: bigint): { floor?: bigint; ceiling?: bigint; late: boolean } {
		const bounds = this.#bounds;
		const index = lowerBound(bounds, key);
		const below = bounds[index - 1];
		const floor = below && this.#floorAfter(below);
		const ceiling = bounds[bounds[index]?.start === key ? index + 1 : index]?.first;
		const evicted = this.#evicted;
		// The evicted group itself, fetched again, starts where it did: only its neighbors bound it.
		if (evicted === undefined || key === evicted.start) return { floor, ceiling, late: evicted !== undefined };
		if (key < evicted.start) {
			return { floor, ceiling: ceiling === undefined ? evicted.first : min(ceiling, evicted.first), late: true };
		}
		const next = this.#floorAfter(evicted);
		return { floor: floor === undefined ? next : max(floor, next), ceiling, late: false };
	}

	// The lowest start the group after `span` may take: past its latest frame and at or past its end.
	//
	// TEMPORARY MIGRATION, delete in 0.23 with the one in `spanGroup`'s `reach`: `moq-cli`
	// 0.22.0-0.22.4 closed each video group with an empty frame at the next group's start, so on a
	// received copy a group may start at the latest frame below it, whichever arrives first. Starts
	// still strictly increase. Mirrors the Rust `Rule::Received`.
	#floorAfter(span: Span): bigint {
		const past = this.#copy && span.latest > span.first ? span.latest : span.latest + 1n;
		return max(past, span.end);
	}

	// Throw {@link TimestampMismatch} for frame 0 of group `key` at `start` inside the span below,
	// or at or past the start above, else return whether the group is late: starts strictly
	// increase, and none lands inside a lower group's span. Mirrors the Rust `Neighbors::admit`.
	#admitStart(key: bigint, start: bigint): boolean {
		const { floor, ceiling, late } = this.#neighbors(key);
		if ((floor !== undefined && start < floor) || (ceiling !== undefined && start >= ceiling)) {
			throw new TimestampMismatch();
		}
		return late;
	}

	// Record a cached group's checked start: a bound for its neighbors, or unverified. A late one
	// at its own key needs no neighbor to prove its start, unless keys are sequence numbers, but
	// the watermark already bounds the groups above it, so it bounds nothing itself. Mirrors the
	// Rust `group::Origin`.
	#record(entry: CachedGroup, start: bigint, late: boolean): void {
		const key = entry.group.start;
		if (late && !this.#startsAtKeys && start === key) return;
		if (late) {
			entry.unverified = true;
			// A plain frame reports progress before committing its span admission.
			if (this.#cached.get(key) === entry) this.#removeHeldStamp(key);
			for (const mirror of entry.mirrors.values()) hooks.unverifyGroup(mirror);
			if (entry.observer) hooks.unverifyGroup(entry.observer);
			return;
		}
		// A copy the cache already let go of bounds nothing.
		if (this.#cached.get(key) !== entry) return;
		entry.bound = true;
		sortedInsert(this.#bounds, { start: key, first: start, latest: start, end: start });
	}

	// The span of group `key` to raise as it writes a frame or ends: no later group starts below
	// either. Only a group still bound, or the watermark's, has one: a writer the cache let go of
	// may still write past where it was evicted. Mirrors the Rust `Spans::held`.
	#spanOf(key: bigint): Span | undefined {
		const bounds = this.#bounds;
		const at = bounds[lowerBound(bounds, key)];
		return this.#evicted?.start === key ? this.#evicted : at?.start === key ? at : undefined;
	}

	// Drop a group's checked span as it leaves the cache, raising the watermark to it when it was
	// evicted.
	#unbound(entry: CachedGroup, evicted = false): void {
		if (!entry.bound) return;
		entry.bound = false;
		const key = entry.group.start;
		const index = lowerBound(this.#bounds, key);
		const span = this.#bounds[index];
		if (span?.start !== key) return;
		this.#bounds.splice(index, 1);
		if (evicted && (this.#evicted === undefined || key > this.#evicted.start)) this.#evicted = span;
	}

	// The cached group at the newest key written, if still cached.
	#edgeEntry(): CachedGroup | undefined {
		const latest = this.#state.latest;
		return latest === undefined ? undefined : this.#cached.get(latest);
	}

	// The newest group remains replayable while the track is live, even after the group
	// closes: a catalog can publish one snapshot for the broadcast's whole lifetime. An
	// aborted one holds nothing worth replaying, so it ages out like any other.
	#protects(entry: CachedGroup): boolean {
		return (
			this.#state.closed.peek() === undefined &&
			entry.group.start === this.#state.latest &&
			!(entry.group.closed.peek() instanceof Error)
		);
	}

	// An evicted newest group leaves the cache unable to prove the wire edge.
	#cachedLargest(timescale?: Timescale) {
		const latest = this.#state.latest;
		if (latest === undefined || !this.#cached.has(latest)) return undefined;

		let largest: ReturnType<BroadcastWire["largest"]>;
		for (const { group } of this.#cache) {
			const count = hooks.groupFrameCount(group);
			if (
				(count > hooks.groupOffset(group) ||
					(timescale && hooks.groupWholeEnd(group) !== undefined && count === 0)) &&
				(largest === undefined || group.start > largest.groupId)
			) {
				const timed = timescale && hooks.groupLastTimedId(group, timescale);
				largest = { groupId: group.start, objectId: timed ?? BigInt(count - 1) };
			}
		}
		return largest;
	}

	// See `Debt.lacking`. Unlike the Rust `lacking`, a key below where the feed began, or one
	// its feed does not cover, is owed nothing even while a fill waits on it: a standby reports the
	// live edge alone, which such a feed never asked for. Until its publisher declares the feed, the
	// end its subscription asks bounds it.
	#owedFrom(key: bigint, from: number): number | undefined {
		if (this.#state.drops.at(key)) return undefined;
		const entry = this.#cached.get(key);
		if (entry) {
			if (entry.group.closed.peek() !== undefined) return undefined;
			return Math.max(from, hooks.groupFrameCount(entry.group));
		}
		const feed = this.#wire?.served?.feed;
		if (feed) {
			const unplaced = this.#wire?.served?.unplaced ?? [];
			if (![feed, unplaced].some((runs) => intersect(runs, key, key + 1n).length > 0)) return undefined;
		} else {
			const requested = this.#wire ? this.#requested.peek() : undefined;
			const end = requested && rangesEnd(wireHeld(requested).ranges);
			if (end !== undefined && key >= end) return undefined;
		}
		const lowest = this.#arrivals.lowest();
		if (lowest !== undefined && key < lowest) return undefined;
		// Arrived and since let go, or a gap the live feed gave up on.
		if (this.#arrivals.covers(key, key + 1n)) return undefined;
		return from;
	}

	#advanceLargest(largest: Position | undefined): void {
		if (!largest) return;
		const current = this.#state.largest.peek();
		if (current && !after(largest, current)) return;
		// A later report about a skipped group cannot reopen it.
		const skipped =
			current?.group === largest.group
				? this.#state.largestGroup === "skipped"
				: this.#state.drops.at(largest.group)?.reason === "skip";
		for (const state of [this.#state, ...this.#sinks]) {
			state.first ??= largest.group;
			state.largest.set(largest);
			state.largestGroup = skipped ? "skipped" : "open";
		}
	}

	#advanceObject(largest: Position | undefined): void {
		if (largest && (!this.#objectLargest || after(largest, this.#objectLargest))) this.#objectLargest = largest;
		this.#advanceLargest(largest);
	}

	/** The track's largest location: its newest group at the newest frame, or undefined before any. */
	largest(): Position | undefined {
		return this.#state.largest.peek();
	}

	// Evict the groups idle past the pool's window: every one when `full`, else a bounded scan.
	#evictExpired(full: boolean): void {
		if (this.#account.evictExpired(full)) this.#settle();
	}

	// Retain a source group and fan it out to every live sink; its frame 0 is checked
	// against this track when it lands.
	// `fetched` marks a group a fill answered, which the live feed never delivered: it accounts
	// for nothing the feed owes, as the Rust `insert` records arrivals only for visible groups.
	// `succeeds` is a failed copy of the same key this one takes over: its mirrors held open
	// for a duplicate continue on this one, and each sink in `kept` keeps its mirror.
	#publish(
		group: GroupProducer,
		fetched = false,
		succeeds?: { failed: GroupProducer; kept?: Map<TrackState, GroupConsumer> },
		budget = Number.POSITIVE_INFINITY,
	): void {
		this.#settle();
		if (!fetched) this.#markLapsed(group.start);
		const entry: CachedGroup = {
			group,
			charge: this.#account.charge(),
			mirrors: new Map<TrackState, GroupConsumer>(),
			arrived: now(),
			fetched: fetched || undefined,
		};
		hooks.chargeGroup(group, entry.charge);
		hooks.markFilled(group, fetched && budget);
		if (succeeds) hooks.succeedGroup(group, succeeds.failed);
		this.#undrop(group, fetched);
		hooks.onGroupAbort(group, (error) => {
			// An eviction takes the mirrors out itself, and a replaced copy is no longer the key's.
			if (EVICTED.has(error) || this.#cached.get(group.start) !== entry) return;
			// Skipped, by its producer or a relay's upstream: the key never existed, for good, which
			// any copy says.
			if (toStreamCode(error) === StreamCode.Skip) this.#skipCopy(entry);
			else {
				this.#removeHeldStamp(group.start);
				if (!fetched) this.#state.failedLive.add(group.start);
				this.#withhold(entry);
			}
		});
		void group.closed.then((closed) => {
			// An aborted live edge is no longer protected, so it may expire like any other.
			if (closed instanceof Error) this.#account.demote(entry);
			if (closed === null) {
				// A group the feed delivered whole accounts for its span: no other group starts
				// strictly inside it, so a pending tail owes none of them.
				const end = hooks.groupWholeEnd(group);
				if (!fetched && end !== undefined && end > group.start + 1n) this.#arrive(group.start + 1n, end);
				return;
			}
			// A re-created group already replaced this one.
			const current = this.#cached.get(group.start);
			if (current && current.group !== group) return;
			// A failed copy holds nothing to read, so each reader's probe misses it again.
			for (const sink of entry.mirrors.keys()) lose(sink, group.start);
			// Any abort but a skip is the copy's own, never the track's: like an evicted group it
			// records nothing, so a reader that still wants the key asks a fill for it again.
		});
		const key = group.start;
		hooks.spanGroup(group, {
			admit: (start) => {
				const late = this.#admitStart(key, start);
				return () => this.#record(entry, start, late);
			},
			reach: (at) => {
				const ceiling = this.#neighbors(key).ceiling;
				// TEMPORARY MIGRATION, delete the received copy's `>` in 0.23; see `#floorAfter`.
				if (ceiling !== undefined && (this.#copy ? at > ceiling : at >= ceiling)) throw new TimestampMismatch();
				return () => {
					const span = this.#spanOf(key);
					if (span) span.latest = max(span.latest, at);
				};
			},
			finish: (end) => {
				const ceiling = this.#neighbors(key).ceiling;
				if (ceiling !== undefined && end > ceiling) throw new TimestampMismatch();
				return () => {
					const span = this.#spanOf(key);
					if (span) span.end = max(span.end, end);
					// Its end bounds its own reach.
					for (const sink of this.#sinks) move(sink, key);
				};
			},
		});
		this.#cache.add(entry);
		this.#cached.set(group.start, entry);
		this.#forgetVerdict(group.start, group.start + 1n);
		sortedInsert(this.#keys, group.start);
		// Held again, so it is no longer gone.
		const gone = lowerBound(this.#departed, key);
		if (!fetched) sortedRemove(this.#stamps, key);
		if (!fetched && this.#departed[gone]?.start === key) this.#departed.splice(gone, 1);
		this.#fills.arrived(group.start);
		if (!fetched) {
			this.#newestProduced = max(this.#newestProduced ?? group.start, group.start);
			if (this.#legacyFeed === "bounded") {
				if (this.#boundedLatest === undefined) this.#boundedLatest = group.start;
				else if (this.#feedsFrom(group.start) && group.start > this.#boundedLatest) {
					this.#legacyFeed = "open";
					this.#boundedLatest = undefined;
				}
			}
		}
		this.#advance(group.start, !fetched);
		if (!fetched) {
			this.#arrive(group.start);
		}
		this.#produce(group.start);
		// A newer group demotes the live edge to an evictable one.
		const edge = this.#edgeEntry();
		this.#state.latest = max(this.#state.latest ?? 0n, group.start);
		if (edge && edge !== entry && !this.#protects(edge)) this.#account.demote(edge);
		this.#account.insert(entry);
		for (const sink of this.#sinks) {
			const mirror = succeeds?.kept?.get(sink);
			// Continued, it stays the sink's copy of the group, so the sink never holds two.
			if (mirror && mirror.closed.peek() === undefined) {
				entry.mirrors.set(sink, mirror);
				const at = lowerBound(sink.timeline, key);
				if (sink.timeline[at]?.start !== key) {
					sortedInsert(sink.timeline, this.#copy ? this.#observerOf(entry) : mirror);
					move(sink, key);
					sink.timelineChanged.update((revision) => revision + 1);
				}
				continue;
			}
			if (mirror) unlinkMirror(sink, mirror);
			this.#mirror(entry, sink);
		}
		// Follow the group's frames as they land, past the head `#advance` already named.
		const stop = hooks.groupProgress(group, (total) => {
			const reached = { group: group.start, frame: total };
			if (!this.#written || after(reached, this.#written)) this.#written = reached;
			if (!entry.unverified && total === hooks.groupOffset(group) + 1 && this.#cached.get(key) === entry) {
				const stamp = hooks.groupSpan(group).first;
				// A live departure still bounds readers after the fetched copy goes.
				if (stamp && (!fetched || this.#stamps[lowerBound(this.#stamps, key)]?.start !== key)) {
					// A start its key proves outlives a fetched copy of it, as a departed one does: a read
					// that abandons the fetch must not make the groups below look fresh again.
					sortedInsert(this.#stamps, {
						start: key,
						stamp,
						from: fetched && this.#proves(key, stamp) ? "fetched" : "held",
					});
					for (const sink of this.#sinks) move(sink, key);
				}
			}
			if (total > hooks.groupOffset(group)) this.#advanceObject({ group: group.start, frame: total - 1 });
			// A frame can change an owed hole's reach or drift edge without adding a group.
			for (const sink of this.#sinks)
				if (sink.waitingOrdered) sink.timelineChanged.update((revision) => revision + 1);
			this.#debtChanged(total > hooks.groupOffset(group));
		});
		void group.closed.then((closed) => {
			stop();
			this.#debtChanged();
			// Its end may expire it behind an edge only reported, with nothing landing above to say so.
			const bounded = (reportedKey(this) ?? 0n) > key;
			for (const sink of this.#sinks)
				if (bounded || sink.waitingOrdered) sink.timelineChanged.update((revision) => revision + 1);
			if (closed === null) this.#finishLargest(group.start);
			// A failed fill answer holds no end open (see #settled), so the end may settle now, as the
			// Rust `poll_outcome` judges again once any copy closes.
			else if (fetched) this.#settle();
		});
		// Give held mirrors the new live edge before pruning their timeline entry,
		// so their latency guard can preserve a terminal expiry verdict.
		this.#evictExpired(false);
		// Frames written before it joined count from here.
		this.#account.reclaim();
	}

	// Record a written key. It raises the largest too, at the head of an empty group, so
	// a later group below it never changes it. A group (`answers`) at or past the next free
	// key answers a pending refresh; anything else written there moves the key it
	// asks for.
	#advance(key: bigint, answers: boolean): void {
		const next = this.#received;
		const kept = this.#keptDrops();
		this.#received = max(next, key + 1n);
		if (this.#keptDrops() > kept) {
			this.#rearmDrops(kept);
			this.#trimDrops();
		}
		this.#advanceLargest({ group: key, frame: 0 });
		this.#endLargest();
		if (this.#pending && key >= next && answers) {
			this.#endRefresh();
			this.#floor = max(this.#floor, key);
		}
		// Even unanswered, the first key written ends the ask for the first group.
		this.#reportWanted();
	}

	// `start` as a group key: its value at the track's timescale, rounded down, or the key of an
	// unscaled timestamp on a scale-less track. A timed start before the track's info is accepted
	// has no timescale to key it in.
	#keyOf(start: Timestamp): bigint {
		const info = this.#state.info.peek();
		if (info === undefined && start.scale !== undefined)
			throw new Error("a timed group start needs the track's timescale: accept() it first");
		const rescaled = info === undefined ? start : rescale(info, start);
		return BigInt(rescaled.value);
	}

	// A new group of this track: a metadata copy's holds each frame's header alone.
	#newGroup(key: bigint): GroupProducer {
		const group = new GroupProducer(key);
		if (this.#meta) hooks.metaGroup(group);
		return group;
	}

	// Hold a group to this track's timedness, once the track has committed it.
	#bind(group: GroupProducer): void {
		const info = this.#state.info.peek();
		if (info) {
			hooks.bindGroupTimed(group, info);
			hooks.bindGroupCompression(group, info.compression === "deflate");
		}
	}

	// Whether a fill may still be written at `key`: while the track is open, or below where a
	// release cut it while its history is served.
	#takes(key: bigint): boolean {
		if (this.#state.closed.peek() === undefined) return true;
		return this.#servesHistory && this.#edge !== undefined && key < this.#edge;
	}

	// Refuse a write once the track is closed, but for a `fill` of its history, or at or past its
	// declared end. Mirrors the Rust `Writer::admit_group`.
	#writable(key: bigint, fill = false): void {
		if (fill ? !this.#takes(key) : this.#state.closed.peek() !== undefined) throw new Error("track is closed");
		const end = this.#state.end.peek()?.at;
		if (end !== undefined && key >= finalKey(end)) {
			throw new Error(`sequence ${key} is at or past the track's end ${end.group}/${end.frame}`);
		}
	}

	// Cap a group the end cuts, so it never holds a frame past the end.
	#cap(group: GroupProducer): void {
		const end = this.#state.end.peek()?.at;
		if (end !== undefined && end.frame !== 0 && end.group === group.start) hooks.limitGroup(group, end.frame);
	}

	/**
	 * Create the next group, after every group this track holds, whose first frame is `frame`: the
	 * group starts at its timestamp. Mirrors the Rust `append_group`.
	 *
	 * A timed track converts the timestamp into its timescale, rounding down, as {@link writeFrame}
	 * does; a scale-less track takes {@link Timestamp.unscaled} at the group's key. A timestamp that
	 * doesn't match the track, at or before a group this track holds, or at or below the latest
	 * frame of the group before it or inside that group's finished span ({@link GroupProducer.finishAt})
	 * throws {@link TimestampMismatch}, like a rewound frame, before the append skips or records
	 * anything.
	 *
	 * Appending says the producer will not go back, so it skips every start below the new group
	 * that it never produced or dropped, from just past its previous append (from 0 before the
	 * first, even after {@link Requests.createGroup}): consecutive appends name the span between
	 * their starts. A drop given there stays a drop. The skipped starts are then final: creating one
	 * throws {@link Skipped}.
	 *
	 * The same broadcast, track, and group start always name the same content, and nothing
	 * checks it: the broadcast remembers nothing of an earlier producer of the name. A recreated
	 * track, or a restarted publisher keeping its identity, keeps its starts moving forward, as
	 * its media time does, or uses a new track name or identity. Reusing a start only corrupts
	 * this broadcast for its readers. Datagram keys name no cached content and are exempt.
	 *
	 * Its later frames must match the track's {@link Info.timescale}: a scaled timestamp on every
	 * frame of a timed track, and on a scale-less one {@link Timestamp.unscaled} at the group's
	 * start, or the write throws {@link TimestampMismatch}.
	 */
	appendGroup(frame: Frame): GroupProducer {
		this.#checkFirst(frame.payload.byteLength);
		const group = this.#appendAt(this.#keyOf(frame.timestamp), true);
		return opened(group, () => {
			group.writeFrame(frame);
			return group;
		});
	}

	/**
	 * Append a group to a metadata copy, writing its first header without any payload.
	 * The timestamp and plain byte length must match the corresponding payload frame.
	 */
	appendHeader(info: FrameInfo): GroupProducer {
		this.#checkFirst(info.size, true);
		const group = this.#appendAt(this.#keyOf(info.timestamp), true);
		return opened(group, () => {
			group.writeHeader(info);
			return group;
		});
	}

	/**
	 * {@link appendGroup} with its first frame streamed: the group exists once this returns, and
	 * {@link FrameProducer.finish} hands it back to write the rest. Mirrors the Rust `append_frame`.
	 */
	appendFrame(info: FrameInfo): FrameProducer {
		this.#checkFirst(info.size);
		const group = this.#appendAt(this.#keyOf(info.timestamp), true);
		return opened(group, () => group.createFrame(info));
	}

	// Refuse a first frame of `size` bytes its group would refuse, before the group exists and
	// skips what it leaves below, as Rust's `first_frame` does: the caller can retry at its time.
	#checkFirst(size: number, meta = false): void {
		if (this.#meta !== meta) throw new Error("frame does not match the track subscription mode");
		if (meta) checkHeaderSize(size);
		else if (!Number.isSafeInteger(size) || size < 0) throw new RangeError("invalid frame size");
	}

	// Append a group at `key`, past every group held, skipping what it leaves below. With `first`,
	// its frame 0 lands at its key, checked against its neighbors before the track records anything.
	#appendAt(key: bigint, first = false): GroupProducer {
		if (key < this.#received) throw new TimestampMismatch();
		this.#writable(key);
		this.#refuseSkipped(key);
		if (first) this.#admitStart(key, key);
		const group = this.#newGroup(key);
		this.#bind(group);
		this.#cap(group);
		this.#publish(group);
		this.#settleAppend(key);

		return group;
	}

	// Skip any `[start, end)`, returning the cached keys it left alone, none for a repeat of the last
	// upstream verdict, which reported them. A skip from a publisher's
	// `Requests` or from upstream (`supersede`) supersedes a copy that has not finished the original
	// group, open or aborted, as the publisher retracting it mid-group leaves it; only a finished
	// copy contradicts it, which a subscriber reports. A group end's inner starts leave every cached
	// group. Mirrors the Rust `TrackState::skip_groups`.
	#skipReceived(start: bigint, end: bigint, source: "answer" | "received" | Instant): Run[] {
		const supersede = typeof source === "string";
		if (this.#state.closed.peek() !== undefined) return [];
		if (source === "received" && this.#repeats(start, end, skipHole())) return [];
		const cached: Run[] = [];
		const superseded: CachedGroup[] = [];
		for (const [key, entry] of this.#cachedIn(start, end)) {
			// This port marks no copy closed at a transport bound, so any clean close is a finish.
			if (supersede && entry.group.closed.peek() !== null) superseded.push(entry);
			else insertRun(cached, key, key + 1n);
		}
		for (const entry of superseded) {
			// An open copy ends with the skip, which takes it out as it aborts; one already ended is
			// taken out here.
			if (entry.group.closed.peek() === undefined)
				hooks.abortGroup(entry.group, new StreamError(StreamCode.Skip, { message: "group skipped" }));
			if (this.#cached.get(entry.group.start) === entry) this.#skipCopy(entry);
		}
		const span = source === "answer" ? this.#fills.answerSpan(start, end) : undefined;
		this.#skipGaps(cached, start, end, source instanceof Instant ? source : span);
		if (source === "received") this.#lastVerdict = { start, end, hole: skipHole(), expires: this.#dropExpiry() };
		return cached;
	}

	// Skip what of `[start, end)` neither `kept` nor an earlier skip names, replacing any drop.
	#skipGaps(kept: readonly Run[], start: bigint, end: bigint, source?: Run | Instant): void {
		const skipped = this.#state.drops.overlapping(start, end).filter((run) => run.reason === "skip");
		const named: bigint[] = [];
		for (const gap of runGaps(kept, start, end)) {
			this.#forgetSkipped(gap.start, gap.end);
			for (const open of runGaps(skipped, gap.start, gap.end)) {
				for (const key of this.#startedAt.keys()) if (key >= open.start && key < open.end) named.push(key);
				this.#drop(open.start, open.end, skipHole(), undefined, source);
			}
		}
		this.#withdrawStarts(named);
	}

	// Record a key this track's own publisher produced, for the next append to skip around.
	#produce(key: bigint): void {
		this.#keepSettled(key, key + 1n);
	}

	// Record `[start, end)` this track's own publisher produced or dropped, so a later append,
	// skip, or closed handle never skips it, even once the cache forgets the drop.
	#keepSettled(start: bigint, end: bigint): void {
		if (this.#wire) return;
		insertRun(this.#produced, max(start, this.#appended ?? 0n), end);
	}

	// An append settles the head and clears only the starts it passed.
	#settleAppend(key: bigint): void {
		this.#settleHead(key);
		this.#appended = key + 1n;
		this.#produced = removeRun(this.#produced, 0n, key + 1n);
		this.#fillDrops = removeRun(this.#fillDrops, 0n, key + 1n);
	}

	// Skip every key below `end` this track's own publisher never produced, skipped, or dropped,
	// from just past its previous append (or 0 before the first, even when groups were created
	// earlier), except `taken`, which a fill already handed out still answers. A drop given there
	// keeps its verdict. Once nothing there is taken, `end` becomes the settled boundary, so a drop
	// below it the cache later forgets still reads as gone without a run of its own. A group created
	// at or past `end` stays produced, for an append that must pass it. Mirrors the Rust
	// `TrackState::skip_to`.
	#settleHead(end: bigint, taken: readonly Run[] = []): void {
		// A received copy records nothing it produced, so it settles nothing before its first append.
		const from = this.#appended ?? (this.#wire ? undefined : 0n);
		if (from === undefined) return;
		if (from >= end) {
			this.#fillDrops = removeRun(this.#fillDrops, 0n, end);
			return;
		}
		const kept = this.#kept(from, end);
		for (const run of taken) insertRun(kept, run.start, run.end);
		for (const run of this.#state.drops.overlapping(from, end)) insertRun(kept, run.start, run.end);
		for (const gap of runGaps(kept, from, end)) this.#settleRun(gap.start, gap.end);
		// A fill still out may yet create a key there, which the boundary would call settled.
		if (taken.some((run) => run.start < end && from < run.end)) return;
		this.#produced = removeRun(this.#produced, 0n, end);
		this.#fillDrops = removeRun(this.#fillDrops, 0n, end);
		this.#appended = end;
	}

	// Inside a fill's lost records only a retained skip proves a key never existed.
	#settleRun(start: bigint, end: bigint): void {
		let from = start;
		for (const lost of this.#fillDrops.filter((drop) => drop.start < end && start < drop.end)) {
			const drop = { start: max(lost.start, start), end: min(lost.end, end) };
			this.#drop(from, drop.start, skipHole());
			let inside = drop.start;
			for (const gap of runGaps(this.#retiredSkips, drop.start, drop.end)) {
				this.#drop(inside, gap.start, skipHole());
				this.#drop(gap.start, gap.end, dropHole());
				inside = gap.end;
			}
			this.#drop(inside, drop.end, skipHole());
			from = drop.end;
		}
		this.#drop(from, end, skipHole());
	}

	// Record `[start, end)`, which this track's own publisher dropped through a fill. Mirrors the Rust `TrackState::record_lost`.
	#recordLost(start: bigint, end: bigint): void {
		if (this.#wire) return;
		const from = this.#appended !== undefined && start < this.#appended ? this.#appended : start;
		if (from >= end) return;
		insertRun(this.#fillDrops, from, end);
		if (this.#fillDrops.length > MAX_FILL_DROPS) {
			this.#fillDrops = [
				{ start: this.#fillDrops[0].start, end: this.#fillDrops[this.#fillDrops.length - 1].end },
			];
		}
	}

	// The keys of `[from, end)` this track's own publisher produced, or still caches.
	#kept(from: bigint, end: bigint): Run[] {
		const kept = [...this.#produced];
		for (const cached of this.#cached.keys()) {
			if (cached >= from && cached < end) insertRun(kept, cached, cached + 1n);
		}
		return kept;
	}

	// Once no {@link Requests} handle is left to create them, skip the keys below the newest group
	// this track's own publisher never produced, skipped, or gave up, from just past its previous
	// append or skip (or 0), except `taken`, which a fill already handed out still answers: its
	// close does this again, and only then does the newest group become the settled boundary (see
	// `#settleHead`). A declared end changes nothing: no writer is left to create below the newest
	// group. Mirrors the Rust `TrackState::skip_unclaimed`, whose arrivals account a forgotten drop.
	#skipUnclaimed(taken: readonly Run[]): void {
		if (this.#copy || this.#state.closed.peek() !== undefined) return;
		// No handler is left to answer what the read window retired, so the skips it still
		// retains go back to readers, keeping their original deadlines.
		const claimed: Run[] = [];
		for (const run of taken) insertRun(claimed, run.start, run.end);
		const retired = this.#retiredSkips.flatMap((run) => runGaps(claimed, run.start, run.end));
		for (const run of retired) this.#drop(run.start, run.end, skipHole());
		this.#settleHead(this.#received - 1n, taken);
	}

	// Refuse a key the publisher declared skipped: a skip is final.
	#refuseSkipped(key: bigint): void {
		if (
			this.#state.drops.at(key)?.reason === "skip" ||
			this.#retiredSkips[runsFrom(this.#retiredSkips, key)]?.start <= key
		)
			throw new Skipped(key);
	}

	// A group whose first frame is `frame` at its key, below the newest group or not, replacing any
	// group there: what {@link Requests.createGroup} writes.
	#create(frame: Frame): GroupProducer {
		this.#checkFirst(frame.payload.byteLength);
		const group = this.#createGroup(this.#keyOf(frame.timestamp), 0, { replace: true, first: true });
		return opened(group, () => {
			group.writeFrame(frame);
			return group;
		});
	}

	// `replace` lets a live copy of the key go; without it only a copy that failed, or one a
	// copy from frame 0 can serve better, gives way, and any other throws. With `first`, its
	// frame 0 lands at its key, checked against its neighbors before the track records anything.
	#createGroup(
		key: bigint,
		start: number,
		{
			fetched = false,
			replace = false,
			first = false,
			budget,
		}: { fetched?: boolean; replace?: boolean; first?: boolean; budget?: number } = {},
	): GroupProducer {
		checkKey(key);
		this.#writable(key, fetched);
		// A skip says the key will never be produced, so it is final. A drop is not: a
		// publisher may re-create a group it cut or aborted.
		this.#refuseSkipped(key);
		if (first) this.#admitStart(key, key);
		const existing = this.#cached.get(key);
		let kept: Map<TrackState, GroupConsumer> | undefined;
		const failed = existing?.group.closed.peek() instanceof Error ? existing.group : undefined;
		// Whatever is there still dates the group below until it goes.
		if (existing) this.#markLapsed(key);
		const outdone = existing?.lapsed || (start === 0 && existing && hooks.groupHeadless(existing.group));
		if (existing && !failed && (replace || outdone)) {
			// The producer's own replacement, a copy from frame 0 (a fill a bounded reader asked or
			// the feed's own) replacing one that can't serve its head, or one upstream sent again after
			// the copy here lapsed, which proves it fresh. One still arriving keeps
			// arriving for the readers already holding it, outside the cache.
			this.#unlink(existing);
			this.#uncache(existing);
			this.#detach(existing.group);
		} else if (existing) {
			if (!failed) {
				throw new Error(`duplicate group: key=${key}`);
			}
			// A mirror the failed copy kept open, held for a duplicate, is the new copy's to continue.
			for (const [sink, mirror] of existing.mirrors) {
				if (mirror.closed.peek() !== undefined || !hooks.readsMirrored(mirror)) continue;
				kept ??= new Map();
				kept.set(sink, mirror);
				existing.mirrors.delete(sink);
			}
			// Subscribers may have seen the aborted incarnation's start, so it stays a watermark.
			this.#evict(existing);
			this.#uncache(existing, true);
		}

		const group = this.#newGroup(key);
		// Mirrors copy the absolute indices, so set them before publishing to any sink.
		hooks.startGroup(group, start);
		this.#bind(group);
		this.#cap(group);
		this.#publish(group, fetched, failed && { failed, kept }, budget);
		return group;
	}

	// The flights of group `key` still arriving that a rider reads, pruning the rest: one nobody
	// reads is abandoned, which its handler stops serving, and a finished one boards nobody new.
	#ridden(key: bigint): GroupProducer[] {
		const flights = this.#flights
			.get(key)
			?.filter((group) => group.closed.peek() === undefined && group.demand().wanted.peek());
		if (flights?.length) this.#flights.set(key, flights);
		else this.#flights.delete(key);
		return flights ?? [];
	}

	// The copies of group `key` a reader past what its copy held may ride: the cached copy, then
	// each flight still read. Mirrors the Rust `TrackState::ride`'s candidates.
	*#copies(key: bigint): Generator<{ group: GroupProducer; flight: boolean }> {
		const cached = this.#cached.get(key)?.group;
		if (cached && !(cached.closed.peek() instanceof Error)) yield { group: cached, flight: false };
		for (const group of this.#ridden(key)) yield { group, flight: true };
	}

	// Keep a replaced `group` for the teardown to end, though the cache no longer holds it.
	#detach(group: GroupProducer): void {
		this.#detached.add(group);
		if (this.#detached.size <= 2 * this.#detachedKept) return;
		for (const kept of this.#detached) {
			if (kept.closed.peek() !== undefined) this.#detached.delete(kept);
		}
		this.#detachedKept = this.#detached.size;
	}

	/**
	 * Declare the track's exclusive end, possibly ahead of the live edge, mirroring the Rust
	 * `finish_at`.
	 *
	 * `end` is the first position that will never be produced: a track whose last group is
	 * 89 finishes at `{ group: 90, frame: 0 }`, and `{ group: 89, frame: 5 }` also caps group
	 * 89 at frames 0 to 4. Groups and frames below it are still accepted; anything
	 * at or past it is refused. Unlike {@link close} it is not terminal: call `close()` once
	 * the remaining groups are written. Readers end once the live edge reaches the end's
	 * group, independently of closure. Throws if the track is closed, already has an end, or
	 * `end` would orphan a group or frame already produced or sit at or below a group
	 * {@link Requests.dropGroups} gave up. Use {@link finish} to end at the live edge, or past it
	 * when {@link Requests.dropGroups} gave up a higher group.
	 */
	finishAt(end: Position): void {
		if (this.#state.closed.peek() !== undefined) throw new Error("track is closed");
		const declared = this.#state.end.peek()?.at;
		if (declared !== undefined) throw new Error(`track already ends at ${declared.group}/${declared.frame}`);
		this.#refuseDropsPast(end);
		this.#declareEnd(end, "local");
	}

	// This track's own publisher gave up a group at or past `end` with `Requests.dropGroups`, so
	// the end contradicts it. Every other drop there is forgotten instead (see `#declareEnd`): a
	// copy's wire verdict, since refusing it would fail the session every broadcast on it shares,
	// and a fill's miss, which answers a reader that asked past what the source had. The
	// publisher's own drops at or past an end above the newest group are in `#produced` (see
	// `#keepSettled`), while a fill's are not. Mirrors the Rust `refuse_dropped_past`.
	#refuseDropsPast(end: Position): void {
		if (this.#copy) return;
		const final = finalKey(end);
		const own = (start: bigint, end: bigint) => this.#produced.some((run) => run.start < end && start < run.end);
		const past = this.#state.drops.overlapping(final, UNBOUNDED);
		if (past.some((run) => run.reason !== "skip" && own(max(run.start, final), run.end))) {
			throw new ProtocolViolation(`track end ${end.group}/${end.frame} is below a group the publisher dropped`);
		}
	}

	// The wire's end: repeating it is a no-op, and a mid-group end may refine the group
	// boundary it falls just before. Mirrors the Rust
	// `finish_at` on a `received()` copy. Only a wire subscription owes a tail below the end: a
	// FETCH's end leaves nothing in flight, as the Rust `set_end` a fill declares. An end that
	// lands after the track closed, such as a viewer releasing it while the marker was in
	// flight, has nothing left to end.
	#endPending(end: Position): void {
		const declared = this.#state.end.peek();
		const tail = this.#wire !== undefined ? "pending" : "local";
		if (declared === undefined) {
			if (this.#state.closed.peek() !== undefined) return;
			this.#declareEnd(end, tail);
		} else if (declared.at.group !== end.group || declared.at.frame !== end.frame) {
			if (declared.at.frame !== 0 || end.frame === 0 || finalKey(end) !== declared.at.group) {
				throw new ProtocolViolation(`conflicting track end: ${end.group}/${end.frame}`);
			}
			this.#declareEnd(end, declared.tail === "local" ? tail : declared.tail);
		}
		this.#owe();
	}

	// Settle a received copy's pending tail once its subscription finishes cleanly, preserving the
	// declared end even when trailing keys were skipped, dropped, or never asked.
	#settleTail(): void {
		const declared = this.#state.end.peek();
		if (declared?.tail !== "pending") return;
		const settled: End = { ...declared, tail: "settled" };
		for (const state of [this.#state, ...this.#sinks]) {
			state.end.set(settled);
			state.owed.set(false);
		}
		this.#endLargest();
	}

	// Record that the live feed accounted for `[start, end)`, then fold the gaps that aged out.
	#arrive(start: bigint, end = start + 1n): void {
		const at = now();
		this.#arrivals.account(start, end, at);
		// Only a gap folds, so an in-order feed never reads the subscription.
		if (this.#arrivals.hasGaps()) this.#arrivals.expire(at, this.#grace());
		this.#owe();
		this.#debtChanged();
	}

	// The grace the session's tail uses, from the widest budget the track's subscribers ask for,
	// bounded by how long the publisher keeps a superseded group fresh. The demand asked upstream is
	// not. None on a local track or a copy whose wire names every start.
	#grace(): Duration | undefined {
		if (this.#proven || !this.#wire) return undefined;
		const maxDelay = Duration.millis(this.#requested.maxDelay());
		const maxAge = this.#state.info.peek()?.maxAge;
		return grace(maxAge == null ? maxDelay : maxDelay.min(maxAge));
	}

	// Tell every reader whether the pending tail still owes a group below the end.
	#owe(): void {
		const end = this.#state.end.peek();
		if (end?.tail !== "pending") return;
		const owed = this.#owes(finalKey(end.at));
		for (const state of [this.#state, ...this.#sinks]) state.owed.set(owed);
		this.#endLargest();
	}

	// Settle the outcome cleanly once the declared end is reached and settled. Also run before a
	// write that could reopen it (a late group below the end, a fresh grace for the tail): that
	// write is still served, but the clean outcome stays final. Mirrors the Rust `latch_settled`.
	#settle(): void {
		if (this.#state.outcome.peek() === undefined && this.#settled()) this.#state.outcome.set(null);
	}

	// Whether the pending tail misses a key from where the feed starts up to `final`: one
	// no live group delivered, in a gap younger than the grace. Judged by the
	// arrivals, not the cache, so an evicted group counts as delivered.
	//
	// The feed starts at the declared start while the demand keeps the floor its SUBSCRIBE asked
	// for, since an update gets no fresh START: a moved floor stands on its own, and moving
	// back restores the START. Without either, the lowest arrival ever stands in for it.
	// Until the START arrives, the feed start is pending; the requested floor still bounds it.
	// A local track has no feed, so what its subscribers ask bounds nothing, as in Rust.
	// The floor the wire asks below which nothing is requested, a placed join from its group, as
	// the subscriber sends it. Mirrors the Rust `Subscription::start`.
	#requestedStart(): bigint | undefined {
		const requested = this.#requested.peek();
		if (requested === undefined) return undefined;
		const { ranges, placed } = wireHeld(requested);
		return wireSpan(placedAsTimes(ranges, placed)).start;
	}

	#feedStart(): bigint | "pending" | undefined {
		if (!this.#wire) return undefined;
		const requested = this.#requestedStart();
		const served = this.#wire?.served;
		if (!served || served.requested !== requested) return requested;
		// Placed afresh by an update, which gets no new START, so the feed may reach any group.
		if (served.restated) return 0n;
		if (served.start === null) return requested;
		if (served.start !== undefined) return served.start;
		// A closed track never gets its START.
		return this.#state.closed.peek() === undefined ? "pending" : requested;
	}

	// The first group this copy's feed vouches for. A restated feed reaches below the START, whose
	// publisher re-offers what lies there, which may still be on its way: it vouches only from the
	// START, so a fill still asks nothing below it. As the Rust feed start, which an update leaves.
	#vouchedFeed(): bigint | "pending" | undefined {
		const restated = this.#wire?.served?.restated ? this.#wire.served : undefined;
		if (restated) return typeof restated.start === "bigint" ? restated.start : restated.requested;
		return this.#feedStart();
	}

	// The lowest group a reader whose ranges name `named` (undefined for one reaching back to
	// the oldest group) asks a fill for, or undefined for no bound. Below a start resolved from
	// the budget, each reader fills what its own budget reaches; otherwise only what its ranges
	// name; and never on a wire whose fills cannot judge a group by that budget. Mirrors the
	// Rust `TrackState::unasked`, with #unasked. Fetches are never bounded by it.
	#fillFloor(named: bigint | undefined): bigint | undefined {
		const wire = this.#wire;
		if (!wire) return undefined;
		const feed = this.#vouchedFeed();
		const start = feed === "pending" ? wire.served?.requested : feed;
		if (start === undefined || start === 0n) return undefined;
		if (wire.starts.fillsFromStart) return start;
		// The START applies only while the demand keeps the floor it answered, as `#feedStart`.
		const served = wire.served;
		const resolved =
			(wire.starts.resolvesStart === true || served?.resolved === true) &&
			typeof served?.start === "bigint" &&
			served.requested === this.#requestedStart();
		if (resolved) return undefined;
		return named === undefined || named >= start ? start : undefined;
	}

	// The runs below where the feed starts that a reader asks no fill for, lowest first, when its
	// ranges name `named` (as #fillFloor takes it) and it asked for the budget `asked`, before any max
	// age clamps it: all of them while the feed runs.
	//
	// A feed whose end is known re-offers nothing, so only a fill can bring what an earlier live join
	// left out. A reader asking for unlimited history there needs no budget to judge it by, while a
	// finite one stays behind the start. Mirrors the Rust `TrackState::unasked`.
	#unasked(named: bigint | undefined, asked: Budget): Run[] {
		const start = this.#fillFloor(named);
		if (start === undefined) return [];
		const { starts, served } = this.#wire ?? {};
		// A start resolved for an unlimited subscription left nothing out from the group it asked for, but
		// says nothing of the ones below. A pending one is unknown.
		const everything = starts?.fillsFromStart && starts.resolvesStart && served?.limited === false;
		const leftOut = everything ? min(served.requested ?? 0n, start) : start;
		// With nothing unlimited asked, no run needs a look of its own.
		const finite = asked.widest() < NO_MAX_DELAY;
		if (this.#state.end.peek() === undefined || leftOut === 0n || finite || this.#vouchedFeed() === "pending")
			return [{ start: 0n, end: start }];
		const below = asked.runs(0n, leftOut).flatMap(([run, budget]) => (budget < NO_MAX_DELAY ? [run] : []));
		return leftOut < start ? [...below, { start: leftOut, end: start }] : below;
	}

	// A copy whose wire names every start owes its tail until its session settles it: that
	// session's own tail waits for every group it owes and every range's start, which only it knows
	// were asked, so the copy never ends on what it happens to hold. Mirrors the Rust `tail_deadline`.
	#owes(final: bigint): boolean {
		if (!this.#wire || this.#state.end.peek()?.tail !== "pending") return false;
		if (this.#proven) return true;
		const floor = this.#tailFloor();
		// A key the publisher gave up is owed no more. A stale verdict is not receipt: a new
		// upstream subscription supersedes it, leaving those groups unknown again, as in Rust.
		const drops = this.#state.drops;
		const missing = (start: bigint, end: bigint): boolean =>
			this.#arrivals.gaps(start, end).some((gap) => {
				const given = drops.overlapping(gap.start, gap.end).filter((run) => run.maxAge === undefined);
				return runGaps(given, gap.start, gap.end).length > 0;
			});
		return missing(min(floor, final), final);
	}

	// The lowest key a received copy's tail owes: where the feed starts, everything while a pending
	// start names no floor, or before a start is declared, the lowest arrival ever, which no group
	// leaving the arrivals raises. Mirrors the Rust `TrackState::tail_floor`.
	#tailFloor(): bigint {
		const feed = this.#feedStart();
		if (feed === "pending") return this.#wire?.served?.requested ?? 0n;
		return feed ?? this.#arrivals.lowest() ?? 0n;
	}

	// Whether the declared end is reached and the pending tail owes nothing below it: no group
	// below the end arrives any longer. Mirrors the Rust `TrackState::is_complete`.
	#complete(): boolean {
		const end = this.#state.end.peek();
		return end !== undefined && reaches(this.#received, this.#state.drops, end) && !this.#owes(finalKey(end.at));
	}

	#declareEnd(end: Position, tail: End["tail"]): void {
		const { group, frame } = end;
		if (typeof group !== "bigint" || group < 0n || !Number.isSafeInteger(frame) || frame < 0) {
			throw new RangeError(`invalid track end: ${group}/${frame}`);
		}
		const final = finalKey(end);
		if (final < this.#received) {
			throw new ProtocolViolation(`track end ${group}/${frame} is below the next sequence ${this.#received}`);
		}
		const cut = frame === 0 ? undefined : this.#cached.get(group)?.group;
		if (cut) hooks.limitGroup(cut, frame);
		const declared: End = { at: { group, frame }, tail };
		// Nothing at or past the end exists: a copy's drop or stale verdict recorded there before the
		// end was known is forgotten, or a reader would ask for what can never arrive.
		if (this.#wire?.dropped) this.#wire.dropped = removeRun(this.#wire.dropped, final, UNBOUNDED);
		for (const run of [...this.#state.drops.overlapping(final, UNBOUNDED)]) {
			if (run.reason !== "skip") this.#setDrops(max(run.start, final), run.end);
		}
		for (const state of [this.#state, ...this.#sinks]) state.end.set(declared);
		this.#endLargest();
	}

	// Group `key` holds every frame it will have: it closed cleanly, its stream finished.
	// A group name fixes its content, so no legal write raises the largest past it.
	#finishLargest(key: bigint): void {
		if (this.#state.largest.peek()?.group === key && this.#largestOpen)
			for (const state of [this.#state, ...this.#sinks]) state.largestGroup = "finished";
		this.#endLargest();
	}

	// The largest group may still grow until it closes cleanly or is skipped.
	get #largestOpen(): boolean {
		return this.#state.largest.peek() !== undefined && this.#state.largestGroup === "open";
	}

	// Whether the declared end leaves room for nothing past the largest position known here: its group
	// finished, and no group was ever produced between that group and the end. Mirrors the Rust
	// `TrackState::end_proves_edge`.
	#endProvesEdge(): boolean {
		const { end, largest, drops, largestGroup } = this.#state;
		const declared = end.peek();
		if (declared === undefined) return false;
		const newest = largest.peek()?.group;
		if (newest !== undefined && largestGroup !== "finished") return false;
		const past = newest === undefined ? 0n : pastSpan(this, newest);
		const final = finalKey(declared.at);
		return past >= final || drops.skipsCover(past, final);
	}

	// The last time below the declared end of a completed lite-07 copy that does not know the track's
	// final group: asking its upstream which group contains that time names it. The subscription that
	// ended the copy owed only what it asked, so the newest group known here may be far from the last
	// one. It is the last once it reaches the end, every key between is gone, or upstream answered. The
	// end alone names no group: the final one starts anywhere below it. Undefined with nobody left to
	// ask, when what is held has to do. Mirrors the Rust `TrackState::unknown_tail`.
	#unknownTail(): bigint | undefined {
		if (!this.#placesEnded()) return undefined;
		const declared = this.#state.end.peek();
		const end = declared === undefined ? 0n : finalKey(declared.at);
		if (end === 0n) return undefined;
		const last = end - 1n;
		const largest = this.#state.largest.peek()?.group;
		const past = largest === undefined ? 0n : pastSpan(this, largest);
		const drops = this.#state.drops;
		if (this.#tailAnswered.has(last) || drops.givenUp(past, end, Number.POSITIVE_INFINITY)) return undefined;
		return containingReceived(this, drops, this.#timeStarts, last) === "unknown" ? last : undefined;
	}

	// The times this completed copy's upstream still has to place before a read on to its final group
	// knows it: the last below the end (see #unknownTail), until the group it leads to presents a frame,
	// since nothing measures how stale the groups below are before that. An answer may only report that
	// group, and a fetch bring only part of it, so its own start asks for it whole. Empty once it is
	// known, as when nothing below is held: a fill then brings it. Mirrors the Rust
	// `TrackState::tail_asks`.
	#tailAsks(): bigint[] {
		const unknown = this.#unknownTail();
		if (unknown !== undefined) return [unknown];
		const end = this.#state.end.peek();
		const largest = this.#state.largest.peek()?.group;
		if (end === undefined || largest === undefined || !this.#placesEnded()) return [];
		const held = this.#cached.get(largest)?.group;
		if (held && !hooks.groupHeadless(held))
			return held.closed.peek() === undefined && hooks.groupFrameCount(held) === 0 ? [finalKey(end.at) - 1n] : [];
		const lowest = this.#keys[0];
		if (lowest === undefined || lowest >= largest) return [];
		if (this.#state.drops.covers(largest, largest + 1n) || this.#tailAnswered.has(largest)) return [];
		return [largest];
	}

	// Whether this lite-07 copy ended and its session still asks upstream to place a time on it.
	// Mirrors the Rust `TrackState::places_ended`.
	#placesEnded(): boolean {
		return (
			this.#wire !== undefined &&
			!this.#startsAtKeys &&
			!this.#state.dropsAnchors.peek() &&
			this.#state.closed.peek() === undefined &&
			this.#fills.serving &&
			this.#complete()
		);
	}

	// End the largest stream while the track stays open, once it can no longer advance: the
	// declared end is reached, and the largest group's content is final. Every key below
	// the end raised it already, so neither a late group below it nor a recreated copy of it
	// moves it after this. Reopened while a reader waits on the upstream to name the final group.
	#endLargest(): void {
		this.#settle();
		const asked = this.#unknownTail();
		if (asked !== undefined && this.#requested.asks().includes(asked)) {
			for (const state of [this.#state, ...this.#sinks]) state.largestEnded.set(false);
			return;
		}
		if (this.#state.largestEnded.peek() || this.#largestOpen) return;
		const end = this.#state.end.peek();
		if (end === undefined || !reaches(this.#received, this.#state.drops, end) || this.#owes(finalKey(end.at)))
			return;
		for (const state of [this.#state, ...this.#sinks]) state.largestEnded.set(true);
	}

	/**
	 * Declare the track's end after the highest key written, or after the highest group
	 * {@link Requests.dropGroups} gave up above it, returning it as {@link Finished}. The keys
	 * between the highest key written and that drop that were never produced are skipped, so a
	 * track that wrote groups 0 to 5 and dropped 8 and 9 ends at 10, with 6 and 7 skipped. A
	 * no-op once an end is declared or the track closed, so a cleanup path can finish whatever
	 * the track's state. A track that closed first keeps its outcome and declares no end, so its
	 * readers' `finished()` rejects.
	 *
	 * Not terminal: groups below the end may still be written. Readers end once the live edge
	 * reaches it.
	 */
	finish(): Finished {
		if (this.#state.end.peek() !== undefined || this.#state.closed.peek() !== undefined) return this;
		// Past the publisher's own drop above the newest group, so it stays a gap before the end at
		// every hop. The keys up to it the publisher never produced are skipped, as an append past
		// them would, or a reader would wait on them while the producer is held. Mirrors the Rust
		// `TrackState::finish_local`.
		const next = this.#received;
		const end = max(next, this.#ownDroppedEnd(next) ?? next);
		this.finishAt({ group: end, frame: 0 });
		if (end > next) {
			const kept = this.#kept(next, end);
			for (const run of this.#state.drops.overlapping(next, end)) insertRun(kept, run.start, run.end);
			// Skipped outright, not through `#settleRun`: a local track keeps every drop at or above its
			// edge, so adding these keys to `#fillDrops` would report them lost.
			for (const gap of runGaps(kept, next, end)) this.#drop(gap.start, gap.end, skipHole());
		}
		return this;
	}

	// One past the highest group at or past `from` this track's own publisher gave up with
	// `Requests.dropGroups`: those at or above `#appended` are in `#produced` (see
	// `#keepSettled`). Mirrors the Rust `TrackState::own_dropped_end`.
	#ownDroppedEnd(from: bigint): bigint | undefined {
		if (this.#copy) return undefined;
		for (let i = this.#produced.length - 1; i >= 0; i--) {
			const run = this.#produced[i];
			if (run.end <= from) return undefined;
			const own = this.#state.drops
				.overlapping(max(run.start, from), run.end)
				.filter((drop) => drop.reason !== "skip");
			const last = own.at(-1);
			if (last) return min(last.end, run.end);
		}
		return undefined;
	}

	// Readers and completed groups belong to the logical track. Each acceptance owns
	// one writer, so a stale close (even a method saved before renewal) cannot retire its successor.
	#serve(renew: () => boolean, handlers: Set<Requests>): Producer {
		let released = false;
		const close = () => {
			if (released) return;
			released = true;
			const open = this.#state.closed.peek() === undefined;
			const wanted = this.#state.end.peek() === undefined && this.#wanted.peek();
			// Enqueue before the last old handler closes. The new request holds
			// the history open until its publisher can take over its fills.
			const renewing = open && wanted && !this.#renewed && this.#broadcastClosed?.peek() !== null && renew();
			if (renewing) {
				for (const handler of handlers) handler.close();
				this.#renewed = true;
				for (const { group } of this.#cache) {
					if (group.closed.peek() === undefined) hooks.abortGroup(group, new StreamError(StreamCode.Old));
				}
				return;
			}
			this.close();
		};
		return new Proxy(this, {
			get: (producer, key) => {
				if (key === "close") return close;
				const value = Reflect.get(producer, key, producer);
				if (typeof value !== "function") return value;
				return (...args: unknown[]) => {
					if (released) throw new Error("track producer closed");
					if (key === "requests") return requestsOf(this.#fills, handlers);
					return Reflect.apply(value, producer, args);
				};
			},
		});
	}

	/**
	 * Release this producer. Idempotent.
	 *
	 * With an end declared ({@link finish} or {@link finishAt}), the track ends
	 * there and its subscribers drain to it. Without one, subscribers get a terminal `Dropped`
	 * error, or `Unroutable` if the broadcast already closed. A replacement `createTrack` does not
	 * continue a dropped track. This is the only way to stop a track, mirroring a dropped Rust
	 * `track::Producer`; refuse a request with an error through `Request.reject` instead.
	 */
	close(): void {
		if (this.#state.end.peek() !== undefined) {
			this.#close(undefined, true);
			return;
		}
		const abort =
			this.#broadcastClosed?.peek() === null
				? new StreamError(StreamCode.Unroutable, { message: `track ${this.name} closed without finish` })
				: new Dropped(`track ${this.name} dropped without finishing`);
		this.#close(abort, true);
	}

	// `abort` is undefined for a clean close, which keeps whatever end was declared. A received
	// copy released because nobody wants it closes cleanly without one: a dead route, not finished
	// content. Only a producer `released`, not an abort, leaves its handlers serving its history. A
	// `cut` abort ends readers with its error even once the end settled.
	#close(abort: Error | undefined, released = false, cut = false) {
		if (this.#state.closed.peek() !== undefined) return;
		const home = this.#home;
		this.#broadcastClosed = undefined;
		// Cut where its publisher left it: at its end, or past its newest group or its own drop above
		// that, as `finish` would have ended it. Its history is served below that while its broadcast
		// stays open and a handler does, as a relay's copy is never its own publisher.
		const declared = this.#state.end.peek();
		const next = this.#received;
		this.#edge = declared ? finalKey(declared.at) : max(next, this.#ownDroppedEnd(next) ?? next);
		this.#servesHistory =
			released && home !== undefined && home.peek() === undefined && !this.#copy && this.#fills.handled;
		if (this.#servesHistory) {
			this.#homeWatch = home?.changed(() => this.#endHistory());
			this.#fills.cut(this.#edge);
		}
		// Told first, as a dropped Rust producer unlists before its track closes: it finished only
		// when released cleanly at a declared end, and an abort never did.
		const finished = abort === undefined && this.#state.end.peek() !== undefined;
		for (const listener of this.#onRelease.splice(0)) listener(finished);
		// A gap past the grace was lost before the abort rather than cut off by it.
		if (abort && this.#state.end.peek()?.tail === "pending") this.#arrivals.expire(now(), this.#grace());
		let hidden: Error | undefined;
		if (abort && !cut && (this.#state.outcome.peek() === null || this.#settled())) {
			hidden = abort;
			abort = undefined;
		}
		// Taken before the open groups go, for the readers that start past the last of them (see
		// `Subscriber.#readEnding`).
		const drainedFrom = abort && !cut ? this.#drainedFrom() : undefined;
		if (declared && drainedFrom !== undefined)
			for (const state of [this.#state, ...this.#sinks]) state.end.set({ ...declared, tail: { drainedFrom } });
		// Nobody will finish an open group or replace one that lapsed before the feed
		// aborted. Unlink them so only readers already holding them keep their frames.
		// A group arriving with the answer still belongs to the waiting reader.
		const closing = now();
		if (abort !== undefined) this.#markUnfedLapsed();
		const discard = [...this.#cache].filter(
			(entry) =>
				entry.group.closed.peek() === undefined ||
				(abort !== undefined && entry.lapsed && entry.arrived.lt(closing)),
		);
		const kept = this.#keptDrops();
		this.#refreshTimer?.abort.abort();
		this.#refreshTimer = undefined;
		this.#endRefresh(abort ?? this.#closedBeforeSent());
		this.#state.aborted = hidden;
		closeTrackState(this.#state, abort);
		if (this.#keptDrops() > kept) this.#rearmDrops(kept);
		// Closing a copy never supplies the missing tail of a group. Already finished groups
		// ignore the abort and stay readable; unfinished ones retain their truncation cause.
		const groupError =
			abort ??
			new StreamError(StreamCode.Cancel, { message: `track ${this.name} closed with unfinished groups` });
		for (const { group } of this.#cache) hooks.abortGroup(group, groupError);
		for (const group of this.#detached) hooks.abortGroup(group, groupError);
		this.#detached.clear();
		for (const flights of this.#flights.values()) for (const group of flights) hooks.abortGroup(group, groupError);
		this.#flights.clear();
		for (const entry of discard) {
			this.#unlink(entry);
			this.#uncache(entry);
		}
		// Finished groups stay buffered. A front can continue a short close on another copy,
		// which releasing the reader here would prevent.
		// One its history still serves is kept open, as one subscribing later is (see #addSink), until
		// its read or that history ends, waking on this release (see `Subscriber.#groupChanged`). Any
		// other ends as one subscribing later would on a release (see #readEnd), and with the abort
		// itself otherwise: a front's copy capped below an abort's cut is still owed what it took.
		if (this.#servesHistory) for (const sink of this.#sinks) this.#releaseOutcome(sink);
		else {
			for (const sink of this.#sinks) {
				// Only a sink this close ends records why: one already closed keeps its own end.
				if (sink.closed.peek() === undefined) sink.aborted = hidden;
				closeTrackState(sink, released ? this.#readEnd(sink, abort) : abort);
			}
			this.#sinks.clear();
		}
		for (const sink of [...this.#seats.keys()]) this.#unseat(sink);
		this.#reportWanted();
		// The former live edge becomes evictable too, its idle window restarted, so the close
		// never reclaims a group its subscribers have yet to drain.
		const edge = this.#edgeEntry();
		if (edge) {
			edge.charge.touch();
			this.#account.demote(edge);
		}
		this.#evictExpired(true);
		if (!this.#servesHistory) this.#endHistory();
	}

	// End the history a release left its fill handlers serving, or none: nothing more is filled, and
	// the readers it kept open end, having read what they could below the cut. Mirrors the Rust
	// `FillState::end_history`.
	#endHistory(): void {
		if (this.#fillsEnded.peek() !== undefined) return;
		this.#servesHistory = false;
		this.#homeWatch?.();
		this.#homeWatch = undefined;
		this.#fillsEnded.set(null);
		const closed = this.#state.closed.peek();
		for (const sink of this.#sinks) {
			if (sink.closed.peek() === undefined) sink.aborted = this.#state.aborted;
			closeTrackState(sink, this.#readEnd(sink, closed instanceof Error ? closed : undefined));
		}
		this.#sinks.clear();
		for (const fn of this.#onHistoryEnd.splice(0)) fn();
		this.#checkUnkept();
	}

	// Settle the outcome of `sink`, kept open by this released track's history for fills below the
	// cut, as #endHistory will close it, so its reader's `closed` and skip cursor see the release at
	// once, as a Rust reader sees a dropped track's outcome.
	#releaseOutcome(sink: TrackState): void {
		const closed = this.#state.closed.peek();
		if (sink.outcome.peek() === undefined)
			sink.outcome.set(this.#readEnd(sink, closed instanceof Error ? closed : undefined) ?? null);
	}

	// Tell whoever keeps this released track once it keeps nothing to read: no history served and
	// no group held. Released, it never regains either.
	#checkUnkept(): void {
		if (this.#state.closed.peek() === undefined || this.#answers(undefined, false)) return;
		for (const fn of this.#onUnkept.splice(0)) fn();
	}

	// Whether this released track answers `read` from what it kept. See `hooks.trackAnswers`.
	#answers(read: KeptRead | undefined, handled: boolean): boolean {
		const holds = (key: bigint) => {
			const group = this.#cached.get(key)?.group;
			return group !== undefined && !(group.closed.peek() instanceof Error);
		};
		const history = this.#servesHistory;
		if (!history && ![...this.#cache].some(({ group }) => !(group.closed.peek() instanceof Error))) return false;
		if (read === undefined) return true;
		// Where a release cut it off, or, once it finished, its declared end.
		const cut = this.#edge;
		const own = !this.#copy;
		switch (read.kind) {
			case "info":
				// A retained complete group keeps the track's immutable info, so a route can reattach
				// to this cache before opening a replacement copy.
				return true;
			case "fetch":
				return (
					(cut === undefined || read.key < cut) &&
					(history || (own ? holds(read.key) : this.#restores(read.key) && !this.#lapsed(read.key)))
				);
			case "subscribe": {
				const under = this.#edge !== undefined && below(read.ranges, read.placed, this.#edge);
				if (own) return under || (!handled && (history || this.#delivers(read.ranges, read.placed)));
				return under && this.#holdsRead(read.ranges, read.placed, (key) => !this.#lapsed(key));
			}
		}
	}

	// Whether this copy holds whole every group `ranges` read, or knows it was never produced: each
	// range is empty, or starts at the group it was `placed` at, as a lite-07 Position names it, and
	// ends, read up to the declared end. An unplaced time start may lie inside a group the copy no
	// longer holds, which the skips past that group's start cannot rule out. Walks only the groups
	// held and the runs given up, so a wide range costs no more than the cache holds. A new read counts
	// only the groups still `fresh`. Mirrors the Rust `TrackState::holds_read`.
	#holdsRead(
		ranges: readonly Range[],
		placed: ReadonlyMap<number, bigint> | undefined,
		fresh: (key: bigint) => boolean = () => true,
	): boolean {
		const declared = this.#state.end.peek();
		const last = declared ? finalKey(declared.at) : undefined;
		return ranges.every((range, index) => {
			if (typeof range.start === "bigint" && range.end !== undefined && range.end < range.start) return true;
			const start = placed?.get(index);
			if (typeof range.start !== "bigint" || start === undefined || range.end === undefined) return false;
			const end = last === undefined ? range.end : min(range.end, last - 1n);
			for (let at = start; at <= end; ) {
				// A group held whole spans every time up to its end, where the next begins.
				if (this.#restores(at) && fresh(at)) {
					at = pastSpan(this, at);
					continue;
				}
				const gone = this.#state.drops.goneAt(at);
				if (!gone) return false;
				at = gone.end;
			}
			return true;
		});
	}

	// Whether `ranges` reach a group this copy holds: one starting at or past where a range starts, up
	// to its end, or any for a range from the oldest group or the live edge. A time start not yet
	// `placed` also reaches the group held just below it whose finished span reaches past it, the group
	// containing that time; a placed start reads from its own group. Mirrors the Rust
	// `TrackState::delivers`.
	#delivers(ranges: readonly Range[], placed: ReadonlyMap<number, bigint> | undefined): boolean {
		return ranges.some((range, index) => {
			const at = placed?.get(index);
			const from = at ?? (typeof range.start === "bigint" ? range.start : 0n);
			if (range.end !== undefined && range.end < from) return false;
			// A group finished whole spans every time up to its end, where the next begins.
			if (at === undefined && wholeAround(this, from)) return true;
			for (const [key, { group }] of this.#cached) {
				if (key < from || (range.end !== undefined && key > range.end)) continue;
				if (!(group.closed.peek() instanceof Error)) return true;
			}
			return false;
		});
	}

	// How `sink`'s read ends once the track closed `error`, or cleanly: cleanly if it reads only below
	// where the track was cut and is owed nothing there. Its own publisher's track owes nothing it
	// lacks, while a relay's copy is owed every group it lacks whole. Mirrors the Rust
	// `TrackState::read_end`.
	#readEnd(sink: TrackState, error: Error | undefined): Error | undefined {
		if (!error) return undefined;
		const read = sink.update.peek();
		const ranges = read?.ranges ?? [];
		return below(ranges, read?.placed, this.#edge ?? 0n) && (!this.#copy || this.#holdsRead(ranges, read?.placed))
			? undefined
			: error;
	}

	// The lowest key in #cut still unresolved: no copy of it since restored every frame the track
	// promised (#restores), and it was not given up for good. Each step passes a cached group or a
	// hole's run. Mirrors the Rust `TrackState::cut_from`.
	#cutFrom(): bigint | undefined {
		if (!this.#cut) return undefined;
		let key = this.#cut.start;
		while (key < this.#cut.end) {
			const hole = holeEnd(this.#state.drops, key, true);
			if (hole !== undefined) key = hole;
			else if (this.#restores(key)) key += 1n;
			else return key;
		}
		return undefined;
	}

	// Whether the cached copy of group `key` finished holding every frame the track promised of it:
	// from frame 0, none shed since, through the group's end or, written, through the declared end
	// inside it. Mirrors the Rust `TrackState::restores`.
	#restores(key: bigint): boolean {
		const group = this.#cached.get(key)?.group;
		if (!group || group.closed.peek() !== null || hooks.groupHeadless(group)) return false;
		const at = this.#state.end.peek()?.at;
		return at === undefined || at.group !== key || hooks.groupFrameCount(group) >= at.frame;
	}

	// #cut with both ends trimmed past the keys resolved now. A later group can be restored before the
	// first, letting the readers that start there drain. Jumps whole runs of final drops and skips,
	// however far apart the keys are. Mirrors the Rust `TrackState::unresolved_cut`.
	#unresolvedCut(): Run | undefined {
		const start = this.#cutFrom();
		if (start === undefined || !this.#cut) return undefined;
		let end = this.#cut.end;
		while (end > start + 1n) {
			const gone = this.#state.drops.goneAt(end - 1n);
			if (gone) end = gone.start;
			else if (this.#restores(end - 1n)) end -= 1n;
			else break;
		}
		return { start, end };
	}

	// Retire the resolved keys before the cache or the drops forget what resolved them. Mirrors the Rust
	// `TrackState::retire_cut`.
	#retireCut(): void {
		this.#cut = this.#unresolvedCut();
	}

	// The keys of the cached groups below `final` still holding the end open: unfinished, but for one given
	// up for good, whatever copy of it failed, and a failed fill answer, since the feed never promised it.
	// Mirrors the Rust `TrackState::unsettled_below`.
	*#unsettledBelow(final: bigint): Generator<bigint> {
		for (const { group, fetched } of this.#cache) {
			if (group.start >= final || holeEnd(this.#state.drops, group.start, true) !== undefined) continue;
			const closed = group.closed.peek();
			if (closed !== null && !(fetched && closed instanceof Error)) yield group.start;
		}
	}

	// Where the settled part of a received copy starts, past the last group still holding the end open:
	// the wire accounted for every arrival, including the groups since evicted. As in #settled, counts both
	// the reclaimed cuts and the groups still open here. Mirrors the Rust `TrackState::drained_from`.
	#drainedFrom(): bigint | undefined {
		const end = this.#state.end.peek();
		if (end?.tail !== "settled") return undefined;
		const final = finalKey(end.at);
		let from = this.#unresolvedCut()?.end;
		for (const key of this.#unsettledBelow(final)) from = max(from ?? 0n, key + 1n);
		return from !== undefined && from < final ? from : undefined;
	}

	// Whether the declared end was reached, the pending tail owes nothing below it, and every
	// cached group below it finished, so the track already holds everything it promised. An
	// abort over a group the tail still owed cut it off, so readers get the error rather than
	// a clean end without it. Mirrors the Rust `is_settled`.
	#settled(): boolean {
		const end = this.#state.end.peek();
		if (end === undefined) return false;
		const final = finalKey(end.at);
		const cut = this.#cutFrom();
		if (cut !== undefined && cut < final) return false;
		if (!reaches(this.#received, this.#state.drops, end) || this.#owes(final)) return false;
		return this.#unsettledBelow(final).next().done === true;
	}

	/**
	 * Append a group holding one frame at its timestamp, which is where the group starts, as
	 * {@link appendGroup} does: on a scale-less track, {@link Timestamp.unscaled} at the group's
	 * key. A timestamp at or before a group this track holds, or that doesn't match the track,
	 * throws {@link TimestampMismatch} before any group exists. The group closes after its
	 * frame, since nothing says where it ends. Mirrors the Rust `write_frame`.
	 * @deprecated Use {@link appendGroup} and finish the group with {@link Group.Producer.finishAt}.
	 */
	writeFrame(frame: Frame) {
		this.appendGroup(frame).finish();
	}
}

// Write a group's first frame with `write`, aborting the group if it is refused so no reader
// waits on a group that will never get it.
function opened<T>(group: GroupProducer, write: () => T): T {
	try {
		return write();
	} catch (err) {
		hooks.abortGroup(group, err instanceof Error ? err : new Error(String(err)));
		throw err;
	}
}

// Why a reader gives up a group: past its own budget, which a wider one may overturn, or past
// the track's max age, the publisher's, which none does. Mirrors the Rust `Stale`.
type Stale = "budget" | "maxAge";

// One read pass's view of the budget and the live edge; see Subscriber.#drift.
type Drift = {
	// How long each group stays worth delivering, clamped to the track's max age.
	budget: Budget;
	// The reader's own budget, which it names when it gives up a group.
	named: Budget;
	// The track's max age in milliseconds, which no widening passes: a verdict at it is final.
	bound?: number;
	// The live edge: its group, and the newest time it presents, in milliseconds. A scale-less
	// track has none: its bare starts are no time, so it ages by arrival alone.
	//
	// `reported` is one only named by the upstream, which may not have landed. It is known to start at its
	// key and no more, so it only ever proves the groups below it stale. Mirrors the Rust `EdgeFrom`.
	presentation?: { key: bigint; at: number; reported?: true };
	// The key of the newest group held that presents a frame, whatever was reported past it.
	held?: bigint;
	// The reader's exclusive cap. Every group the track holds below it counts, whatever the reader's
	// ranges cover; one past it is one the reader has yet to see. The max age judges past it too;
	// see `Subscriber.#maxAgePast`. Mirrors the Rust `Servable`.
	end?: bigint;
	// The whole track's drift, resolved on the first candidate that needs it, so one walk answers
	// a whole read, as the Rust `WholeEdge` does.
	whole?: Drift;
};

// The budget `drift` names for group `key`, given up for `stale`: one past the track's max age
// names at least that bound, so the verdict settles every reader, however wide. Mirrors the Rust
// `Drift::named_for`.
function namedFor(drift: Drift, key: bigint, stale: Stale): number {
	const named = drift.named.at(key);
	return stale === "maxAge" && drift.bound !== undefined ? Math.max(named, drift.bound) : named;
}

// Where a reader's fill floor walked (see `Subscriber.#pastBudget`): each step a key every key below
// which, down to the floor it walked from and not handed out, media time put past the widest budget,
// with the furthest reach it judged there and how many pieces it walked since the step below. The
// steps hold only under the terms they were walked under.
type Passed = {
	producer: Producer;
	// The floor it last walked from, which never falls under the steps it keeps.
	floor: bigint;
	coverage: Coverage;
	end?: bigint;
	removals: number;
	steps: { key: bigint; reach: number; pieces: number }[];
};

// The budget of a reader that never gives a group up itself.
const UNLIMITED = Budget.uniform(NO_MAX_DELAY);

// What a handed-out group is judged by: its reader's own budget and cap, the track's max age alone as
// a fetch, or a logical reader's budget and cap for a group moved onto this copy.
type JudgedBy = "own" | "fetched" | Within;

// Whether the live edge of `drift` presents a full `budget` past where group `key` could still reach.
function overtaken(key: bigint, drift: Drift, media: { reach?: number; budget: number }): boolean {
	const edge = drift.presentation;
	return edge !== undefined && media.reach !== undefined && edge.key > key && edge.at - media.reach >= media.budget;
}

// One look at every wait on a handed-out group, `turn` after the last: the drift they share, when it
// is, in nanoseconds, and the keys that moved since that last look (see `TrackState.moves`).
type Pass = { drift: Drift; moved: readonly Run[]; at: number; turn: number };

// What a verdict that a group is fresh rests on, as of pass `turn`: the terms of its drift, the
// furthest group that bounds it, undefined while none does, the wall deadline, in nanoseconds, and
// its reach and budget, against the whole track too where the max age judges it there.
type Standing = {
	turn: number;
	drift: Drift;
	info?: Info;
	next?: bigint;
	wall: number;
	own: { reach?: number; budget: number };
	whole?: { reach?: number; budget: number };
};

function nanosAt(at: Instant): number {
	return at.since(Instant.ZERO).asNanos();
}

// An ordered read's state, mirroring the Rust `Ordered`: a group read and held back because a gap
// below it goes first, the gaps found and not returned yet (sorted and disjoint), and one past
// the highest key returned, as a group or the end of a gap.
type Items = { held?: GroupConsumer; gaps: Queue<DropRun>; at: bigint };

// A group that landed after an ordered read passed its key: superseded, under no budget of its own.
function late(): Hole {
	return { reason: "old" };
}

// A group missing its head that no fill could serve.
function headless(): Hole {
	return dropHole();
}

// The successor a handed-out group was last judged by, so the group stays judgeable once the
// cache evicts both. Each reader keeps its own, so the memory is bounded by the groups held.
type Superseded = { successor?: Successor };

// What lies above a key and bounds it, found by a walk over keys lowest first: each group a search
// found above one key serves every later key below it. Mirrors the Rust `Walk`.
type Walk = {
	arrival(key: bigint): GroupConsumer | undefined;
	departed(key: bigint, held: bigint | undefined): Departed | undefined;
};

// How a key is judged within a walk: `own` counts its own end, which a key the track does not hold
// lacks.
type Walked = { own: boolean; walk: Walk };

// A successor, when it arrived, and its copy's fate (see `hooks.groupFate`). Not the consumer:
// a handed-out successor's own record would retain the next one, chaining every later group to
// the oldest held.
type Successor = { key: bigint; arrived: Instant; fate: () => Error | undefined };

/**
 * What a lite publisher told its wire about a reader's keys, kept in the reader's own
 * record so the cursor's drops and the publisher's groups consult one map. Mirrors the
 * publisher half of the Rust `record::Record`.
 *
 * @internal
 */
export interface WireRecord {
	/** Whether the wire was told of `key`: served, or given up. */
	told(key: bigint): boolean;
	/** The parts of `[start, end)` the wire was told nothing of. */
	untold(start: bigint, end: bigint): Run[];
	/** The first run of `[start, end)` the wire was told nothing of, found by a seek. */
	firstUntold(start: bigint, end: bigint): Run | undefined;
	/** Record that the wire was told of `[start, end)`. */
	tell(start: bigint, end: bigint): void;
	/** Forget what was recorded of `[start, end)` without going out on the wire. */
	untell(start: bigint, end: bigint): void;
}

/**
 * A track its producer finished: its end is declared unless it closed first, and it can still
 * take an older group below that end through {@link Finished.requests}, be read, or be closed,
 * but not append. {@link Producer.finish} returns it,
 * mirroring the Rust `track::Finished`; the producer itself still refuses a group at or past the
 * end.
 *
 * @public
 */
export interface Finished {
	/** The track name. */
	readonly name: string;
	/** Settles once the track's outcome is final; see {@link Producer.closed}. */
	readonly closed: GetPromise<Error | null>;
	/** The track's info, once accepted. */
	info(): Promise<Info>;
	/**
	 * Serve the groups readers miss below the end, or create an older one that arrived late with
	 * {@link Requests.createGroup}; see {@link Producer.requests}.
	 */
	requests(): Requests;
	/** Subscribe to this in-process track; see {@link Producer.subscribe}. */
	subscribe(options?: Subscription): Subscriber;
	/** Release the track; see {@link Producer.close}. */
	close(): void;
}

/**
 * The read side of a live track subscription, mirroring the Rust `Subscriber`.
 *
 * Obtained from `Broadcast.Consumer.subscribe` / `Track.Consumer.subscribe`, or from
 * {@link Producer.subscribe} for an in-process track. Reads the groups a
 * {@link Producer} on the same underlying state writes.
 */
export class Subscriber {
	/** The track name. */
	readonly name: string;

	#state: TrackState;
	// Reads its routes' copies instead of `#state`'s buffer: the counterpart of the Rust
	// `Inner::Resume`. `#state` then only carries the reader's own preferences, info, and close.
	#resume?: ResumeSource;
	// Every group key this reader handed out, so a re-created group or one a second route
	// delivers is handed out once.
	#delivered = new Delivered();
	// Exact stale exceptions survive a delivery fold or an eviction. Only a
	// widening reopens them. A containing front keeps its own exceptions.
	#skipped = new Runs<Run & { budget: number }>((a, b) => a.budget === b.budget);
	// The most runs #skipped keeps. Only a test lowers it.
	#maxSkips = MAX_RUNS;
	#onSkip?: (key: bigint, budget: number) => void;
	// At most the narrowest budget in #skipped, so a read whose widest budget did not pass it skips the scan.
	#narrowest = Number.POSITIVE_INFINITY;
	// The budget #reoffer last judged #skipped under, so a read under an equal one skips the scan.
	#reofferedUnder: Budget | undefined;
	// This reader closed itself, so lowering its floor offers nothing: a producer's clean close
	// alone leaves the cache readable, but the reader leaving must stay terminal. Leaving also
	// settles the shared `#state.closed`, so a guard for either close reads that alone.
	#left = false;
	// What {@link largest} last reported, and whether it ended: moving the bounds afterwards
	// does not bring it back.
	#largestSeen?: Position;
	#largestDone = false;
	#nextKey = 0n;
	// A wire publisher's reader parks past the end of a bounded window rather than end there:
	// its peer would read the end of the stream as the track's. Set through `hooks.parked`.
	#parks = false;
	// A session serving its peer, whose budget sheds the groups its peer fell behind on however ready
	// they are. Set through `hooks.serves`. Mirrors the Rust `Subscription::session`.
	#session = false;
	// Where this reader's live joins started, once known. A group from there with something to read is
	// never given up for the budget, which bounds only what the reader waits for; one below was already
	// behind the join. Mirrors the Rust `Filter::joined`.
	#joined?: bigint;
	// The newest group held when this reader subscribed to an ended copy whose final group, the live edge,
	// its upstream has yet to name: any above landed since. Mirrors the Rust `Joined::Tail`.
	#tail?: bigint;
	// Whether the ranges still to place were asked for before the upstream said where the live edge is, so
	// its answer is where their joins start. Mirrors the Rust `Filter::awaits_answer`.
	#awaitsAnswer = false;
	// Whether this reader's live join waited on a bounded pre-lite-07 feed, so its pending window
	// settles at the widened feed's edge rather than the first group it saw.
	#awaitedBounded = false;
	// Whether this reader has no live join, so its next one starts at the edge known then.
	#unjoined = false;
	// The live edge where this reader's joins start, if one was known: as it subscribed, or as an update
	// first asks for a join.
	#edge?: bigint;
	// A replaced copy may have no successor of its own to judge the last group by.
	#superseded?: (key: bigint) => boolean;
	// The local bounds {@link withRange} set.
	#local: { start: bigint; end?: bigint } = { start: 0n };
	// This reader's own ranges resolved to the groups it reads, whatever another subscriber
	// widens the aggregate to. Assigned in the constructor.
	#window!: Window;
	// Bumped whenever the window moves, so the drop scan knows to look again.
	#revision = 0;
	// The hull of what this reader reads now: its local bounds narrowed to the window's floor
	// and end. A group inside it is read only if the window contains it too. `cap` is the local end
	// alone, below which every group counts toward drift, whatever the ranges read.
	#cursor = new Signal<ReadCursor>({ start: 0n });
	// Whether this reads one group for a FETCH, which has no budget of its own: the publisher's
	// maxAge alone bounds it.
	#fetch?: "fetch" | "recovery";
	// Whether a lite-07 publisher reads only named groups for its peer, a fetch, undefined until it
	// says: see `hooks.fetches`.
	#wireFetch?: boolean;
	// The first frame a wire publisher serves of each group, which it reads whole from there. Set
	// through `hooks.wholeGroups`.
	#whole?: (key: bigint) => number | undefined;
	// Which cursor owns this subscription. Both cursors draw from one buffer, so the
	// first group read commits the track to arrival order and {@link ordered} commits
	// it to sequence order; whichever wins is the only one allowed from here on.
	#mode?: "arrival" | "ordered";
	// What this cursor reports as drops: keys given up and not reported yet,
	// the track's drops last folded in, and every key already reported. Drops are
	// persistent track state, so they are tracked here rather than removed for everyone.
	#pending = new Queue<DropRun>();
	// Whether this cursor reports drops at all, set by its first look for one.
	#reports = false;
	#dropsSeen?: {
		// The track's drops revision folded in: later changes fold in alone.
		drops: number;
		refused: readonly DropRun[];
		refusalFeed?: Producer;
		refusalEnd?: End;
		refusalStart?: number;
		start: bigint;
		end?: bigint;
		revision: number;
		budget: Budget;
		coverage?: Coverage;
	};
	// Whether a publisher polled a resumed reader's drops: only then does it report what it
	// hands out. A debt fold raising #floor is no sign of it. Mirrors the Rust `Logical::dropping`.
	#resumeDropping = false;
	#reported = new Runs<Run & { maxAge?: number }>((a, b) => a.maxAge === b.maxAge);
	// Conservative hint that `#reported` may hold a withdrawable stale report, letting hot reads
	// skip scanning `#reported` when none exists.
	#hasStaleReport = false;
	// Last `(budget, withdrawable, rev)` tuple rejudged for `#resume`, so steady-state polls skip
	// rescanning drops and reports in O(1).
	#rejudged?: { budget: Budget; withdrawable: boolean; rev: number };
	// Everything below was settled for good and folded out of #reported: handed out, told, or
	// passed, so nothing there is reported again. Mirrors the Rust `Record::floor`, which folds
	// under pool pressure; a key-order read folds at where it is instead (see #fold).
	#floor = 0n;
	// A wire publisher reads #reported as what its wire was told, so it never folds.
	#wired = false;
	// What an ordered read owes before its next group; unset before its first read. See #tryItem.
	#items?: Items;
	// Opt-in skip-run cursor for {@link Ordered.nextSkip}; unset until first polled.
	#skipCursor?: PlainSkipCursor | ResumeSkipCursor;
	// The group the frame-level helpers are currently draining, acquired through the
	// key cursor so frame reads and {@link Ordered.nextGroup} share one floor.
	#frameGroup?: GroupConsumer;
	// The earliest wall deadline a held read armed, and its timer, which bumps `revision`
	// when it comes due. See #wakeAt. Kept apart from the subscriber so a pending timer
	// retains only this, never the subscriber or its track state, once no read waits.
	#wall: { revision: Signal<number>; at: number; timer?: AbortController } = {
		revision: new Signal(0),
		at: Number.POSITIVE_INFINITY,
	};
	// Judges the groups handed out of here while something waits on one going stale; see #expirationsBy.
	#expirations = new Map<JudgedBy, Expirations<Pass>>();
	// When each group the timeline held at close arrived, failed ones left out. A group handed
	// out earlier can outlive this subscriber, as one a resumed reader still writes from a copy
	// it let go of, and its budget still runs from its successor's arrival.
	#arrivals?: { start: bigint; arrived: Instant }[];
	// The misses this reader asked a fill for, each judged once, and asked again however often
	// the answer is evicted before this reader takes it: a key a reader is owed is never lost
	// to the cache. Mirrors the Rust `Misses`.
	#asked: Run[] = [];
	// Fill-owed runs this reader gave up once its budget convicted them: never wanted again, so
	// the fills withdraw them and their handlers hear, as the Rust `Misses` gives up a stale run.
	#givenUp: Run[] = [];
	// Stale fill give-ups with the budget that judged them, so a wider budget reopens them
	// unless already settled. Mirrors the Rust `Misses::stale`.
	#staleGivenUp = new Runs<Run & { budget: number }>((a, b) => a.budget === b.budget);
	// The track's drops that settled a hole this reader judged, taken as its own verdicts, stale ones
	// under the budget the upstream judged them by: the track forgets its drop set under pool pressure
	// or once it expires, which must not reopen what this reader already gave up. Only a wider budget
	// takes a stale one back, and the read passing it forgets it. Mirrors the Rust `Misses::adopt_drops`.
	#adopted: DropRun[] = [];
	// How far the fill floor walked past the hand-out floor, and the terms it walked under; see #pastBudget.
	#passed?: Passed;

	// Whether the history joining deferred may reach into the window, unbuffered: what reads the
	// buffer goes through `#buffered`, which takes it in.
	#unbuffered = false;
	// The heads this reader asked a fill for, each once: one met again with no fill bringing it
	// is given up, as the Rust `Heads` gives up a head whose fetch ended without one. Clipped to
	// what it still reads, so a widening back over one asks it afresh.
	#heads: Run[] = [];
	// The keys the fill probe has yet to judge, and the terms it last judged under: each is
	// judged once, then again only once a change reopens it (see #reopen), as the Rust `Misses`
	// keeps `judged`. A run the live feed still owes stays unjudged until the feed gives it up.
	#unjudged: Run[] = [{ start: 0n, end: UNBOUNDED }];
	// The misses a handler-less received copy's probe deferred while the feed may still deliver them,
	// judged again on the next.
	#deferred: Run[] = [];
	#judgedAt?: {
		producer: Producer;
		budget: Budget;
		coverage: Coverage;
		opened: number;
		drops: number;
		edge: bigint;
	};
	// The received stale runs that do not settle this reader, and the terms they were judged
	// under; see #unknownRuns.
	#unknown?: {
		drops: number;
		budget: Budget;
		coverage: Coverage;
		runs: DropRun[];
	};
	// The last read waited on a fill, so the staleness deadline it armed wakes the next one: a
	// fill that never answers cannot pin a reader in either order.
	#fillWait = false;
	// The kept-out keys this reader asks fills about; see #askKeptOut.
	#keptOut?: KeptOut;
	// The same for the keys a front's resumed reader owes and asks this route copy about, apart so
	// neither moves what the other asks; see `hooks.askUnproven`.
	#routedOut?: KeptOut;
	// A reset fill whose start still judges a lower group, even though this reader took its header.
	#bounding?: KeptOut;
	// Bumped whenever the fills this reader joined are rejudged, which may withdraw groups it reads
	// again by the time it looks (a narrowing undone in one turn moves no signal), so it asks anew.
	#fillMoves = new Signal(0);
	// The time starts this reader asked its fills to look up, each with the floor it asked from and
	// where it stands.
	#lookups: { time: bigint; floor: bigint; stage: Look }[] = [];
	// A time start's refusal, which every read fails with until the ranges change. Mirrors the Rust
	// `Filter::refused`.
	#refusal?: Error;
	// Whether a read parked on an ended copy's unknown final group since the ranges resolved; see
	// #parksOnAnswer. Mirrors the Rust `Filter::awaits_tail`.
	#awaitsTail = false;

	// A fetch has no budget of its own. The publisher's Max Age can still expire it.
	#expiryBudget(): Budget {
		return this.#fetch ? UNLIMITED : this.#window.budget();
	}

	// This reader's drift below its cap. A fetch judges its group against the whole track, as the Rust
	// `fetch_group` does.
	#drift(): Drift {
		return this.#driftBelow(this.#fetch ? undefined : this.#local.end);
	}

	// {@link #drift} against every group below the exclusive `end`, or every one without it.
	#driftBelow(end: bigint | undefined): Drift {
		const timeline = this.#state.timeline;
		const info = this.#state.info.peek();
		// The edge wants the newest content that exists, so it takes the newest stamped group's
		// latest frame: walk back from the cap to the first one. A scale-less track has none, so it
		// walks nothing.
		const scaleless = info !== undefined && info.timescale == null;
		const top = scaleless ? 0 : end === undefined ? timeline.length : lowerBound(timeline, end);
		const newest = this.#newest(top);
		let presentation: Drift["presentation"] = newest && { key: newest.key, at: newest.latest.asMillis() };
		// A cold copy filled oldest first holds nothing near the edge its upstream already named.
		const held = presentation?.key;
		const reported = this.#reportedEdge(end);
		if (reported && (!presentation || presentation.at < reported.at)) presentation = reported;

		const bound = info?.maxAge?.asMillis();
		const named = this.#expiryBudget();
		return {
			budget: named.clamped(bound),
			named,
			bound,
			presentation,
			held,
			end,
		};
	}

	// The newest stamped group among the first `count` held, and its latest frame's timestamp.
	#newest(count: number): { key: bigint; latest: Timestamp } | undefined {
		const timeline = this.#state.timeline;
		for (let i = count - 1; i >= 0; i--) {
			const group = timeline[i];
			if (failedGroup(group)) continue;
			const latest = hooks.groupLatest(group);
			if (latest !== undefined) return { key: group.start, latest };
		}
		return undefined;
	}

	// The largest group below `end` that a received copy's upstream reported, starting at its key,
	// undefined where keys say nothing of time or it was skipped since. Mirrors the Rust
	// `TrackState::reported_edge`.
	#reportedEdge(end: bigint | undefined): Drift["presentation"] {
		const producer = this.#state.producer;
		const key = producer && !this.#state.dropsAnchors.peek() ? reportedKey(producer) : undefined;
		if (key === undefined || (end !== undefined && key >= end)) return undefined;
		if (this.#state.drops.at(key)?.reason === "skip") return undefined;
		const at = this.#presented(key);
		return at === undefined ? undefined : { key, at, reported: true };
	}

	// {@link #drift} as a fetch judges its group, against the whole track, bounded by the track's
	// max age alone.
	#driftFetched(): Drift {
		const bound = this.#state.info.peek()?.maxAge?.asMillis();
		const named = UNLIMITED;
		return { ...this.#driftBelow(undefined), budget: named.clamped(bound), named, bound };
	}

	// Seek past empty groups. A held copy can fail or disappear from this reader's timeline.
	#successor(key: bigint, end?: bigint): Stamp | undefined {
		const producer = this.#state.producer;
		if (!producer) return undefined;
		const stamps = stampsOf(producer);
		for (let i = lowerBound(stamps, key + 1n); i < stamps.length; i++) {
			const found = stamps[i];
			const { start } = found;
			if (end !== undefined && start >= end) break;
			if (found.from === "held") {
				const group = this.#held(start);
				if (!group || failedGroup(group)) continue;
			}
			return found;
		}
		return undefined;
	}

	// The group after `key` that starts its wall clock: like {@link #successor}, but
	// counting a group before its first frame. Its header arrived, so a relay ages the group
	// before it as the origin does, even if its first frame never comes.
	#arrival(key: bigint, end?: bigint): GroupConsumer | undefined {
		return this.#after(key, end, () => true);
	}

	// The live group gone just above `key` below `end`, when the cache let it go
	// below `held`, the next one this reader holds there: still `key`'s immediate successor.
	// Mirrors the Rust `TrackState::departed_above`.
	#departedAbove(key: bigint, end: bigint | undefined, held: bigint | undefined): Departed | undefined {
		const producer = this.#state.producer;
		if (!producer) return undefined;
		const departed = departedOf(producer);
		const gone = departed[lowerBound(departed, key + 1n)];
		if (!gone || (held !== undefined && gone.start >= held) || (end !== undefined && gone.start >= end))
			return undefined;
		return gone;
	}

	// The first servable group after `key` below `end` that `counts`.
	#after(key: bigint, end: bigint | undefined, counts: (group: GroupConsumer) => boolean): GroupConsumer | undefined {
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, key + 1n); i < timeline.length; i++) {
			const successor = timeline[i];
			if (end !== undefined && successor.start >= end) break;
			if (failedGroup(successor)) continue;
			if (counts(successor)) return successor;
		}
		return undefined;
	}

	// Whether the drift budget says to give up on `group`.
	//
	// Presentation time measures a group by how far it could still reach, not by how far
	// behind it started. Being behind is survivable: priority transmits newer groups first,
	// so a backlog bursts at whatever rate is left over and closes the gap faster than the
	// live edge advances. A group is abandoned only once everything it could still present
	// falls outside the budget.
	//
	// A whole group's end or a higher frame bounds its reach. The bound is exclusive,
	// so equality exhausts the budget too.
	//
	// The wall clock judges it too: a group is also stale once its successor arrived a full
	// budget ago, so a peer whose timestamps stop advancing or an empty successor that never
	// presents cannot pin a superseded group. A scale-less track has no presentation time, so
	// only the wall clock judges it. The successor is re-read, not latched, like the reach,
	// except by a reader holding the group: it passes `held`, so
	// the wall clock outlives the successor's eviction (see {@link #supersededAt}). The newest
	// group has no successor, so neither clock ever convicts it. `wake` arms a timer for the
	// wall deadline, for a held read that waits on it.
	//
	// Judged by its successor alone, so the group need not be in this track: evicted, held
	// from another copy, or outliving this subscriber. Once closed, only the wall clock judges
	// it, from the arrivals kept at close. `walked` finds what lies above `key` along a walk, and
	// without its `own`, judges it as a key this track does not hold, so its own end bounds nothing.
	//
	// A group past the track's max age is stale too, judged against the whole track as a fetch
	// judges it wherever this reader's drift stops short of it (see {@link #maxAgePast}), unless
	// `walked` judges it along a walk.
	#staleAt(key: bigint, drift: Drift, wake = false, held?: Superseded, walked?: Walked): boolean {
		return this.#stale(key, drift, wake, held, walked) !== undefined;
	}

	// {@link #staleAt}, saying why: the max age first, whose verdict no wider budget overturns.
	// Mirrors the Rust `TrackState::stale`.
	#stale(key: bigint, drift: Drift, wake = false, held?: Superseded, walked?: Walked): Stale | undefined {
		const whole = walked ? undefined : this.#maxAgePast(drift);
		if (whole !== undefined && this.#driftedAt(key, whole, wake)) return "maxAge";
		return this.#driftedAt(key, drift, wake, held, walked) ? "budget" : undefined;
	}

	// An earlier successor landing from an outstanding fill can shorten this group's reach.
	// Only keys this reader still awaits below the newest group held can change the verdict. An edge only
	// reported holds nothing back: a group slightly past the budget beats a wait.
	#recoveryUnaccounted(group: GroupConsumer, drift: Drift): boolean {
		const { producer, asker } = this.#state;
		if (!producer || !asker || !wireFed(producer) || this.#fetch || group.end !== undefined) return false;
		const key = group.start;
		const edge = drift.held;
		if (drift.named.at(key) === NO_MAX_DELAY || edge === undefined || edge <= key + 1n) return false;
		// A header accounts for the fill before its first frame bounds the preceding group.
		// An empty group, or one recovered below what the cache evicted, supplies no bound, so look
		// through it to the next possible stamp.
		const next = this.#after(
			key,
			edge,
			(candidate) => !hooks.groupStarted(candidate) || hooks.groupMinimum(candidate) !== undefined,
		);
		const until = next?.start ?? edge;
		if (next && !hooks.groupStarted(next)) return true;
		if (until <= key + 1n) return false;
		if (
			!fillsOf(producer)
				.covered(key + 1n, until, asker)
				.next().done
		)
			return true;

		// A reset fill is given up by ordinary misses, whether still buffered or
		// already taken as a duplicate. Ask once for its start if it could put this
		// group past the budget and no stamp survived the reset.
		// As above, an empty group between the candidate and the reset bounds nothing.
		const keys = keysOf(producer);
		const missing: Run[] = [];
		let stamped: bigint | undefined;
		for (let i = keyIndex(keys, key + 1n); i < keys.length && keys[i] < until; i++) {
			const above = keys[i];
			if (!filledAt(producer, above) || cachedHolds(producer, above)) continue;
			if (stamped === undefined) {
				if (timeAnchors(producer).atKeys) return false;
				stamped = this.#successor(key, edge)?.start ?? edge;
			}
			// A later key cannot shorten the reach any further.
			if (above >= stamped) break;
			if (!overtaken(key, drift, { reach: this.#presented(above), budget: drift.budget.at(key) })) break;
			insertRun(missing, above, above + 1n);
		}
		if (!missing.length) return false;
		if (!this.#bounding) {
			this.#bounding = this.#keptOutOf();
			this.#bounding.asker.maxAge = asker.maxAge;
		}
		// Keep all the proofs in one ask so refusing one cannot hide or restart another.
		return this.#askUnproven(this.#bounding, missing).length > 0;
	}

	// The track's max age against the whole track, as {@link #driftFetched} judges it, when `drift`
	// stops short of it: its own budget only ever judges below its cap, but the max age is the
	// publisher's, and holds whatever follows the cap. Below it, the reader's budget, never wider than
	// the max age, already judges what this would. Mirrors the Rust `TrackState::aged_past`.
	#maxAgePast(drift: Drift): Drift | undefined {
		if (drift.bound === undefined || drift.end === undefined) return undefined;
		drift.whole ??= this.#driftFetched();
		return drift.whole;
	}

	// {@link #staleAt} within `drift` alone. A fill's stretches judge only this: a stretch shares
	// one successor. Mirrors the Rust `TrackState::poll_drifted_wall`.
	#driftedAt(key: bigint, drift: Drift, wake = false, held?: Superseded, walked?: Walked): boolean {
		const arrived = this.#clockedAt(key, drift, held, walked?.walk);
		// Nothing landed above, so the wall clock has yet to start. An edge the upstream only reported may
		// still convict the group by media time.
		if (arrived !== undefined) {
			// Plain arithmetic: an unenforced budget is infinite, which no duration brand holds.
			const deadline = nanosAt(arrived) + drift.budget.at(key) * 1_000_000;
			if (nanosAt(now()) >= deadline) return true;
			if (wake) this.#wakeAt(deadline);
		}
		return this.#staleByMedia(key, drift, walked);
	}

	// When group `key` was superseded within `drift`, which starts its wall clock, or undefined while
	// it was not.
	#clockedAt(key: bigint, drift: Drift, held?: Superseded, walk?: Walked["walk"]): Instant | undefined {
		if (this.#arrivals) return this.#keptSupersededAt(key, drift, held);
		const arrival = walk ? walk.arrival(key) : this.#arrival(key, drift.end);
		const gone = walk ? walk.departed(key, arrival?.start) : this.#departedAbove(key, drift.end, arrival?.start);
		return gone?.arrived ?? this.#supersededAt(arrival, drift, held);
	}

	// Whether the live edge presents a full budget past where group `key` could still reach. Unlike
	// the wall clock, which judges a key by when its successor arrived, this only grows with the key's
	// age, since timestamps never rewind: a key past it has every key below past it too. A closed
	// subscriber keeps no timeline to bound the reach with, and only a live edge above `key` convicts.
	#staleByMedia(key: bigint, drift: Drift, walked?: Walked): boolean {
		if (this.#arrivals || drift.presentation === undefined || drift.presentation.key <= key) return false;
		const reach = this.#reach(key, drift.end, walked);
		return overtaken(key, drift, { reach, budget: drift.budget.at(key) });
	}

	// Where a live join this reader placed at `placed` starts for a reader within `budget`
	// milliseconds, as its publisher reports it: past the groups held there and after that the budget
	// expired, as delivery starts at the first group it serves.
	//
	// A copy whose upstream still says where its groups are reports the placement as it is: the groups
	// owed from there may not have arrived yet. One from before lite-07 starts no lower than where its
	// upstream said its feed starts, that wire's answer for the whole subscription, unless it asked
	// under a max age, below which more may be held, or an update placed it afresh since (`vouch` keeps
	// that answer, for what the copy vouches for); a lite-07 feed may start at the latest group, below
	// which more is held. It skips a stale group only once every
	// key below it is given up for the reader, since a group still on its way there may be fresh, and
	// so does a publisher whose handlers serve the history its cache lacks. Mirrors the Rust
	// `TrackState::join_start`.
	#joinStart(placed: bigint, budget: number, vouch = false): bigint {
		if (this.#resume) return this.#resume.joinStart(placed, budget, vouch);
		const producer = this.#state.producer;
		const anchors = producer && timeAnchors(producer);
		if (!anchors || anchors.awaitsOldest) return placed;
		const whole = this.#driftBelow(undefined);
		const drift = { ...whole, budget: Budget.uniform(budget).clamped(whole.bound) };
		const received = receivedCopy(producer);
		const fills = ownPublisher(producer) && fillsOf(producer).serving;
		const feeds = received && !anchors.answersEdge;
		const feed = feeds ? (vouch ? vouchedFeed(producer) : joinFloor(producer)) : undefined;
		let from = typeof feed === "bigint" ? max(placed, feed) : placed;
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, from); i < timeline.length; i++) {
			const group = timeline[i];
			// An aborted group cannot start a join.
			if (failedGroup(group)) continue;
			if ((received || fills) && !this.#state.drops.givenUp(from, group.start, budget)) break;
			if (!this.#stale(group.start, drift)) return group.start;
			from = group.start + 1n;
		}
		return from;
	}

	// The keys from a live join's `start` up to its range's exclusive `end` that its publisher's handlers could serve, but that are
	// past both `max`, the join's own max age, and this reader's budget: no fill is asked for them
	// (see #pastBudget), so nothing else names them old.
	#unasked(start: bigint, end: bigint | undefined, max: number): (Run & Hole)[] {
		const producer = this.#state.producer;
		if (this.#resume || !producer || !ownPublisher(producer) || !fillsOf(producer).serving) return [];
		const drift = this.#drift();
		const runs: (Run & Hole)[] = [];
		const timeline = this.#state.timeline;
		let from = start;
		for (let i = lowerBound(timeline, start); i < timeline.length; i++) {
			if (end !== undefined && from >= end) break;
			const group = timeline[i];
			if (from < group.start) {
				const to = end === undefined ? group.start : min(end, group.start);
				for (const run of this.#splitRun(from, to, drift)) {
					const budget = Budget.uniform(Math.max(max, drift.budget.at(run.end - 1n))).clamped(drift.bound);
					if (!this.#driftedAt(run.end - 1n, { ...drift, budget })) return runs;
					runs.push({ ...run, ...staleHole(budget.widest()) });
				}
			}
			from = group.end === undefined || group.end <= group.start ? group.start + 1n : group.end;
		}
		return runs;
	}

	// The first group held from `placed` up that `budget` milliseconds leave fresh, past every one
	// stale: where a join reading only what this copy holds now starts. Unlike `#joinStart`, a key
	// this copy has not accounted for does not stop it, since a group arriving there later is not yet
	// owed. Mirrors the Rust `TrackState::fresh_start`.
	// A copy whose upstream still says where its groups are keeps the placement, as `#joinStart` does.
	// `cap` is the reader's exclusive end, the edge its drift is judged against.
	#freshStart(placed: bigint, budget: number, cap: bigint | undefined): bigint {
		if (this.#resume) return this.#resume.freshStart(placed, budget, cap);
		const producer = this.#state.producer;
		if (producer === undefined || timeAnchors(producer).awaitsOldest) return placed;
		const whole = this.#driftBelow(cap);
		const drift = { ...whole, budget: Budget.uniform(budget).clamped(whole.bound) };
		let from = placed;
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, from); i < timeline.length; i++) {
			const group = timeline[i];
			if (cap !== undefined && group.start >= cap) break;
			// An aborted group cannot start a join.
			if (failedGroup(group)) continue;
			if (!this.#stale(group.start, drift)) return group.start;
			from = group.start + 1n;
		}
		return from;
	}

	// The first drop of `[start, end)` this track holds that settles this reader, with why, which a
	// start lowered to it owes once untold.
	// A front's reader reads a skip it kept or its serving copy's drop, less what
	// another copy may still deliver. Looked up one at a time, so a caller walking a long history
	// holds none of it. Mirrors the Rust `Subscriber::next_settled_drop`.
	#nextSettledDrop(start: bigint, end: bigint): DropRun | undefined | "pending" {
		if (this.#resume) return this.#resume.nextSettledDrop(start, end);
		// The budget alone: the drift's live edge plays no part in whether a verdict settles.
		const asked = this.#window.budget();
		const bound = this.#state.info.peek()?.maxAge?.asMillis();
		const budget = asked.clamped(bound);
		const coverage = this.#coverage();
		for (const held of this.#state.drops.walk(start, end)) {
			const run = { ...held, start: max(held.start, start), end: min(held.end, end) };
			const [part] = settled(run, budget, coverage);
			if (part) return namedSettled(part, asked, bound);
		}
		return undefined;
	}

	// The cached group starting at `key`, failed or not.
	#held(key: bigint): GroupConsumer | undefined {
		const timeline = this.#state.timeline;
		const group = timeline[lowerBound(timeline, key)];
		return group?.start === key ? group : undefined;
	}

	// A start or a group's end, in milliseconds of presentation time, or undefined on a
	// scale-less track, whose bare numbers are no time. Mirrors the Rust `TrackState::presented`.
	#presented(value: bigint): number | undefined {
		const scale = this.#state.info.peek()?.timescale;
		return scale == null ? undefined : (Number(value) * 1000) / scale;
	}

	// A whole group's end wins. For a hole or any other group, any higher frame bounds it.
	#reach(key: bigint, end: bigint | undefined, walked?: Walked): number | undefined {
		const ended = walked?.own === false ? undefined : this.#held(key)?.end;
		if (ended !== undefined) return this.#presented(ended);
		return this.#successor(key, end)?.stamp.asMillis();
	}

	// When the wall clock starts: the cached `arrival`'s arrival, or that of the one `held`
	// recorded, unless a group landed between them since. The record outlives the successor's
	// eviction: otherwise an evicted successor restarts the clock at whichever newer group the
	// cache still holds, which a budget past the cache window never reaches. A recorded
	// successor that failed hands the clock on, as a re-read does, whether or not the cache
	// has evicted it yet.
	#supersededAt(arrival: GroupConsumer | undefined, drift: Drift, held?: Superseded): Instant | undefined {
		const arrived = arrival && hooks.groupArrived(arrival);
		if (!held) return arrived;
		const recorded = held.successor;
		if (
			recorded &&
			!failed(recorded) &&
			(drift.end === undefined || recorded.key < drift.end) &&
			(!arrival || arrival.start > recorded.key)
		) {
			return recorded.arrived;
		}
		if (!arrival || arrived === undefined) {
			held.successor = undefined;
		} else if (recorded?.key !== arrival.start || !recorded.arrived.eq(arrived) || failed(recorded)) {
			// Re-recorded only on a change, so judging the same successor again allocates nothing.
			held.successor = { key: arrival.start, arrived, fate: hooks.groupFate(arrival) };
		}
		return arrived;
	}

	// {@link #supersededAt} for a closed subscriber, with the arrivals kept at close standing in
	// for the timeline it cleared.
	#keptSupersededAt(key: bigint, drift: Drift, held?: Superseded): Instant | undefined {
		const covered = (candidate: bigint) => drift.end === undefined || candidate < drift.end;
		const arrivals = this.#arrivals ?? [];
		const next = arrivals[lowerBound(arrivals, key + 1n)];
		const kept = next && covered(next.start) ? next : undefined;
		const recorded = held?.successor;
		if (recorded && !failed(recorded) && covered(recorded.key) && (!kept || kept.start > recorded.key)) {
			return recorded.arrived;
		}
		return kept?.arrived;
	}

	// Bump {@link #wall} at `at`, unless a wakeup is already armed sooner. Each held read
	// re-arms on the bump, so one timer covers every deadline this subscriber waits on.
	#wakeAt(at: number): void {
		const wall = this.#wall;
		if (!Number.isFinite(at) || at >= wall.at) return;
		wall.timer?.abort();
		const timer = new AbortController();
		// A staleness wakeup is never a reason to hold a Node/Bun process open.
		void sleepUntil(Instant.ZERO.saturatingAdd(Duration.nanos(at)), { signal: timer.signal, ref: false }).then(
			() => {
				if (timer.signal.aborted) return;
				wall.timer = undefined;
				wall.at = Number.POSITIVE_INFINITY;
				wall.revision.update((revision) => revision + 1);
			},
			() => {},
		);
		wall.timer = timer;
		wall.at = at;
	}

	// Give `group` what it boards once its copy sheds the frame it reads next: the producer's
	// flights, asked at this reader's priority, or else a new group where the track opts into it.
	#fly(group: GroupConsumer): void {
		const producer = this.#state.producer;
		if (!producer) return;
		const priority = () => this.#state.update.policy().priority;
		hooks.flyGroup(
			group,
			flightsOf(producer, group.start, priority, () => {
				if (this.#state.latest === group.start) hooks.askProducer(producer, "shed");
			}),
		);
	}

	#guard(group: GroupConsumer): GroupConsumer {
		// Handed out, it is read, whatever this reader judged it while buffered. Taking it is the
		// cache access buffering it is not, as in Rust: it restarts the group's idle window.
		hooks.groupReads(group, true);
		hooks.refreshGroup(group);
		hooks.expireGroup(group, this.#expiry("own", group.start));
		return group;
	}

	// Whether group `key` aged past `budget` milliseconds, held to the track's max age, as `drift`
	// judges it otherwise. Mirrors the Rust `GroupExpiry::aged`.
	#agedPast(key: bigint, drift: Drift, budget: number, held: Superseded): boolean {
		return this.#staleAt(key, { ...drift, budget: Budget.uniform(budget).clamped(drift.bound) }, true, held);
	}

	// How this reader expires group `key`, judged within `by`.
	#expiry(by: JudgedBy, key: bigint): Expiry {
		const held: Superseded = {};
		const expired = () => this.#staleAt(key, this.#driftBy(by), true, held);
		let fresh: Standing | undefined;
		return {
			expired,
			// Only the subscription's budget is named, even when the publisher's limit
			// decided when to expire the group.
			budget: () => this.#budgetBy(by).at(key),
			aged: (budget) => this.#agedPast(key, this.#driftBy(by), budget, held),
			changed: this.#expiryChanged(by),
			stale: this.#expirationsBy(by).stale(expired, (pass) => {
				if (fresh?.turn === pass.turn - 1 && this.#staysFresh(key, fresh, pass)) {
					fresh.turn = pass.turn;
					return false;
				}
				if (this.#staleAt(key, pass.drift, true, held)) return true;
				fresh = this.#freshUntil(key, pass, held);
				return false;
			}),
		};
	}

	#driftBy(by: JudgedBy): Drift {
		if (by === "own") return this.#drift();
		if (by === "fetched") return this.#driftFetched();
		// Judged under the logical reader's budget, as the Rust `Recover::poll_budget` gives it.
		const own = this.#driftBelow(by.end());
		const named = by.budget();
		return { ...own, budget: named.clamped(own.bound), named };
	}

	#budgetBy(by: JudgedBy): Budget {
		if (by === "own") return this.#expiryBudget();
		return by === "fetched" ? UNLIMITED : by.budget();
	}

	// What can change a drift verdict judged within `by`.
	#expiryChanged(by: JudgedBy): Getter<unknown>[] {
		return [
			this.#state.groups,
			this.#state.timelineChanged,
			this.#wall.revision,
			this.#state.update.revision,
			this.#state.info,
			this.#cursor,
			this.#state.closed,
			...(typeof by === "object" ? by.changed : []),
		];
	}

	// Every wait on a group judged within `by`, so an arrival resolves its drift once for them all.
	#expirationsBy(by: JudgedBy): Expirations<Pass> {
		const known = this.#expirations.get(by);
		if (known) return known;
		const moved: Run[] = [];
		let turn = 0;
		const expirations = new Expirations<Pass>(
			(judge) => {
				// Nothing recorded what moved while nobody waited, so no verdict from before stands.
				moved.length = 0;
				turn++;
				this.#state.moves.add(moved);
				return [
					() => this.#state.moves.delete(moved),
					...this.#expiryChanged(by).map((changed) => changed.subscribe(judge)),
				];
			},
			() => ({ drift: this.#driftBy(by), moved: moved.splice(0), at: nanosAt(now()), turn: ++turn }),
		);
		this.#expirations.set(by, expirations);
		return expirations;
	}

	// How long the verdict `pass` just reached on group `key`, still fresh, stands without judging it
	// again. Undefined when it may change without a move that says so.
	#freshUntil(key: bigint, pass: Pass, held: Superseded): Standing | undefined {
		const { drift } = pass;
		const info = this.#state.info.peek();
		// Its reach is its own end, or no media time at all, whatever its successor's frames say.
		const bounded = this.#held(key)?.end !== undefined || (info !== undefined && info.timescale == null);
		const media = (judged: Drift) => ({
			reach: this.#reach(key, judged.end),
			budget: judged.budget.at(key),
		});
		const whole = this.#maxAgePast(drift);
		let next: bigint | undefined = key;
		let wall = Number.POSITIVE_INFINITY;
		for (const judged of whole ? [drift, whole] : [drift]) {
			const arrival = this.#arrival(key, judged.end);
			const stamped = bounded ? arrival : this.#successor(key, judged.end);
			next = next !== undefined && arrival && stamped ? max(next, max(arrival.start, stamped.start)) : undefined;
			const arrived = this.#clockedAt(key, judged, judged === drift ? held : undefined);
			if (arrived) wall = Math.min(wall, nanosAt(arrived) + judged.budget.at(key) * 1_000_000);
		}
		// A failed group between them succeeds it again once its reader's recovery takes the failure
		// back, which moves nothing here.
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, key + 1n); i < timeline.length; i++) {
			if (next !== undefined && timeline[i].start > next) break;
			if (failedGroup(timeline[i])) return undefined;
		}
		return { turn: pass.turn, drift, info, next, wall, own: media(drift), whole: whole && media(whole) };
	}

	// Whether nothing since the pass that found group `key` `fresh` can have given it up, so `pass`
	// need not judge it: the terms are the same, no group landed, went, started, or ended from it
	// through its successor, and neither clock ran out. A move only says to judge again.
	#staysFresh(key: bigint, fresh: Standing, pass: Pass): boolean {
		const { drift } = pass;
		const was = fresh.drift;
		if (fresh.info !== this.#state.info.peek()) return false;
		// A window keeps one budget until its ranges, or where they are placed, move. A logical reader's is
		// made afresh each time, so the few groups moved onto this copy are judged on every pass.
		if (was.named !== drift.named || was.bound !== drift.bound) return false;
		if (was.end !== drift.end) return false;
		const { next } = fresh;
		if (pass.moved.some((run) => run.end > key && (next === undefined || run.start <= next))) return false;
		if (pass.at >= fresh.wall || overtaken(key, drift, fresh.own)) return false;
		if (fresh.whole) {
			drift.whole ??= this.#driftFetched();
			if (overtaken(key, drift.whole, fresh.whole)) return false;
		}
		this.#wakeAt(fresh.wall);
		return true;
	}

	// Record `key` as handed out. An ordered read never goes back, and any reader stops
	// expecting what is past its budget, so only the gaps within it cost memory.
	#handOut(key: bigint, ordered: boolean): void {
		const floor = this.#delivered.runEnd(0n) ?? 0n;
		if (ordered) this.#delivered.passBelow(key);
		this.#delivered.add(key);
		if (this.#skipped.size) {
			this.#skipped.set(ordered ? 0n : key, key + 1n);
			this.#boundSkips();
		}
		// Another copy of it buffered here is never handed out.
		this.#judge(key, key + 1n);
		const passed = this.#resume
			? this.#resume.forgetPastBudget(this.#delivered)
			: this.#forgetPastBudget(this.#delivered);
		if (!ordered) this.#giveUpPassed(passed);
		for (const run of this.#delivered.takeOutdated()) this.#skipRun(run);
		// What it hands out, and forgets below it, it no longer wants from a fill: tell the fills
		// owing it there, so their handlers stop serving it.
		const forgot = this.#delivered.runEnd(0n) ?? 0n;
		if (forgot > floor) this.#stoppedReading(floor, forgot);
		if (key >= forgot) this.#stoppedReading(key, key + 1n);
		if (ordered) this.#fold(forgot);
	}

	// This reader stopped reading `[start, end)` for good: clip what it asked there, and judge
	// again only the fills owing it there, so a hand-out costs what it touches, not every fill.
	#stoppedReading(start: bigint, end: bigint): void {
		const asker = this.#state.asker;
		const producer = this.#state.producer;
		if (!asker || !producer) return;
		this.#reclip(this.#givenUp, start, end, (run) => this.#reads(run.start, run.end));
		if (this.#staleGivenUp.size) this.#staleGivenUp.set(start, end);
		this.#reclip(this.#heads, start, end, (run) => this.#reads(run.start, run.end));
		this.#reclip(this.#asked, start, end, (run) => this.#wants(run.start, run.end));
		this.#retireRefused(start, end);
		fillsOf(producer).moved(asker, start, end);
		this.#fillMoves.update((moves) => moves + 1);
	}

	// Replace the `runs` overlapping `[start, end)` with what `keep` leaves of them.
	#reclip(runs: Run[], start: bigint, end: bigint, keep: (run: Run) => Run[]): void {
		const from = runsFrom(runs, start);
		let to = from;
		while (to < runs.length && runs[to].start < end) to++;
		if (from < to) runs.splice(from, to - from, ...runs.slice(from, to).flatMap(keep));
	}

	// What this reader wants from the fills it joined may have narrowed: rejudge them, so their
	// handlers hear it.
	#fillsMoved(given?: readonly Run[]): void {
		const producer = this.#state.producer;
		if (!this.#state.asker || !producer) return;
		const fills = fillsOf(producer);
		// Runs given up are never wanted again, unless an update retries them, which asks afresh:
		// only the fills owing them are judged again.
		if (given) {
			for (const run of given) fills.moved(this.#state.asker, run.start, run.end);
		} else {
			// At once, before the fills withdraw what it no longer reads: a widening back asks those
			// groups afresh.
			this.#clipAsked();
			fills.moved(this.#state.asker);
		}
		this.#fillMoves.update((moves) => moves + 1);
	}

	// Keep what this reader asked within what it still reads, as the Rust `Misses` clips what it
	// judged to the window: a group outside the window is never asked again, so these stay within the live span. A window moving back over a
	// clipped group asks it once more, as in Rust.
	#clipAsked(): void {
		if (this.#givenUp.length > 0) this.#givenUp = this.#givenUp.flatMap((run) => this.#reads(run.start, run.end));
		if (this.#staleGivenUp.size > 0) {
			const kept: Run[] = [];
			for (const run of this.#staleGivenUp.all) {
				for (const part of this.#reads(run.start, run.end)) insertRun(kept, part.start, part.end);
			}
			const dropped = this.#staleGivenUp.all.flatMap((run) => runGaps(kept, run.start, run.end));
			if (dropped.length > 0) this.#staleGivenUp.clear(dropped);
		}
		if (this.#heads.length > 0) this.#heads = this.#heads.flatMap((run) => this.#reads(run.start, run.end));
		if (this.#asked.length > 0) this.#asked = this.#asked.flatMap((run) => this.#wants(run.start, run.end));
		// A refusal belongs to the read that asked. Retiring a range frees its verdict too,
		// so adding it again can reach a fill handler that has since opened.
		const refused = this.#state.refused;
		const runs = refused.peek();
		if (runs.length === 0) return;
		let changed = false;
		const kept = runs.flatMap((run) => {
			const parts = this.#reads(run.start, run.end);
			if (parts.length === 1 && parts[0].start === run.start && parts[0].end === run.end) return [run];
			changed = true;
			return parts.map((part) => ({ ...run, ...part }));
		});
		if (changed) refused.set(kept);
	}

	// Raise the key cursor to `floor`: what lies below it is passed for good.
	#raiseNext(floor: bigint | undefined): void {
		if (floor === undefined || floor <= this.#nextKey) return;
		const passed = this.#nextKey;
		this.#nextKey = floor;
		if (this.#resume) this.#delivered.passBelow(floor);
		if (this.#skipped.size) this.#skipped.set(0n, floor);
		this.#judge(passed, floor);
		this.#stoppedReading(passed, floor);
	}

	// Forget the gaps in `delivered` below each group past the budget of `terms` now whose every key
	// is past it too, as its own successor judges it, whether this track holds it or not: one landing
	// there would be written off. A group skipped as stale is not forgotten, since a wider budget
	// offers it again, and neither is one still buffered unread: it may have arrived after a newer
	// one, so its own successor may be fresh. A run the upstream publisher gave up as stale, which only
	// this track's drop set knew, `delivered` keeps for its reader to skip: see
	// `Delivered.keepOutdated`. A gap no range of `terms` holds, which the budget never
	// judged, a range added later owes again (see `Delivered.foldBelow`). Mirrors the Rust
	// `Cursor::forget_past_budget` keeping what the arrivals still owe. No gap at or above `keep` is
	// forgotten either.
	//
	// Returns the runs it forgot that the ranges may miss, each as the budget the reader asked gives it
	// up, whatever the publisher's bound. Only from the group a range names on, or where none does, from
	// the lowest handed out: the wire says where such a range starts. Mirrors the Rust
	// `Delivered::keep_folded`.
	#forgetPastBudget(delivered: Delivered, terms = this.#foldTerms(), keep?: bigint): DropRun[] {
		const passed: DropRun[] = [];
		const end = delivered.end();
		const above = delivered.aboveGap();
		if (above === undefined || end === undefined) return passed;
		const from = terms.ranges?.named() ?? delivered.runEnd(0n) ?? above;
		// One edge for every gap judged, and one split for every gap forgotten.
		const own = this.#drift();
		const drift = { ...own, budget: terms.budget.clamped(own.bound) };
		// Found once a gap's group above is stale, so a hand-out that forgets nothing never scans
		// the buffered groups. Dormant skips survive the fold in their own record.
		let kept: bigint | undefined;
		let scanned = false;
		let forget: bigint | undefined;
		for (const gap of delivered.gaps(delivered.runEnd(0n) ?? 0n, end)) {
			// Judged under a budget at least as wide as any its keys or the group above get.
			let widest = 0;
			for (const [, budget] of drift.budget.runs(gap.start, gap.end + 1n)) widest = Math.max(widest, budget);
			const judged = { ...drift, budget: Budget.uniform(widest) };
			// The group above must be stale too: keys stale only by the newest group's arrival stay
			// owed, so a group landing late below it still restarts their clock for a fill to ask. Its
			// verdict bounds none of theirs, though, so each is judged by its own.
			if (!this.#driftedAt(gap.end, judged)) break;
			if (!scanned) {
				scanned = true;
				kept = this.#lowestBuffered(delivered);
				if (keep !== undefined) kept = min(kept ?? keep, keep);
			}
			const until = kept === undefined ? gap.end : min(kept, gap.end);
			if (until <= gap.start || !this.#allStale(gap.start, until, judged)) break;
			forget = until;
			// The fold judged it past its own budget as well, so the wider of the two stands.
			for (const run of this.#state.drops.overlapping(gap.start, until)) {
				if (run.maxAge === undefined) continue;
				const [start, end] = [max(run.start, gap.start), min(run.end, until)];
				delivered.keepOutdated({ start, end, budget: Math.max(run.maxAge, widest) });
			}
			const missed = terms.ranges?.missable(max(gap.start, from), until) ?? [];
			if (missed.length > 0) {
				let asked = 0;
				for (const [, budget] of terms.budget.runs(gap.start, until)) asked = Math.max(asked, budget);
				for (const run of missed) passed.push({ ...run, ...staleHole(asked) });
			}
			if (until < gap.end) break;
		}
		if (forget === undefined) return passed;
		delivered.foldBelow(forget, terms.ranges);
		// A buffered group in a gap forgotten here is never handed out.
		if (delivered === this.#delivered) this.#judge(0n, forget);
		return passed;
	}

	// Give up what a fold passed that the wire was told nothing of: a group landing there would be too
	// old to hand out, and nothing else would tell a subscriber waiting on it. A verdict already
	// pending stands. Mirrors the Rust `Record::give_up_passed`.
	#giveUpPassed(passed: readonly DropRun[]): void {
		if (!this.#dropsSeen && !this.#resumeDropping) return;
		const untold = passed.flatMap((run) => {
			const start = max(run.start, this.#floor);
			if (start >= run.end) return [];
			const gaps = runGaps(this.#reported.overlapping(start, run.end), start, run.end);
			return gaps.map((gap) => ({ ...run, ...gap }));
		});
		if (untold.length === 0) return;
		if (this.#resume) {
			// Its queue reports each key once, by its first verdict.
			for (const run of untold) this.#pending.push(run);
			return;
		}
		const pending = [...this.#pending];
		const given = untold.flatMap((run) => runGaps(pending, run.start, run.end).map((gap) => ({ ...run, ...gap })));
		this.#pending = new Queue(insertDrops(pending, given));
	}

	// A walk over keys under `drift`, lowest first. A departed search stops at the group held above
	// the key, as {@link #departedAbove} does, and resumes where it stopped, so groups out of reach
	// cost no scan.
	#walk(drift: Drift): Walk {
		// The group a search found above the key it was asked from, which holds for any key from there
		// up to just below that group.
		const reuse = <T extends { start: bigint }>(find: (key: bigint) => T | undefined) => {
			let seen: { from: bigint; found?: T } | undefined;
			return (key: bigint) => {
				if (!seen || seen.from > key || (seen.found && key >= seen.found.start)) {
					seen = { from: key, found: find(key) };
				}
				return seen.found;
			};
		};
		// The first departed group a search found above `from`, among those below `until`.
		let gone: { from: bigint; until?: bigint; found?: Departed } | undefined;
		const departed = (key: bigint, held: bigint | undefined): Departed | undefined => {
			if (gone && gone.from <= key) {
				const { until, found } = gone;
				if (found && key < found.start) return held === undefined || found.start < held ? found : undefined;
				// None between `from` and `until`, so only past `until` is new.
				if (!found) {
					if (until === undefined || (held !== undefined && held <= until)) return undefined;
					const from = max(until, key + 1n) - 1n;
					gone = { from: key, until: held, found: this.#departedAbove(from, drift.end, held) };
					return gone.found;
				}
			}
			gone = { from: key, until: held, found: this.#departedAbove(key, drift.end, held) };
			return gone.found;
		};
		return {
			arrival: reuse((key) => this.#arrival(key, drift.end)),
			departed,
		};
	}

	// Whether every key in `[start, end)`, cached or not, is stale under `drift`. Keys between two
	// groups that bound them, which the track caches or let go of, or a
	// closed reader kept the arrivals of, share a successor, so a verdict: it judges the newest key and
	// the key just below each such group, as one the track does not hold, never key by key. A group the
	// track holds without an end of its own is judged exactly so. One with an explicit end is judged by
	// it too, since its successor's leading frames may start presenting before that end. A group
	// landing late restarts the wall clock below it even if it has no frames. Mirrors the Rust
	// `TrackState::drifted_through`.
	#allStale(start: bigint, end: bigint, drift: Drift): boolean {
		if (start >= end) return true;
		// The keys just below group `key`, which it bounds. A failed group
		// bounds nothing (see #after), so judges no keys below it, though an explicit end still judges
		// the group itself.
		const walk = this.#walk(drift);
		const missing = { own: false, walk };
		const stale = (key: bigint) => key <= start || this.#staleAt(key - 1n, drift, false, undefined, missing);
		if (!stale(end)) return false;
		if (this.#arrivals) {
			const arrivals = this.#arrivals;
			for (let i = lowerBound(arrivals, start + 1n); i < arrivals.length && arrivals[i].start < end; i++)
				if (!stale(arrivals[i].start)) return false;
			return true;
		}
		// Each pass judges its keys lowest first, so the walk finds each group above them once a pass.
		const ended = { own: true, walk };
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, start); i < timeline.length && timeline[i].start < end; i++) {
			const group = timeline[i];
			if (!failedGroup(group) && !stale(group.start)) return false;
			if (group.end !== undefined && !this.#staleAt(group.start, drift, false, undefined, ended)) return false;
		}
		const producer = this.#state.producer;
		const departed = producer ? departedOf(producer) : [];
		for (let i = lowerBound(departed, start + 1n); i < departed.length && departed[i].start < end; i++) {
			if (!stale(departed[i].start)) return false;
		}
		return true;
	}

	// The lowest group held unread, including a refill still owed. With
	// `fresh`, only one not stale even at the track's max age, which bounds every budget.
	#lowestBuffered(delivered: Delivered, fresh = false): bigint | undefined {
		const groups = this.#buffered();
		const { start, end } = this.#cursor.peek();
		// Judged below this read's own cap, at the max age alone.
		const own = fresh ? this.#drift() : undefined;
		const drift = own && { ...own, budget: Budget.uniform(NO_MAX_DELAY).clamped(own.bound) };
		let lowest: bigint | undefined;
		const { producer, asker } = this.#state;
		if (!fresh && this.#skipped.size && producer && asker) {
			// #asked includes answered fills. Only a live request can still owe a
			// skipped key. The scan below protects answers still buffered unread.
			const fills = fillsOf(producer);
			for (const run of fills.covered(start, end ?? UNBOUNDED, asker)) {
				for (const gap of delivered.gaps(run.start, run.end)) {
					const skipped = this.#skipped.walk(gap.start, gap.end).next().value;
					if (!skipped) continue;
					lowest = max(gap.start, skipped.start);
					break;
				}
				if (lowest !== undefined) break;
			}
		}
		// Only the buffered groups are in key order, so only they share a walk.
		for (let index = lowerBound(groups, start); index < groups.length; index++) {
			const key = groups[index].start;
			if ((end !== undefined && key >= end) || (lowest !== undefined && key >= lowest)) break;
			if (!this.#window.contains(key) || delivered.has(key)) continue;
			if (!drift || !this.#givesUp(key, drift)) return key;
		}
		return lowest;
	}

	// This subscriber's own fold terms: its budget, and its window once nothing waits on a first group.
	#foldTerms(): FoldTerms {
		return { budget: this.#window.budget(), ranges: this.#window.pending ? undefined : this.#window };
	}

	// Take back what a fold counted as handed out before any range held it, which the ranges placed
	// so far now owe. A front's reader does so on each read, as its copies place its ranges.
	#reopenFolded(): void {
		if (!this.#resume) this.#delivered.reopen(this.#window);
	}

	// Take back all this copy settled in `runs`; see `hooks.takeBack`.
	#takeBack(runs: readonly Run[]): void {
		const last = runs.at(-1);
		if (!last) return;
		for (const { start, end } of runs) {
			this.#delivered.remove(start, end);
			// Even what a fold took for good (see #floor).
			if (start < this.#floor) {
				this.#reported.set(start, this.#floor, { start, end: this.#floor });
				this.#floor = start;
			}
			this.#reported.set(start, end);
			insertRun(this.#unjudged, start, end);
			cutRun(this.#givenUp, start, end);
			cutRun(this.#adopted, start, end);
		}
		if (this.#resume) this.#resume.takeBack(runs);
		const producer = this.#state.producer;
		if (this.#resume || !producer || this.#left) return;
		// One pass over the cache, however many runs.
		const keys = cachedIn(producer, runs[0].start, last.end).filter((key) => {
			const run = runs[runsFrom(runs, key)];
			return run !== undefined && run.start <= key;
		});
		reofferKeys(producer, this.#state, keys);
	}

	// Record `key` as skipped stale under `budget`, so a wider one offers it again.
	#skip(key: bigint, budget: number): void {
		if (this.#delivered.has(key)) return;
		this.#skipped.set(key, key + 1n, { start: key, end: key + 1n, budget });
		this.#narrowest = Math.min(this.#narrowest, budget);
		this.#boundSkips();
		this.#onSkip?.(key, budget);
	}

	// Record `run` as skipped under its budget, as {@link #skip} does one key, though a fold counts it
	// as handed out, except where a verdict already held is as narrow. A wider one was left by a
	// widening the reader has since narrowed from (see {@link #reoffer}). Mirrors the Rust
	// `Skipped::insert_narrower`.
	#skipRun({ start, end, budget }: Run & { budget: number }): void {
		const narrower = [...this.#skipped.overlapping(start, end)].filter((held) => held.budget <= budget);
		for (const part of runGaps(narrower, start, end)) this.#skipped.set(part.start, part.end, { ...part, budget });
		this.#narrowest = Math.min(this.#narrowest, budget);
		this.#boundSkips();
	}

	// Retire the lowest runs. Reopening the span between them would replay
	// groups the reader actually handed out.
	#boundSkips(): void {
		if (this.#skipped.size > this.#maxSkips)
			this.#skipped.set(0n, this.#skipped.all[this.#skipped.size - this.#maxSkips].start);
	}

	// Offer exact skips under a wider budget through the cache or the normal
	// miss path. Mirrors the Rust Skipped::widened and Cursor::reowe.
	#reoffer(budget: Budget): boolean {
		if (!this.#skipped.size || this.#reofferedUnder?.equals(budget)) return false;
		this.#reofferedUnder = budget;
		if (budget.widest() <= this.#narrowest) return false;
		const producer = this.#state.producer;
		const keys: bigint[] = [];
		let changed = false;
		for (const skipped of [...this.#skipped.all]) {
			for (const [run, now] of budget.runs(skipped.start, skipped.end)) {
				if (skipped.budget >= now) continue;
				const { start, end } = run;
				this.#skipped.set(start, end, { start, end, budget: now });
				this.#delivered.remove(start, end);
				changed = true;
				if (producer) {
					insertRun(this.#unjudged, start, end);
					cutRun(this.#givenUp, start, end);
					for (const key of cachedIn(producer, start, end)) keys.push(key);
				}
				// Withdraw only stale verdicts that have not been reported.
				if (this.#pending.first)
					this.#pending = new Queue(
						[...this.#pending].flatMap((drop) =>
							drop.maxAge === undefined ? [drop] : removeRun([drop], start, end),
						),
					);
			}
		}
		this.#boundSkips();
		this.#narrowest = this.#skipped.all.reduce((min, run) => Math.min(min, run.budget), Number.POSITIVE_INFINITY);
		if (producer && !this.#left && keys.length > 0) reofferKeys(producer, this.#state, keys);
		return changed;
	}

	// The publisher's view of this reader's record.
	#wireRecord(): WireRecord {
		this.#wired = true;
		const reported = this.#reported;
		return {
			told: (key) => reported.at(key) !== undefined,
			untold: (start, end) => (start < end ? runGaps(reported.overlapping(start, end), start, end) : []),
			firstUntold: (start, end) => {
				let next = start;
				for (const run of reported.walk(start, end)) {
					if (run.start > next) return { start: next, end: min(run.start, end) };
					next = max(next, run.end);
				}
				return next < end ? { start: next, end } : undefined;
			},
			tell: (start, end) => {
				if (start < end) reported.set(start, end, { start, end });
			},
			// A front's copies forget it too, so ranges that later ask for it report it again.
			untell: (start, end) => {
				if (start >= end) return;
				reported.set(start, end);
				this.#resume?.untell(start, end);
			},
		};
	}

	private constructor(name: string, state: TrackState) {
		this.name = name;
		this.#state = state;
		state.reads = (key) => this.#reading(key);
		state.refuseTime = (time, error) => {
			// Another recovery may have placed this start since the reader last polled.
			this.#settle();
			if (!state.asks.includes(time)) return;
			this.#refusal = error;
			this.#ask();
			state.timelineChanged.update((revision) => revision + 1);
		};
		this.#findEdge();
		// Each reader filters locally even when another reader widens upstream demand.
		this.#resolve();
	}

	// Note where the live joins started, once this reader asks for one that gives groups up and the
	// track knows its live edge. Mirrors the Rust `Cursor::join`.
	#join(): void {
		const live = this.#session || this.#resume ? undefined : this.#window.liveBudget();
		if (live === undefined) {
			this.#joined = undefined;
			this.#unjoined = true;
			return;
		}
		if (this.#unjoined) {
			this.#unjoined = false;
			this.#findEdge();
		}
		if (this.#joined !== undefined || this.#window.pending || this.#window.reaching) return;
		const producer = this.#state.producer;
		if (this.#edge !== undefined) {
			// Only a live join starts a run back from the edge: a history range's groups may leave gaps
			// below it that a backlog fills later.
			this.#joined = this.#joinedAt(this.#edge, this.#window.budget().clamped(live));
		} else if (this.#tail !== undefined) {
			const edge = this.#latestGroup() ?? this.#tail;
			this.#joined = min(this.#joinedAt(edge, this.#window.budget().clamped(live)), this.#tail + 1n);
		} else if (producer && receivedCopy(producer)) {
			// Every group arrived since, but the copy may get a backlog first, whose groups below the edge
			// its upstream named were behind the join.
			this.#joined = this.#answeredEdge() ?? 0n;
		} else this.#joined = 0n;
	}

	// Take the newest group as where joins start, unless this copy's upstream has yet to say.
	#findEdge(): void {
		const { producer } = this.#state;
		const latest = this.#latestGroup();
		const waits = this.#holdings().awaitsLatest?.(undefined) ?? false;
		let boundedWait = false;
		if (producer) {
			const anchors = timeAnchors(producer);
			const key = (newestProduced(producer) ?? latest ?? 0n) + 1n;
			if (
				this.#isLatestJoin() &&
				!anchors.answersEdge &&
				!ietfCopy(producer) &&
				legacyBounded(producer, this.#state, key)
			) {
				this.#awaitedBounded = true;
				boundedWait = true;
			}
		}
		this.#edge = waits || boundedWait ? undefined : latest;
		this.#tail = producer && tailAsks(producer).length > 0 ? latest : undefined;
	}

	// Where a live join made before the track knew its live edge starts: at the edge its upstream
	// answered with, or else at the first live group since. Mirrors the Rust `TrackState::answered_edge`.
	#answeredEdge(): bigint | undefined {
		return this.#answeredLatest() ?? this.#state.first;
	}

	// The lowest group held that `budget` leaves fresh with every one above it up to the live edge
	// `from`: where a live join made there starts, which an older group landing later was already
	// behind. A group whose successor has no frame yet is judged by where that one's key says it starts.
	// Mirrors the Rust `TrackState::joined_at`.
	#joinedAt(from: bigint, budget: Budget): bigint {
		const drift = this.#driftBelow(from + 1n);
		const named = { ...drift, budget: budget.clamped(drift.bound) };
		const live = this.#presented(from);
		const timeline = this.#state.timeline;
		let above = from;
		for (let i = lowerBound(timeline, from) - 1; i >= 0; i--) {
			const group = timeline[i];
			if (failedGroup(group)) continue;
			const next = this.#presented(above);
			const behind = live !== undefined && next !== undefined && live - next >= budget.at(group.start);
			if (behind || this.#staleAt(group.start, named)) break;
			above = group.start;
		}
		return above;
	}

	// Whether this reader keeps group `key` however far it fell behind: it landed since its live joins
	// started, with something to read, which one still missing its head has not. Mirrors the Rust
	// `TrackState::keeps`.
	#keeps(key: bigint): boolean {
		if (this.#joined === undefined || key < this.#joined) return false;
		const group = this.#held(key);
		return group !== undefined && !failedGroup(group) && hooks.groupStarted(group) && !this.#lacksHead(group);
	}

	// Why a read gives group `key` up instead of handing it out: as {@link #stale} says, but by the
	// track's max age alone for a group it {@link #keeps}. Mirrors the Rust `TrackState::gives_up`.
	#givesUp(key: bigint, drift: Drift, wake = false): Stale | undefined {
		if (!this.#keeps(key)) return this.#stale(key, drift, wake);
		const aged = { ...drift, budget: UNLIMITED.clamped(drift.bound) };
		return this.#stale(key, aged, wake);
	}

	// The latest group, which a range waiting on a first group resolves against. A reader following route copies
	// leaves them to the copies, which hold the groups.
	#latestGroup(): bigint | undefined {
		return this.#resume ? undefined : this.#state.largest.peek()?.group;
	}

	// Whether this reader has a zero-budget live range, whose edge must not come from a retained
	// bounded legacy feed. History readers sharing the copy do not wait for that edge.
	#isLatestJoin(): boolean {
		return [...this.#state.update.entries()].some(([, range]) => isLatest(range));
	}

	// Whether this reader still waits for a newer group after a retained bounded legacy feed.
	#awaitsBounded(): boolean {
		const producer = this.#state.producer;
		return this.#awaitedBounded && !this.#complete() && producer !== undefined && boundedFeedSeen(producer);
	}

	// Resolve this reader's ranges again, as when they are replaced.
	#resolve(): void {
		const update = this.#state.update;
		this.#refusal = undefined;
		this.#awaitsTail = false;
		this.#awaitsAnswer = this.#unanswered();
		// By the keys the ranges hold, which an edit's Range IDs set, as the Rust `Change::All` has it.
		this.#window = Window.keyed(
			update.given() ? update.entries() : [[0n, {}]],
			this.#awaitsBounded() ? undefined : this.#latestGroup(),
			this.#holdings(),
			(key) => update.placed(key),
		);
		// Leaves the lookups the old ranges asked, which a settled window never reads again.
		if (this.#lookups.length > 0) this.#lookUp();
		this.#moved();
	}

	// The window moved: narrow the bounds to it.
	#moved(): void {
		this.#revision++;
		this.#reopenFolded();
		this.#bound();
		this.#join();
		this.#ask();
	}

	// Count the time starts the window waits on in the producer's demand, on a received lite-07 copy, whose session asks its upstream to place each (see `countAsks`). Mirrors
	// the Rust `Cursor::ask`.
	#ask(): void {
		const producer = this.#state.producer;
		if (!producer) return;
		const wire = !this.#resume && receivedCopy(producer) && !this.#state.dropsAnchors.peek();
		// A read on to an ended copy's unknown final group asks for that: a live join before it starts,
		// and an open range before it ends.
		const tail = this.#window.reaching || this.#awaitsTail ? tailAsksOf(producer, this.#window) : [];
		const times = wire && !this.#refusal ? [...this.#window.asks(), ...tail] : [];
		if (times.length > 0 || this.#state.asks.length > 0) countAsks(producer, this.#state, times);
	}

	// A settled wire feed can still recover the group containing an unresolved time, and the final group
	// a live join waits on.
	#awaitsTimeAnswer(): boolean {
		const producer = this.#state.producer;
		return (
			producer !== undefined &&
			receivedCopy(producer) &&
			!this.#state.dropsAnchors.peek() &&
			fillsOf(producer).serving &&
			(this.#window.asks().length > 0 || tailAsksOf(producer, this.#window).length > 0)
		);
	}

	// Whether a read that handed out every group held waits on upstream to place a time. It asks for an
	// ended copy's unknown final group from then on, so a refusal costs it none of them. Mirrors the
	// Rust `Cursor::park_tail`.
	#parksOnAnswer(): boolean {
		if (!this.#awaitsTimeAnswer()) return false;
		this.#awaitsTail = true;
		this.#ask();
		return true;
	}

	// The groups this reader's track holds, by start, for resolving its time starts and live joins:
	// the producer's cache. A reader following route copies leaves them to the copies, which hold
	// the groups. Mirrors the Rust `Holdings for TrackState`.
	#holdings(): Holdings {
		const state = this.#state;
		const producer = state.producer;
		if (this.#resume || !producer) return UNHELD;
		const keys = keysOf(producer);
		const drops = state.drops;
		const anchors = timeAnchors(producer);
		// A lite-07 copy holds only part of the track: a group held before a time contains it only
		// once nothing between them is still to arrive.
		const wire = receivedCopy(producer) && !state.dropsAnchors.peek();
		// Use the same proof as containing: on a wire copy only skips rule out group starts.
		const uncovered = (from: bigint): Run | undefined => {
			const start = wire ? drops.skippedFrom(from, UNBOUNDED) : drops.coveredFrom(from);
			return start < UNBOUNDED ? { start, end: UNBOUNDED } : undefined;
		};
		const holdings: Holdings = {
			resolves: () => true,
			containing: (time) => {
				// A fetch names its group by start: the one starting there, never an earlier one
				// containing it, as a Rust fetch reads by key.
				if (anchors.atKeys || state.fetch) return { at: time };
				const index = keyIndex(keys, time + 1n);
				const below = index > 0 ? keys[index - 1] : undefined;
				// No group contains a time past a whole group's span, so one there starts at its End.
				const at = (below: bigint): { at: bigint } => ({ at: reached(below, time, wholeAt(producer, below)) });
				if (wire) return containingReceived(producer, drops, anchors.starts, time);
				// A live group the cache let go of between them starts after it, so this one does not
				// contain the time: a range from it starts there, though nothing is held. A handler that
				// looks it up finds it from the group held instead, as for any group the cache let go of.
				const departed = departedOf(producer);
				const gone =
					below === undefined || holdings.looksUp?.()
						? undefined
						: departed[lowerBound(departed, below + 1n)];
				if (gone && gone.start <= time) return { at: gone.start };
				if (below !== undefined) return at(below);
				// Every key at or before it is gone, so whichever group held it will never arrive.
				if (drops.covers(0n, time + 1n)) return "before";
				return keys.length === 0 ? "unknown" : "before";
			},
			// The "unknown" times of `containing`, apart from those `anchors.starts` places, which the
			// mark covers. Mirrors the Rust `Holdings::unplaced for TrackState`.
			unplaced: () => {
				const mark = anchors.placing * 4 + (state.dropsAnchors.peek() ? 2 : 0) + (state.fetch ? 1 : 0);
				const runs: Run[] = [];
				const first = keys[0];
				const last = keys.at(-1);
				if (anchors.atKeys || state.fetch) {
					// Every time starts a group.
				} else if (first === undefined || last === undefined) {
					const open = uncovered(0n);
					if (open) runs.push(open);
				} else if (wire) {
					// Below every group, up to the first, and above the last, past the skips after it.
					const below = uncovered(0n);
					if (below && below.start < first) runs.push({ start: below.start, end: first });
					// Past the newest group, a time is unplaced until the skips reach it, and past that
					// group's newest frame until it finishes.
					const above = uncovered(pastSpan(producer, last));
					const from = unplacedFromAt(producer, last);
					if (from === undefined) {
						if (above) runs.push(above);
					} else {
						const start = max(from, last + 1n);
						runs.push({ start: above ? min(above.start, start) : start, end: UNBOUNDED });
					}
				}
				return { runs, mark };
			},
			nextStart: (from) => keys[keyIndex(keys, from)],
			// Only once the producer is gone: a group held below a reached end may still start.
			complete: () => state.closed.peek() !== undefined,
			// A received copy's handler is its session, which fetches by group alone.
			looksUp: () => !receivedCopy(producer) && fillsOf(producer).serving,
			cutoff: (latest, budget) => {
				const info = state.info.peek();
				const scale = info?.timescale;
				if (
					// A session's peer reads where its live join starts as the oldest group, whatever max its
					// later readers ask.
					this.#session ||
					scale == null ||
					!holdings.looksUp?.() ||
					anchors.atKeys ||
					state.dropsAnchors.peek() ||
					budget >= NO_MAX_DELAY
				)
					return undefined;
				// The edge expiry judged by as the join was made, wherever a range ends: the newest frame
				// presented through the latest group then, so an aborted or empty one moves neither, nor does
				// what landed before the join first reads. With none held, where the latest starts.
				const newest = this.#newest(lowerBound(this.#state.timeline, latest + 1n))?.latest;
				const edge = newest === undefined ? latest : BigInt(Math.floor(newest.as(scale)));
				// Never past the track's max age, which clamps every budget. Rounded up, so the group right at
				// the budget is looked up too.
				const max = Math.min(budget, info?.maxAge?.asMillis() ?? budget);
				const ticks = BigInt(Math.ceil((max * scale) / 1000));
				return edge > ticks ? edge - ticks : 0n;
			},
			// A lite-07 copy holds only the groups its feed brought, so its upstream says which is the
			// oldest, and it reaches back over what it holds only once nothing more can say.
			reach: (end) => {
				const { oldest, awaitsOldest, atKeys } = anchors;
				if (oldest && covers(oldest, end)) return { upstream: oldest.group };
				if (awaitsOldest) return "unknown";
				// Groups keyed by sequence say nothing of when one still to come below those held presents.
				if (state.info.peek()?.timescale != null && (atKeys || state.dropsAnchors.peek()))
					return { held: "oldest" };
				return { held: this.#pastDepartures() };
			},
			// A lite-07 copy fed bounded history alone stops hearing of the groups published since. Mirrors
			// the Rust `TrackState::awaits_latest`.
			awaitsLatest: (end) => {
				const { answersEdge, latest } = anchors;
				const ended = state.closed.peek() !== undefined || state.end.peek() !== undefined;
				if (answersEdge && !ended && !(latest && covers(latest, end))) return true;
				// A pre-lite-07 copy learns its edge from the first group. A bounded feed can leave that
				// group behind the live edge while the copy is still open, so wait for the widened feed
				// before using its cached largest group as a live join edge. Mirrors Rust's FirstGroup case.
				const newest = newestProduced(producer);
				const boundedFirst =
					this.#isLatestJoin() &&
					receivedCopy(producer) &&
					!answersEdge &&
					!ietfCopy(producer) &&
					!this.#complete() &&
					newest !== undefined &&
					legacyBounded(producer, state, newest + 1n);
				if (boundedFirst) return true;
				return tailAsks(producer).length > 0;
			},
			awaitsBounded: () => this.#awaitsBounded(),
			neverProduced: (start, end) => drops.skipsCover(start, end),
			gone: (start, end) => start >= end || (drops.goneAt(start)?.end ?? start) >= end,
		};
		return holdings;
	}

	// Where a live join reaching back to the oldest group held starts: past the groups the cache let go
	// of below it, which it would only report as gone, or at 0 while a lower one may still arrive or a
	// handler, a received copy's session included, serves the history the cache lacks. Mirrors the Rust
	// `TrackState::past_departures`.
	#pastDepartures(): bigint {
		const producer = this.#state.producer;
		if (!producer || fillsOf(producer).serving) return 0n;
		const first = this.#state.timeline.find((group) => !failedGroup(group))?.start;
		const gone = departedOf(producer)[0];
		return first !== undefined && gone !== undefined && gone.start < first ? first : 0n;
	}

	// Resolve what the groups now held settle: a live join waiting on a first group once one
	// exists, and a time start as groups arrive. Returns the refusal of ranges this copy cannot
	// resolve, which every read reports.
	#settle(): Error | undefined {
		if (this.#refusal || this.#resume) return this.#refusal;
		if (this.#awaitedBounded && !this.#awaitsBounded()) this.#findEdge();
		if (this.#window.settled) {
			// The final group an open range parked on may be known by now.
			this.#ask();
			return undefined;
		}
		if ((this.#window.pending || this.#window.reaching) && this.#awaitsBounded()) {
			return undefined;
		}
		if (
			(this.#window.pending || this.#window.reaching) &&
			this.#awaitedBounded &&
			this.#state.end.peek() !== undefined &&
			!this.#complete()
		)
			return undefined;
		// The live feed had no group when the ranges resolved, so the newest one then was the first.
		const latest = this.#window.pending
			? this.#awaitsBounded()
				? this.#latestGroup()
				: (this.#edge ?? this.#state.first)
			: ((this.#awaitsAnswer && !this.#session ? this.#answeredLatest() : undefined) ?? this.#latestGroup());
		// Settling may add a lookup. Only the lookup can place its start.
		const reaching = this.#window.reaching;
		let moved = this.#window.settle(latest, this.#holdings());
		// In-flight streams follow placements even when no group or upstream answer arrived.
		if (moved && reaching) this.#state.startChanged.update((revision) => revision + 1);
		if (this.#lookUp()) moved = true;
		if (moved) this.#moved();
		// Whether the copy is fed over a lite-07 wire may have changed since the window last moved.
		else this.#ask();
		return this.#refusal;
	}

	// Whether this copy's upstream has yet to say where the live edge is, rather than which group is an
	// ended copy's final one.
	#unanswered(): boolean {
		const { producer } = this.#state;
		if (!producer || tailAsks(producer).length > 0) return false;
		return this.#holdings().awaitsLatest?.(undefined) ?? false;
	}

	// The live edge as the upstream answered where it is, where a live join that waited on it starts,
	// however late it reads. One made since that answer, which waits for an ended copy's final group,
	// starts there instead. A session answers its peer with where it starts, once it reads.
	#answeredLatest(): bigint | undefined {
		const producer = this.#state.producer;
		const anchors = producer && timeAnchors(producer);
		return anchors?.latest && anchors.latestFrom;
	}

	// Ask a fill for the group containing each time start the window can't resolve from the cache,
	// once, and take in the answers. A refused one fails the reads until the ranges change, but for a live
	// join, which starts by the groups held instead, as it does once its budget gives up on the answer.
	// Returns whether the groups in range moved. Mirrors the Rust `Cursor::look_up`.
	#lookUp(): boolean {
		if (this.#refusal || this.#left) return false;
		let moved = false;
		// An answer the window takes in may look its time up again from lower down.
		for (let again = true; again; ) {
			const pass = this.#lookUpPass();
			moved ||= pass.moved;
			again = pass.again;
		}
		return moved;
	}

	// Whether a live join of `budget` milliseconds gives up on what contains `time`, within the track's
	// max age, which clamps every budget.
	#lapsed(time: bigint, budget: number): boolean {
		const drift = this.#drift();
		return this.#staleAt(time, { ...drift, budget: Budget.uniform(budget).clamped(drift.bound) }, true);
	}

	// Place the live joins looking up `time` by the groups held once those tell where they start, whoever
	// wrote them, or once the cutoff itself is stale, as the group they wait for then is too. Returns
	// whether the groups in range moved. Mirrors the Rust `give_up_joins`.
	#giveUpJoins(time: bigint): boolean {
		const budget = this.#window.joining(time);
		if (budget === undefined) return false;
		if (!this.#window.joined(time, this.#holdings()) && !this.#lapsed(time, budget)) return false;
		return this.#window.found(time, { kind: "gaveUp" }, this.#holdings());
	}

	// One pass of `#lookUp`, which says whether the window looks up a time again.
	#lookUpPass(): { moved: boolean; again: boolean } {
		const wanted = this.#window.lookups();
		if (wanted.length === 0 && this.#lookups.length === 0) return { moved: false, again: false };
		const producer = this.#state.producer;
		// The window stops looking once replaced, or looks again from lower down.
		this.#lookups = this.#lookups.filter((lookup) => {
			if (wanted.some((want) => want.time === lookup.time && want.floor === lookup.floor)) return true;
			leaveLook(lookup.stage);
			return false;
		});
		for (const { time, floor } of wanted) {
			if (this.#lookups.some((lookup) => lookup.time === time)) continue;
			// With no handler open any more, nothing can answer.
			const lookup = producer && fillsOf(producer).timeStart(time, floor, this.#askerOf());
			const below = producer && belowFloor(producer, floor);
			this.#lookups.push({ time, floor, stage: { kind: "asked", lookup, below } });
		}
		let moved = false;
		let again = false;
		for (const lookup of [...this.#lookups]) {
			const { time, stage } = lookup;
			const done = () => {
				this.#lookups.splice(this.#lookups.indexOf(lookup), 1);
				leaveLook(lookup.stage);
			};
			let found: Found | Error | undefined = { kind: "unanswered" };
			if (stage.kind === "placing") {
				found = probed(stage.probe, time);
				if (found === undefined) {
					if (this.#giveUpJoins(time)) moved = true;
					if (!this.#window.lookups().some((want) => want.time === time)) done();
					continue;
				}
			} else {
				// An end at zero proves no group can answer, even with the publisher held.
				const answer =
					stage.lookup?.answer() ?? (this.#finalKey() === 0n ? { kind: "dropped" as const } : undefined);
				if (answer === undefined && stage.lookup && !stage.lookup.done()) {
					if (this.#giveUpJoins(time)) {
						moved = true;
						// A time start may still wait on it.
						if (!this.#window.lookups().some((want) => want.time === time)) {
							done();
							continue;
						}
					}
					// A fill's group needs its own probe, even when already in the cache.
					if (!producer || lookup.floor !== 0n) continue;
					const keys = keysOf(producer);
					const key = keys[keyIndex(keys, time + 1n) - 1];
					if (key === undefined || filledAt(producer, key)) continue;
					const live = reached(key, time, wholeAt(producer, key));
					if (!this.#window.foundLive(time, key, live, this.#holdings())) continue;
					moved = true;
					done();
					continue;
				}
				stage.lookup?.leave();
				// A group answered below the time, or the one below a floor no group starts from, may end
				// whole before the time, which then lies in the pause past it: its span places the time,
				// read through a probe of the lookup's own. Mirrors the Rust `Cursor::look_up_pass`.
				const placing =
					answer?.kind === "group" && answer.group < time
						? answer.answer && { key: answer.group, group: answer.answer }
						: answer?.kind === "dropped"
							? stage.below
							: undefined;
				if (placing) {
					const probe = { ...placing, reader: placing.group.consume() };
					lookup.stage = { kind: "placing", probe };
					found = probed(probe, time);
					if (found === undefined) {
						// The next pass waits on it, giving up its live joins in time.
						if (this.#window.holdBack(time, placing.key)) moved = true;
						again = true;
						continue;
					}
				} else if (answer?.kind === "refused") found = answer.error;
				else if (answer?.kind === "group") found = { kind: "group", group: answer.group };
				// No group from the floor and none held below it: from 0, before every group; otherwise
				// the group the floor was past is gone, so look again from lower down rather than guess.
				else if (answer?.kind === "dropped" && lookup.floor === 0n) found = { kind: "dropped", floor: 0n };
			}
			done();
			// The group placing it was retracted, so it holds no time and one below may: ask again. A
			// skipped group is never made again, so each asks past another retraction.
			if (found instanceof Error && lookup.stage.kind === "placing") {
				const { key } = lookup.stage.probe;
				if (this.#holdings().neverProduced?.(key, key + 1n)) {
					again = true;
					continue;
				}
			}
			// Refused, or the group placing it aborted first: where the time falls is unknown, so the
			// reads fail rather than guess from the cache. The ranges resolve afresh once they change,
			// asking again. A live join named no time to serve exactly, so it reads on.
			if (found instanceof Error) {
				if (this.#window.found(time, { kind: "gaveUp" }, this.#holdings())) moved = true;
				if (!this.#window.lookups().some((want) => want.time === time)) continue;
				this.#refusal = found;
				return { moved: true, again: false };
			}
			if (this.#window.found(time, found, this.#holdings())) moved = true;
			if (this.#window.lookups().some((want) => want.time === time)) again = true;
		}
		return { moved, again };
	}

	// Narrow the local bounds to the window into the hull every read starts from.
	#bound(): void {
		const end = this.#window.end();
		const local = this.#local;
		this.#cursor.set({
			start: max(local.start, this.#window.floor() ?? 0n),
			end: end === undefined ? local.end : min(local.end ?? end, end),
			cap: local.end,
		});
		// What the window reaches of the history joining deferred waits for the read that takes it.
		this.#unbuffered = this.#state.deferred !== undefined;
		this.#judge(0n, UNBOUNDED);
		// What it reads changed, so its fill probe judges everything again.
		this.#judgedAt = undefined;
		// A fill this reader alone waited on for a group it no longer reads is withdrawn.
		this.#fillsMoved();
		this.#letGoKeptOut();
	}

	// The groups buffered, with every one the window reaches among them.
	#buffered(): GroupConsumer[] {
		if (this.#unbuffered) {
			this.#unbuffered = false;
			// A time start still waiting may resolve to any group held.
			this.#buffer(this.#window.unresolvedIn(0n, UNBOUNDED).length > 0 ? 0n : this.#window.next(0n));
		}
		return this.#state.groups.peek();
	}

	// Write off the oldest deferred groups stale under `drift`, as `#writeOff` does one buffered: a
	// live join starts at the oldest group held, so copying each only to give it up would cost it the
	// track's whole history. Stops at the first group a read has to look at, which `#buffered` takes in
	// with all above it.
	#writeOffDeferred(drift: Drift, dispositions: Dispositions): (Recv & { kind: "drop" }) | undefined {
		if (!this.#unbuffered || this.#window.unresolvedIn(0n, UNBOUNDED).length > 0) return undefined;
		const state = this.#state;
		const { start, end } = this.#cursor.peek();
		const groups = state.groups.peek();
		for (;;) {
			const { deferred, timeline } = state;
			if (!deferred) return undefined;
			const from = this.#window.next(max(start, deferred.start));
			if (from === undefined) return undefined;
			const group = timeline[lowerBound(timeline, from)];
			if (!group || group.start >= deferred.end || (end !== undefined && group.start >= end)) return undefined;
			// One held below what this reads stays deferred, for a range added there later.
			if (timeline[lowerBound(timeline, deferred.start)] !== group) return undefined;
			const key = group.start;
			// One still open, or failed, was buffered at the join and is read in its turn.
			const lowest = groups[lowerBound(groups, start)];
			if (lowest && lowest.start <= key) return undefined;
			if (!this.#window.contains(key) || this.#delivered.has(key) || hooks.groupFailed(group)) return undefined;
			if (this.#expires(key)) continue;
			const stale = this.#givesUp(key, drift);
			if (!stale) return undefined;
			state.deferred = key + 1n < deferred.end ? { start: key + 1n, end: deferred.end } : undefined;
			const dropped = this.#writeOff(key, drift, stale, dispositions);
			if (dropped) return dropped;
		}
	}

	// Buffer the groups held from `from` up that joining deferred.
	#buffer(from: bigint | undefined): void {
		const { producer, deferred } = this.#state;
		if (producer && deferred && from !== undefined) bufferCached(producer, this.#state, from);
	}

	// The parts of `[start, end)` this reader still reads: inside its cursor and window, not
	// handed out, and not passed by the key cursor, which never goes back.
	#reads(start: bigint, end: bigint): Run[] {
		if (this.#state.closed.peek() !== undefined) return [];
		return this.#unread(start, end);
	}

	// The parts of `[start, end)` this reader's bounds and cursor still leave unread, even once
	// the track closed, since what it buffered stays readable.
	#unread(start: bigint, end: bigint): Run[] {
		const cursor = this.#cursor.peek();
		const from = max(max(start, cursor.start), this.#nextKey);
		const to = cursor.end === undefined ? end : min(end, cursor.end);
		return this.#window.runs(from, to).flatMap((run) => [...this.#delivered.gaps(run.start, run.end)]);
	}

	// Tell each group buffered in `[start, end)` whether this reader will still read it, as the
	// Rust `Join` holds a run until its reader takes it, passes it, or stops reading it. A budget
	// judges a group only once a read reaches it, as there.
	#judge(start: bigint, end: bigint): void {
		const groups = this.#state.groups.peek();
		for (let i = lowerBound(groups, start); i < groups.length && groups[i].start < end; i++) {
			hooks.groupReads(groups[i], this.#reading(groups[i].start));
		}
	}

	// Whether this reader will still read group `key` once buffered: what it wants from a
	// fill, judged even once the track closed.
	#reading(key: bigint): boolean {
		if (this.#left) return false;
		const unread = this.#unread(key, key + 1n);
		return unread.length > 0 && runGaps(this.#givenUp, key, key + 1n).length > 0;
	}

	// What this reader still wants from a fill: what it reads, less what it gave up as stale.
	#wants(start: bigint, end: bigint): Run[] {
		const reads = this.#reads(start, end);
		if (this.#givenUp.length === 0) return reads;
		return reads.flatMap((run) => runGaps(this.#givenUp, run.start, run.end));
	}

	// What this reader judges a miss in `[start, end)` for: what it wants from a fill, or once the
	// track closed cleanly, what it still reads of the history it holds, which no fill brings but a
	// verdict still settles. Mirrors the Rust `TrackState::misses_unfed` judging a completed track.
	#missed(start: bigint, end: bigint): Run[] {
		if (this.#state.closed.peek() !== null) return this.#wants(start, end);
		return this.#unread(start, end).flatMap((run) => runGaps(this.#givenUp, run.start, run.end));
	}

	// This reader as the producer's fills know it.
	#askerOf(): Asker {
		this.#state.asker ??= {
			wants: (start, end) => this.#wants(start, end),
			priority: () => this.#state.update.policy().priority,
			order: () => this.#state.update.policy().order,
			maxAge: () => {
				const budget = this.#window.budget().widest();
				return budget < NO_MAX_DELAY ? budget : undefined;
			},
			refuse: (start, end, error) => {
				this.#state.refused.update((runs) =>
					insertDrop(runs, start, end, {
						...holeOf(error),
						own: true,
						refusal: this.#fetch ? error : undefined,
					}),
				);
			},
		};
		return this.#state.asker;
	}

	// Ask the producer's fills for the misses in `[start, end)`: groups this reader reads below
	// the newest one received that the cache does not hold and nobody gave up. A run whose newest
	// group the budget already convicts is not asked, so a reader at the live edge never asks.
	// Only what is still unjudged is looked at (see #unjudged), so a probe costs what changed
	// since the last. Returns the first key a fill still owes this reader whose budget still
	// wants it, arming the wakeup for when that changes. Mirrors the Rust `Misses::judge`.
	#askFills(start: bigint, end: bigint, drift?: Drift): bigint | undefined {
		const producer = this.#state.producer;
		if (this.#resume || !producer || this.#left) return undefined;
		const fills = fillsOf(producer);
		// A publisher's own history settles even with no fill handler, and a received copy's misses no
		// handler takes are refused (see #askRun).
		const own = ownPublisher(producer);
		const accountable = !own || this.#wireFetch || producedIn(producer, start, end);
		// A fill already out can be joined even once its handler's handle closed.
		if (fills.serving || fills.active || accountable) {
			drift ??= this.#drift();
			const asker = this.#askerOf();
			// A moving read floor retires only its prefix: what lies above it stays asked.
			const read = max(this.#cursor.peek().start, this.#nextKey);
			for (const runs of [this.#asked, this.#givenUp, this.#heads]) cutRun(runs, 0n, read);
			if (this.#staleGivenUp.size) this.#staleGivenUp.set(0n, read);
			// Below where the budget passed, no fill is judged again, so no verdict is needed there. What
			// this reader asked or gave up stays until its read passes it: a bounded read ends on those.
			const { floor: walked, passed } = this.#pastBudget(drift, read);
			// Above the floor the walk started from, only the verdicts it judged: one in a range it sought
			// past outside the window stays, for a range restored there later.
			cutRun(this.#adopted, 0n, walked);
			if (this.#fetch) cutRun(this.#adopted, walked, passed);
			else {
				// Only when a window run meets a verdict, and then in one pass over the verdicts the span
				// touches: a probe costs the window's runs, not the verdicts kept outside them.
				const adopted = this.#adopted;
				const runs = this.#window.runs(walked, passed);
				const meets = (run: Run) => {
					const at = runsFrom(adopted, run.start);
					return at < adopted.length && adopted[at].start < run.end;
				};
				if (runs.some(meets)) {
					const from = runsFrom(adopted, walked);
					let to = from;
					while (to < adopted.length && adopted[to].start < passed) to++;
					const kept = subtractRuns(adopted.slice(from, to), runs);
					this.#adopted = [...adopted.slice(0, from), ...kept, ...adopted.slice(to)];
				}
			}
			const budget = drift.budget;
			const coverage = this.#coverage();
			this.#reopen(producer, fills, budget, coverage);
			const scoped = scopedDrops(producer);
			const timeline = this.#state.timeline;
			// Below where the feed starts, only the history the copy's start rule leaves fillable.
			const unasked = unaskedRuns(producer, this.#window.start(), drift.named);
			const floor = unasked[0]?.start === 0n ? unasked[0].end : undefined;
			const { drops, refused } = this.#state;
			// A reader that reports what it gives up still names each miss the walk passed as old.
			const low = max(floor === undefined ? start : max(start, floor), this.#reports ? walked : passed);
			// A track's own publisher whose fills serve history answers every hole of a wire fetch past
			// its live edge too. Mirrors the Rust `TrackState::fills_fetches`.
			const fetches = this.#wireFetch && own && fills.serving;
			// Nothing at or past where a release cut the track is ever filled.
			const cut = hooks.trackCut(producer)?.edge;
			// A wire fetch on a received copy misses at once the holes in the history the copy reached
			// that no subscription feeds; those one still feeds are awaited like the owed runs below.
			const bounded = this.#wireFetch ? boundedMisses(producer, end) : undefined;
			const edge = fetches
				? cut === undefined
					? end
					: min(end, cut)
				: max(min(end, this.#fillHorizon(producer)), bounded?.end ?? 0n);
			const above = max(low, edge);
			const unknown = this.#unknownRuns(budget, coverage);
			const seen: Run[] = [];
			// The misses past the budget, which no fill is asked for.
			const old: DropRun[] = [];
			// A finite range above unlimited history stays unasked, and unjudged, whatever is asked around it.
			const unjudged = unasked.some((run) => run.end > low)
				? subtractRuns(this.#unjudged, unasked)
				: this.#unjudged;
			const tail = this.#state.end.peek()?.tail;
			const ended = wireFed(producer) && (tail === "settled" || typeof tail === "object");
			// What the feed still owes, found in one pass for every run judged below.
			let owing: (Run & { folds?: Instant })[] | undefined;
			for (let at = runsFrom(unjudged, low); at < unjudged.length && unjudged[at].start < end; at++) {
				const from = max(unjudged[at].start, low);
				const to = min(unjudged[at].end, end);
				// Reordered streams still owed by the live feed are not cache misses, and stay unjudged
				// until the feed gives them up.
				const accounted: Run[] = [];
				owing ??= [...owedRuns(producer, low, end)];
				for (let i = runsFrom(owing, from); i < owing.length && owing[i].start < to; i++) {
					const run = { ...owing[i], start: max(owing[i].start, from), end: min(owing[i].end, to) };
					// A wire fetch on a copy waits on no group outside every range the feed serves.
					const parts = bounded ? intersect(bounded.fed, run.start, run.end) : [run];
					for (const part of parts) insertRun(accounted, part.start, part.end);
					if (parts.length > 0 && run.folds !== undefined)
						this.#wakeAt(run.folds.since(Instant.ZERO).asNanos());
				}
				for (const run of intersect(bounded?.awaited ?? [], from, to)) insertRun(accounted, run.start, run.end);
				// Once the feed is over, the probe that places a time start also brings the group it finds there.
				if (ended)
					for (const time of this.#window.unresolvedIn(from, to)) insertRun(accounted, time, time + 1n);
				const due = runGaps(accounted, from, to);
				// The feed still owes every key of it, as it does each expired group it has yet to name in
				// a long history: nothing to judge, so a probe costs little for each.
				if (due.length === 0) continue;
				seen.push(...due);
				const spans: Run[] = from < min(to, edge) ? [{ start: from, end: min(to, edge) }] : [];
				// A received stale run that does not settle this reader is unknown to it, so it is
				// still asked for, as the Rust `Misses::unclaimed` judges it: the upstream accounted
				// for it, so the live feed brings none of it unless an update supersedes it. Only the
				// unknown runs overlapping what is unjudged are walked.
				const over = max(from, above);
				const recovery = over < to ? intersect(scoped, over, to) : [];
				for (let i = runsFrom(unknown, over); i < unknown.length && unknown[i].start < to; i++) {
					const dropped = unknown[i];
					const span = { ...dropped, start: max(dropped.start, over), end: min(dropped.end, to) };
					if (span.start >= span.end) continue;
					for (const left of runGaps(settled(span, budget, coverage), span.start, span.end))
						insertRun(recovery, left.start, left.end);
				}
				for (const run of recovery) spans.push(run);
				// Only what the window lets a miss ask for: none below the oldest group held for a time
				// start reaching back past it.
				const missable = spans.flatMap((span) => this.#window.missable(span.start, span.end));
				for (const run of missable.flatMap((span) => this.#missed(span.start, span.end))) {
					const gone = [...accounted];
					for (const verdict of givenUp(drops, refused.peek(), run.start, run.end, budget, coverage)) {
						for (const dropped of this.#standing(producer, verdict)) {
							insertRun(gone, dropped.start, dropped.end);
							// The track's drop, kept as this reader's own verdict; its own fill's refusal is one already.
							if (!dropped.own) this.#adopt(dropped.start, dropped.end, dropped);
						}
					}
					// What this reader gave up before, though the track forgot the drop that settled it.
					for (const verdict of intersectDrops(this.#adopted, run.start, run.end)) {
						for (const part of settled(verdict, budget, coverage)) insertRun(gone, part.start, part.end);
					}
					for (const open of runGaps(gone, run.start, run.end).flatMap((part) =>
						outsideSpans(producer, part.start, part.end),
					)) {
						let next = open.start;
						for (let i = lowerBound(timeline, open.start); i < timeline.length; i++) {
							const group = timeline[i];
							if (group.start >= open.end) break;
							// A failed copy holds nothing to read, so it is missed like an evicted one.
							if (failedGroup(group)) continue;
							this.#askMiss(next, group.start, drift, asker, old);
							next = group.start + 1n;
						}
						this.#askMiss(next, open.end, drift, asker, old);
					}
				}
			}
			if (this.#reports && old.length > 0) this.#pending = new Queue(insertDrops([...this.#pending], old));
			for (const run of seen) cutRun(this.#unjudged, run.start, run.end);
			for (const run of this.#deferred.splice(0)) insertRun(this.#unjudged, run.start, run.end);
		}
		const asker = this.#state.asker;
		if (!asker) return undefined;
		// Every group of an owed run waits on the same successor, so its newest judges the run;
		// a stale run is given up, and gives way to a later one the budget still wants.
		let owed: bigint | undefined;
		const stale: { run: Run; budget: number }[] = [];
		for (const covered of fills.covered(start, end, asker)) {
			drift ??= this.#drift();
			// Under no budget nothing expires, so the first run still owed ends the look.
			if (drift.budget.isUniform() && drift.budget.widest() === NO_MAX_DELAY) {
				owed = covered.start;
				break;
			}
			// A stretch under one budget with no group the cache let go of inside it shares one
			// successor, so its newest key judges it. One that landed late restarts the clock of the
			// keys below it, so each piece cut at such a group is judged by its own newest key.
			for (const [stretch, budget] of drift.budget.runs(covered.start, covered.end)) {
				for (const run of this.#splitRun(stretch.start, stretch.end, drift)) {
					if (!this.#driftedAt(run.end - 1n, drift, true)) {
						owed ??= run.start;
						continue;
					}
					const retryable = this.#unfilled(producer, run);
					for (const old of runGaps(retryable, run.start, run.end)) stale.push({ run: old, budget });
					for (const waiting of retryable) owed ??= waiting.start;
				}
			}
		}
		if (owed !== undefined) this.#fillWait = true;
		if (stale.length > 0) {
			for (const { run, budget } of stale) {
				insertRun(this.#givenUp, run.start, run.end);
				this.#judge(run.start, run.end);
				this.#giveUp(run, staleHole(budget));
				if (drift?.bound === undefined || budget < drift.bound) {
					this.#staleGivenUp.set(run.start, run.end, { start: run.start, end: run.end, budget });
				}
			}
			this.#fillsMoved(stale.map((entry) => entry.run));
		}
		return owed;
	}

	// The part of `run` only a fill can settle for this reader. A wire fetch on a received copy has no
	// max age of its own, so neither the track's nor an upstream verdict reached within one says why a
	// group the cache lacks is missing: only its own fill's answer does, such as that the group was
	// skipped since. A group the cache holds still expires here. Mirrors the Rust `Misses::expires`.
	#unfilled(producer: Producer, run: Run): Run[] {
		if (!this.#wireFetch || !receivedCopy(producer)) return [];
		const held = cachedIn(producer, run.start, run.end).filter((key) => cachedHolds(producer, key));
		const settled = held.map((key) => ({ start: key, end: key + 1n }));
		return subtractRuns([{ start: run.start, end: run.end }], mergeRuns(settled, this.#state.refused.peek()));
	}

	// The parts of `verdict` that settle this reader now: one reached within a max age says nothing of
	// what is still #unfilled, while any other is final whoever asks. Asking and reporting both judge by it, so none is withheld with no fill asked.
	#standing(producer: Producer | undefined, verdict: DropRun): DropRun[] {
		if (!producer || verdict.maxAge === undefined) return [verdict];
		const retryable = this.#unfilled(producer, verdict);
		return runGaps(retryable, verdict.start, verdict.end).map((run) => ({ ...verdict, ...run }));
	}

	// The lowest key a fill could still bring this reader (`passed`, beside the `floor` it walked
	// from): its hand-out floor, or its read floor `read` where higher, raised past every key above it
	// that media time puts past the widest budget (see #staleByMedia), each judged by its own reach as
	// the track holds it now, so a reader that walked here judges no key otherwise than one that did
	// not. That floor holds below a cached group no range covers, and an arrival read never raises its
	// key cursor, so without this its fill verdicts since the join pile up and are judged again on
	// every change. A scale-less track has no media time, so its floor stays.
	//
	// The walk goes piece by piece, each a run of keys judged by the same reach: a cached group alone,
	// or the keys up to the next group cached or gone, skipping what was handed out. So it costs what
	// the cache holds, never the history since the join. It keeps steps to resume from, popped by what
	// moves a reach under them: a wider budget or an edge moved back, and a group the timeline lost or
	// gained below them (see `TrackState.lost`). A new first frame can only tighten
	// the bound for keys already passed. Steps merge as a skew binary counter
	// does, so they number the log of the pieces walked, and a pop walks again at most about twice what
	// it took back.
	#pastBudget(drift: Drift, read: bigint): { floor: bigint; passed: bigint } {
		const delivered = this.#delivered;
		// Below the read floor nothing is read, so the walk never visits the history a join left below it.
		const floor = max(delivered.runEnd(0n) ?? 0n, read);
		const producer = this.#state.producer;
		const edge = this.#arrivals ? undefined : drift.presentation;
		if (!producer || edge === undefined) {
			// Nothing pops the steps meanwhile, and the changes that would are not kept for later.
			this.#passed = undefined;
			return { floor, passed: floor };
		}
		const widest = drift.budget.widest();
		const coverage = this.#coverage();
		let passed = this.#passed;
		if (
			passed?.producer !== producer ||
			floor < passed.floor ||
			passed.end !== drift.end ||
			passed.removals !== delivered.removals ||
			!sameCoverage(passed.coverage, coverage)
		) {
			passed = {
				producer,
				floor,
				coverage,
				end: drift.end,
				removals: delivered.removals,
				steps: [],
			};
			this.#passed = passed;
		}
		passed.floor = floor;
		const steps = passed.steps;
		const timeline = this.#state.timeline;
		const moved = this.#movedFrom(floor);
		while (steps.length > 0) {
			const top = steps[steps.length - 1];
			if (top.key <= moved && top.key <= edge.key && edge.at - top.reach >= widest) break;
			steps.pop();
		}
		let below = 0;
		while (below < steps.length && steps[below].key <= floor) below++;
		if (below > 0) steps.splice(0, below);

		const departed = departedOf(producer);
		const stamps = stampsOf(producer);
		let at = max(steps[steps.length - 1]?.key ?? floor, floor);
		let reach = steps[steps.length - 1]?.reach ?? Number.NEGATIVE_INFINITY;
		for (;;) {
			at = delivered.runEnd(at) ?? at;
			if (at >= edge.key) return { floor, passed: at };
			// No fill is asked outside the window, so the walk seeks to its next range.
			if (!this.#fetch && !this.#window.contains(at)) {
				const next = this.#window.next(at);
				if (next === undefined) return { floor, passed: at };
				at = next;
				continue;
			}
			const here = this.#reach(at, drift.end);
			if (here === undefined || edge.at - here < widest) return { floor, passed: at };
			// The keys sharing its reach: a cached group alone, else up to the next group cached or gone.
			const index = lowerBound(timeline, at);
			let next = timeline[index]?.start === at ? at + 1n : (timeline[index]?.start ?? edge.key);
			const stamp = stamps[lowerBound(stamps, at + 1n)];
			if (stamp && stamp.start < next) next = stamp.start;
			const gone = departed[lowerBound(departed, at + 1n)];
			if (gone && gone.start < next) next = gone.start;
			reach = Math.max(reach, here);
			steps.push({ key: min(next, edge.key), reach, pieces: 1 });
			// Three steps of a size merge the lower two, so the newest stay fine.
			for (let i = steps.length - 1; i >= 2; i -= 2) {
				const [low, mid, high] = [steps[i - 2], steps[i - 1], steps[i]];
				if (low.pieces !== mid.pieces || mid.pieces !== high.pieces) break;
				steps.splice(i - 2, 2, { key: mid.key, reach: mid.reach, pieces: low.pieces + mid.pieces });
			}
			at = min(next, edge.key);
		}
	}

	// The lowest key above `floor` whose reach the groups the timeline lost or gained since the last
	// probe may have moved: from the group below the lowest one that #after would count, which it may
	// have bounded too, up to the next group cached, below which a group gone may have shadowed another.
	// Unbounded when none.
	#movedFrom(floor: bigint): bigint {
		const timeline = this.#state.timeline;
		for (const run of this.#state.lost ?? []) {
			// Only the keys below the next group cached move, and below the floor none matter.
			if ((timeline[lowerBound(timeline, run.end)]?.start ?? UNBOUNDED) <= floor) continue;
			let i = lowerBound(timeline, run.start) - 1;
			while (i >= 0 && (failedGroup(timeline[i]) || hooks.groupMinimum(timeline[i]) === undefined)) i--;
			return i < 0 ? 0n : timeline[i].start;
		}
		return UNBOUNDED;
	}

	// One past the history a fill may answer for this reader: its received edge, raised past the
	// newest group an IETF source reported and past a drop the track's own publisher made above its
	// newest group. The feed never lands a group below the start its publisher declared, so a read
	// that ends asks for those without waiting for one above them, which a quiet track may never send.
	// Only fills judge from it: a reader's exhaustion (see #accounts) still waits on
	// the keys below that drop while nobody answers them. Mirrors the Rust `newest` bound of
	// `Misses::judge`.
	#fillHorizon(producer: Producer): bigint {
		const edge = max(this.#state.received.peek(), (fillEdge(producer) ?? -1n) + 1n);
		const quiet = this.#window.end() === undefined ? undefined : this.#fillsBelow(producer);
		return max(max(edge, quiet ?? edge), ownDroppedEdge(producer) ?? edge);
	}

	// The start below which only a fill delivers to this received copy, where this reader asks one for
	// anything there: the one its publisher declared. Mirrors the Rust `TrackState::fills_below`.
	#fillsBelow(producer: Producer): bigint | undefined {
		const feed = vouchedFeed(producer);
		if (typeof feed !== "bigint") return undefined;
		const unasked = unaskedRuns(producer, this.#window.start(), this.#window.budget());
		return unasked.length === 0 || runGaps(unasked, 0n, feed).length > 0 ? feed : undefined;
	}

	// Whether this received copy has yet to ask a fill for a key of `[start, end)` it would ask for: a
	// fill asks only for holes below the horizon, so until a group lands above them it says nothing of
	// these. The first to land, a drop, or the track's end wakes the read. Mirrors that part of the
	// Rust `Subscriber::owes`.
	#yetToAsk(start: bigint, end: bigint): boolean {
		const producer = this.#state.producer;
		if (!producer || !receivedCopy(producer) || this.#state.closed.peek() !== undefined) return false;
		const unasked = unaskedRuns(producer, this.#window.start(), this.#window.budget());
		const drops = this.#state.drops;
		const missable = this.#window.missable(
			max(start, this.#fillHorizon(producer)),
			min(end, this.#finalKey() ?? end),
		);
		const runs = unasked.length === 0 ? missable : subtractRuns([...missable], unasked);
		return firstOpen(runs, (key) => holeEnd(drops, key, true)) !== undefined;
	}

	// Whether an ordered read here waits on a time start below `end`, which is not placed yet, so no
	// group it covers is asked of a fill. Mirrors the Rust `Cursor::awaits_time`.
	#awaitsTime(end: bigint, drift: Drift): boolean {
		const producer = this.#state.producer;
		// A local copy's publisher places nothing more until it writes, which owes this reader nothing.
		if (!producer || !receivedCopy(producer) || this.#settle()) return false;
		return this.#waitTimeStart(max(this.#cursor.peek().start, this.#nextKey), end, drift);
	}

	// Take what changed since the last probe as unjudged again: every key once the terms it
	// was judged under change, else the drop runs changed or forgotten, the groups the timeline
	// lost or gained with the gaps they bound, and what the received edge rose over, which
	// arrives live no more.
	#reopen(producer: Producer, fills: FillState, budget: Budget, coverage: Coverage): void {
		if (this.#staleGivenUp.size > 0) this.#rejudgeStaleGivenUp(budget);
		const state = this.#state;
		const at = this.#judgedAt;
		const edge = this.#fillHorizon(producer);
		const opened = fills.servingChanged.peek();
		const removed = at && state.drops.removedSince(at.drops);
		if (
			!at ||
			!removed ||
			!state.lost ||
			at.producer !== producer ||
			!budget.equals(at.budget) ||
			!sameCoverage(at.coverage, coverage) ||
			at.opened !== opened
		) {
			this.#unjudged = [{ start: 0n, end: UNBOUNDED }];
		} else {
			for (const run of [...removed, ...state.drops.since(at.drops)])
				insertRun(this.#unjudged, run.start, run.end);
			// A group lost or gained was or is the successor the gap below it is judged by, back to
			// the group below that #after would count.
			const timeline = state.timeline;
			const info = state.info.peek();
			const scaleless = info !== undefined && info.timescale == null;
			for (const run of state.lost) {
				let i = lowerBound(timeline, run.start) - 1;
				while (
					i >= 0 &&
					(failedGroup(timeline[i]) || (!scaleless && hooks.groupMinimum(timeline[i]) === undefined))
				)
					i--;
				insertRun(this.#unjudged, i < 0 ? 0n : timeline[i].start + 1n, run.end);
			}
			if (edge > at.edge) insertRun(this.#unjudged, at.edge, edge);
		}
		state.lost = [];
		this.#judgedAt = {
			producer,
			budget,
			coverage,
			opened,
			drops: state.drops.revision,
			edge,
		};
	}

	// The received stale runs that do not settle this reader whole under `budget` and `coverage`,
	// lowest first. While the terms hold, only what changed since is judged again: a run the
	// track replaced or forgot leaves the memo, and the runs the change left are judged anew, so a
	// drop costs the memo the runs it touches. Once the set no longer remembers what it removed
	// that far back, the memo is rebuilt, at most once per a live set's worth of removals. Mirrors the Rust
	// `Misses::unknown`.
	#unknownRuns(budget: Budget, coverage: Coverage): readonly DropRun[] {
		const { drops } = this.#state;
		const unsettled = (run: DropRun) => (settles(run, budget, coverage) ? undefined : run);
		const memo = this.#unknown;
		const removed =
			memo &&
			budget.equals(memo.budget) &&
			sameCoverage(memo.coverage, coverage) &&
			drops.removedSince(memo.drops);
		if (memo && removed) {
			if (memo.drops === drops.revision) return memo.runs;
			// Updated in place: its one caller is done with the last answer.
			const runs = memo.runs;
			for (const gone of removed) {
				const from = runsFrom(runs, gone.start);
				let to = from;
				while (to < runs.length && runs[to].start < gone.end) to++;
				runs.splice(from, to - from);
			}
			for (const changed of drops.since(memo.drops)) {
				for (const run of drops.overlapping(changed.start, changed.end)) {
					const at = runsFrom(runs, run.start);
					const prefix = unsettled(run);
					if (prefix && runs[at]?.start !== run.start) runs.splice(at, 0, prefix);
				}
			}
			memo.drops = drops.revision;
			return runs;
		}
		const runs: DropRun[] = [];
		for (const run of drops.all) {
			const prefix = unsettled(run);
			if (prefix) runs.push(prefix);
		}
		this.#unknown = { drops: drops.revision, budget, coverage, runs };
		return runs;
	}

	// Whether this reader's pick of cached group `key` let it go: a read takes a group held from before it
	// asked only while the max age keeps it fresh, and one that lapsed with no feed to judge it leaves the
	// cache, so the read finds a miss and asks upstream, as it would had the cache never held it. Mirrors
	// the Rust `Subscriber::poll_peek_group`.
	#expires(key: bigint): boolean {
		const producer = this.#state.producer;
		const opened = this.#state.opened;
		if (!producer || !opened) return false;
		return expireUnfed(producer, key, opened);
	}

	// Ask a fill for a fetch's group at once, written yet or not, as the Rust `fetch_group` queues
	// one; a group the live feed writes meanwhile answers it. `false` with no handler to ask;
	// `"pending"` until a handler opens or the track is accepted.
	#askFetch(key: bigint, cached = false): boolean | "pending" {
		const producer = this.#state.producer;
		if (!producer) return false;
		const known = this.#state.info.peek() !== undefined || this.#state.closed.peek() !== undefined;
		if (!known && !fillsOf(producer).serving) return "pending";
		if (cachedHolds(producer, key) && !this.#expires(key)) return true;
		// Let the receive path report a known drop or skip without opening another fill.
		const hole = this.#state.drops.at(key);
		if (hole && hole.reason !== "old") return true;
		if (cached) return false;
		// Joins a fill already bringing it, handler or not; asks a new one only while one is open.
		const asked = fillsOf(producer).ask(key, key + 1n, this.#askerOf());
		if (asked.length === 0) return false;
		insertRun(this.#asked, key, key + 1n);
		return true;
	}

	// The lowest group a fill still brings this reader, asking for what it misses first.
	#filling(): bigint | undefined {
		const producer = this.#state.producer;
		if (this.#resume || !producer) return undefined;
		const fills = fillsOf(producer);
		if (!fills.serving && !fills.active) return undefined;
		const drift = this.#drift();
		return this.#askFills(this.#cursor.peek().start, UNBOUNDED, drift);
	}

	// `[start, end)` cut below each live group the cache let go of inside it: a group that landed
	// late bounds the keys below it by its own arrival, so each piece shares one successor and its
	// newest key judges it. A cached group inside that can be a successor cuts below it, and one with an
	// explicit end, whose head a fill may still be bringing, is a piece of its own, judged by that end,
	// which bounds none of the keys around it. One piece when none lies inside. Mirrors the Rust
	// `TrackState::split_at_departed` and `Misses::stretches`.
	#splitRun(start: bigint, end: bigint, drift: Drift): Run[] {
		const cuts = new Set<bigint>();
		const producer = this.#state.producer;
		if (producer && !this.#arrivals) {
			const stamps = stampsOf(producer);
			for (let i = lowerBound(stamps, start + 1n); i < stamps.length && stamps[i].start < end; i++) {
				if (drift.end !== undefined && stamps[i].start >= drift.end) break;
				if (stamps[i].from !== "held") cuts.add(stamps[i].start);
			}
			const departed = departedOf(producer);
			for (let i = lowerBound(departed, start + 1n); i < departed.length && departed[i].start < end; i++) {
				const gone = departed[i].start;
				if (drift.end !== undefined && gone >= drift.end) break;
				cuts.add(gone);
			}
		}
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, start); i < timeline.length && timeline[i].start < end; i++) {
			const group = timeline[i];
			const held = group.start;
			// A failed group bounds nothing below it, though an explicit end
			// still judges the group itself.
			if (!failedGroup(group) && held > start) cuts.add(held);
			if (group.end !== undefined) {
				if (held > start) cuts.add(held);
				if (held + 1n < end) cuts.add(held + 1n);
			}
		}
		const pieces: Run[] = [];
		let from = start;
		for (const cut of [...cuts].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))) {
			pieces.push({ start: from, end: cut });
			from = cut;
		}
		pieces.push({ start: from, end });
		return pieces;
	}

	// Ask a fill for the missed run `[start, end)`, but for each stretch under one budget, cut below
	// each group the cache let go of, whose newest group is stale: what was never asked, and again
	// what was asked but is missed again. A stale stretch goes in `old` instead, as the Rust
	// `Misses::judge` gives it up: nothing else accounts for it, so a wire publisher would never name
	// it and its subscriber would wait on it past the track's end. With no handler, a publisher's own
	// track accounts only for the history it produced, since it may still create the rest.
	#askMiss(start: bigint, end: bigint, drift: Drift, asker: Asker, old: DropRun[]): void {
		const producer = this.#state.producer as Producer;
		const whole = fillsOf(producer).serving || !ownPublisher(producer);
		for (const [stretch] of drift.budget.runs(start, end)) {
			for (const run of this.#splitRun(stretch.start, stretch.end, drift)) {
				const retryable = this.#unfilled(producer, run);
				for (const retry of retryable) this.#askRun(retry.start, retry.end, asker);
				for (const open of runGaps(retryable, run.start, run.end)) {
					if (!this.#driftedAt(open.end - 1n, drift)) {
						this.#askRun(open.start, open.end, asker);
						continue;
					}
					const hole = staleHole(namedFor(drift, open.start, "budget"));
					const made = whole ? [open] : produced(producer, open.start, open.end);
					for (const gone of made) old.push({ ...gone, ...hole });
					// A wire fetch is answered for what was never produced too: refused, as when a fresh
					// stale run is judged.
					if (!this.#wireFetch) continue;
					for (const never of runGaps(made, open.start, open.end))
						this.#askRun(never.start, never.end, asker);
				}
			}
		}
	}

	// Ask a fill for the missed run `[start, end)`: what was never asked, and again what was asked
	// but is missed again.
	#askRun(start: bigint, end: bigint, asker: Asker): void {
		const producer = this.#state.producer as Producer;
		const fills = fillsOf(producer);
		// With no handler, join outstanding fills and refuse the rest, as the Rust `FillState::join`
		// finds it unfillable: all of it on a received copy, and on a source only the history it
		// produced, unless a wire fetch judges up to its own edge.
		if (!fills.serving) {
			const received = !ownPublisher(producer);
			const settled = this.#wireFetch || received ? [{ start, end }] : produced(producer, start, end);
			// A taken fill may have lost a failed answer since the last ask. With no
			// handler, ask only joins fills that still owe these keys.
			const joined = fills.ask(start, end, asker);
			for (const run of joined) insertRun(this.#asked, run.start, run.end);
			let skipped = settled.flatMap((run) => runGaps(joined, run.start, run.end));
			if (received) {
				// What the live feed may still deliver is refused only once it stops waiting for it, as
				// the Rust `Misses::settle` defers it: unjudged until then.
				const awaited: Run[] = [];
				for (const run of unfedRuns(producer, start, end)) {
					insertRun(awaited, run.start, run.end);
					insertRun(this.#deferred, run.start, run.end);
					if (run.folds !== undefined) this.#wakeAt(run.folds.since(Instant.ZERO).asNanos());
				}
				skipped = skipped.flatMap((run) => runGaps(awaited, run.start, run.end));
			}
			for (const run of skipped) {
				insertRun(this.#givenUp, run.start, run.end);
				asker.refuse(run.start, run.end, new StreamError(StreamCode.NotFound, { message: "group not found" }));
			}
			if (skipped.length > 0) this.#fillsMoved(skipped);
			return;
		}
		// Asked before and missed again, unless a fill still brings it.
		const again = intersect(this.#asked, start, end).flatMap((run) =>
			runGaps([...fills.covered(run.start, run.end, asker)], run.start, run.end),
		);
		// Only what a fill took counts as asked.
		for (const gap of runGaps(this.#asked, start, end)) {
			for (const run of fills.ask(gap.start, gap.end, asker)) insertRun(this.#asked, run.start, run.end);
		}
		// An answer that failed is still cached, failed, and given up: asking again would repeat a
		// source's failure without end. One evicted before this reader took it is asked again however
		// often. Mirrors the Rust `Misses::next_filled`.
		const failed: Run[] = [];
		for (const run of again) {
			for (const key of cachedIn(producer, run.start, run.end)) {
				if (!cachedHolds(producer, key)) insertRun(failed, key, key + 1n);
			}
			for (const lost of runGaps(failed, run.start, run.end)) fills.ask(lost.start, lost.end, asker);
		}
		for (const run of failed) {
			insertRun(this.#givenUp, run.start, run.end);
			asker.refuse(run.start, run.end, new StreamError(StreamCode.NotFound, { message: "fill answer failed" }));
		}
		if (failed.length > 0) this.#fillsMoved(failed);
	}

	// Whether `group` is one this reader hands out only from its first frame, which it lacks: the
	// window is bounded, so it reads whole groups as a fetch would, or a wire publisher reads it
	// whole from the frame it serves. Mirrors the Rust
	// `Cursor::lacks_head`, a fetch's `poll_fetch_cached` frame bounds, and `position_group`.
	#lacksHead(group: GroupConsumer): boolean {
		const whole = this.#whole?.(group.start);
		if (whole !== undefined) return hooks.groupFirstFrame(group) > whole;
		return this.#window.end() !== undefined && hooks.groupFirstFrame(group) > 0;
	}

	// Ask a fill for the head of group `key` once, as a fetch from frame 0 would, unless one
	// is already out. Returns whether one still owes it; false once it is given up, as with no
	// handler to ask, or a fill that ended without a copy from frame 0 (dropped, or closed
	// unanswered), which refuses it to this reader as a miss no fill can serve. Mirrors the Rust
	// `Cursor::ask_head` and `give_up_heads`.
	#askHead(key: bigint): boolean {
		const end = key + 1n;
		if (dropAt(this.#state.refused.peek(), key) || runGaps(this.#givenUp, key, end).length === 0) return false;
		const producer = this.#state.producer;
		if (!producer) return false;
		const fills = fillsOf(producer);
		const asker = this.#askerOf();
		if (!fills.covered(key, end, asker).next().done) return true;
		if (runGaps(this.#heads, key, end).length > 0 && fills.ask(key, end, asker).length > 0) {
			insertRun(this.#heads, key, end);
			return true;
		}
		// A head the reader found missing belonged to a group that existed.
		asker.refuse(key, end, new StreamError(StreamCode.NotFound, { message: `group ${key} has no head` }));
		return false;
	}

	// Whether a held group waits on the local cap rising: one past it may still be read. A
	// group outside the window alone never holds a finished track open.
	#parked(groups: readonly GroupConsumer[]): boolean {
		const cap = this.#local.end;
		return cap !== undefined && (groups.at(-1)?.start ?? -1n) >= cap;
	}

	// Whether a held group from `from` on may still start, and so settle a time anchor the window
	// waits on, which a reached end does not decide: until it starts or the track closes, as
	// {@link Holdings.complete} says, the window may still take it in.
	#starting(groups: readonly GroupConsumer[], from = 0n): boolean {
		if (this.#window.settled || this.#state.closed.peek() !== undefined) return false;
		return groups.some((group) => group.start >= from && !hooks.groupStarted(group));
	}

	// Take the group at `index` off the ordered buffer, closing the out-of-range ones below it,
	// which sequence order passes for good.
	#pass(groups: GroupConsumer[], index: number): void {
		const [group] = groups.splice(index, 1);
		for (const passed of groups.splice(0, index)) passed.close();
		this.#nextKey = group.start + 1n;
		this.#judge(group.start, this.#nextKey);
	}

	// Whether this read ends because its bounded window has nothing left to deliver; see
	// {@link #drained}. A wire publisher's reader never ends there.
	#exhausted(): boolean {
		if (this.#parks) return false;
		const ordered = this.#mode === "ordered";
		if (this.#resume) return this.#resume.exhausted(this.#delivered, ordered);
		return this.#drained(ordered);
	}

	// Whether a bounded window has nothing left to deliver: every group in its ranges was handed
	// out or is accounted for (see #accounts). Mirrors the Rust `Cursor::is_exhausted`.
	#drained(ordered: boolean): boolean {
		const end = this.#window.end();
		if (end === undefined || this.#awaitsTimeAnswer()) return false;
		const gaps = this.#window
			.runs(this.#window.floor() ?? 0n, end)
			.flatMap((run) => [...this.#delivered.gaps(run.start, run.end)]);
		return this.#accounts(gaps, ordered);
	}

	// Whether this reader accounts for every key of `gaps` it did not hand out itself: each was
	// dropped, or never will be, as one skipped as stale, one below where the feed started, or a
	// hole the feed no longer owes, or lies outside its window, which it never reads. An open
	// window, or one with a fill still out, accounts for nothing yet, and a key the local floor or
	// cap keeps out stays owed, since the reader may move them again, until the track proves it
	// gone: one the feed no longer owes and nothing proves is asked of a fill (see #askKeptOut).
	// A local producer may still create any group it did not skip, so only an `ordered` read,
	// which hands out the group it created above a hole before any created later below, passes
	// that hole. Mirrors the Rust `Cursor::accounts`.
	#accounts(gaps: readonly Run[], ordered: boolean): boolean {
		const end = this.#window.end();
		if (end === undefined) return false;
		// A fill still owes a group it reads.
		if (this.#askFills(this.#window.floor() ?? 0n, end) !== undefined) return false;
		const held = this.#buffered();
		const cursor = this.#cursor.peek();
		const producer = this.#state.producer;
		const received = max(this.#state.received.peek(), ((producer && fillEdge(producer)) ?? -1n) + 1n);
		const scoped = producer ? scopedDrops(producer) : [];
		const local = producer !== undefined && !wireFed(producer);
		// A received stale run that does not settle this reader is unknown to it (see `settles`):
		// the reader still wants those groups, however the feed accounted for them.
		const drift = this.#drift();
		const budget = drift.budget;
		const coverage = this.#coverage();
		const { drops: all } = this.#state;
		const refusalFeed = this.#refusalFeed();
		const unproven: Run[] = [];
		// On a wire copy those below a time start placed before every group are accounted for: its
		// publisher answered that none is left there (see `containingReceived`).
		const wire = producer !== undefined && receivedCopy(producer) && !this.#state.dropsAnchors.peek();
		const lacking = gaps
			.flatMap(({ start, end: until }) =>
				wire ? this.#window.missable(start, min(until, end)) : this.#window.runs(start, min(until, end)),
			)
			.flatMap((gap) => [...this.#delivered.gaps(gap.start, gap.end)]);
		for (const gap of lacking) {
			if (refusalFeed && this.#ageRefusals(refusalFeed, gap.start, gap.end, drift)) return false;
			// Each run judged from where it meets the gap, as the reader would read it.
			const own = this.#confirmedRefusals(gap.start, gap.end, refusalFeed);
			const drops = givenUp(all, own, gap.start, gap.end, budget, coverage);
			const unknown = [...all.overlapping(gap.start, gap.end), ...intersect(own, gap.start, gap.end)].flatMap(
				(run) => runGaps(drops, max(run.start, gap.start), min(run.end, gap.end)),
			);
			// So does one it judged before the track forgot it, which #askFills asks for no more.
			const adopted = intersectDrops(this.#adopted, gap.start, gap.end).flatMap((run) =>
				settled(run, budget, coverage),
			);
			// A miss this reader gave up on is never wanted again.
			const opens = runGaps(drops, gap.start, gap.end)
				.flatMap((run) => runGaps(adopted, run.start, run.end))
				.flatMap((run) => runGaps(this.#givenUp, run.start, run.end))
				.flatMap((run) => (producer ? outsideSpans(producer, run.start, run.end) : [run]));
			for (const open of opens) {
				if (unknown.some((run) => run.start < open.end && open.start < run.end)) return false;
				// Cached under the local floor, which lowering offers again, unless a key-order read
				// already passed it: an ordered take let go of it, so it is not held.
				const under = { start: max(open.start, this.#nextKey), end: min(open.end, cursor.start) };
				if (producer && under.start < under.end && cachedIn(producer, under.start, under.end).length > 0)
					return false;
				// Not received yet, so it may still arrive.
				if (open.end > received && runGaps(scoped, max(open.start, received), open.end).length) return false;
				// Held, so a read still hands it out, skips it, or waits for the cap to rise.
				const index = lowerBound(held, open.start);
				if (held[index] && held[index].start < open.end) return false;
				const owed = producer && owedGroup(producer, open.start, open.end);
				if (owed) {
					if (owed.folds !== undefined) this.#wakeAt(owed.folds.since(Instant.ZERO).asNanos());
					return false;
				}
				// A received copy with no handler defers a miss the feed may still deliver, even below its
				// declared start (see #askRun), so a bounded read waits it out too.
				if (producer && !ownPublisher(producer) && !fillsOf(producer).serving) {
					for (const run of unfedRuns(producer, open.start, open.end)) {
						if (run.folds !== undefined) this.#wakeAt(run.folds.since(Instant.ZERO).asNanos());
						return false;
					}
				}
				// A local producer may still create a key this reader reads.
				const read = { start: max(open.start, cursor.start), end: min(open.end, cursor.end ?? UNBOUNDED) };
				if (local && !ordered && read.start < read.end) return false;
				// One the cursor keeps out is unknown to it once the feed no longer waits for it,
				// however the track came to forget it.
				for (const out of runGaps([read], open.start, open.end)) {
					// A local producer's ledger may still wait for it, as a wire feed's owes it above.
					for (const awaited of local && producer ? awaitedRuns(producer, out.start, out.end) : []) {
						if (awaited.folds !== undefined) this.#wakeAt(awaited.folds.since(Instant.ZERO).asNanos());
						return false;
					}
					insertRun(unproven, out.start, out.end);
				}
			}
		}
		return this.#askKeptOut(unproven);
	}

	// Whether nothing of `unproven`, the kept-out keys #accounts found nothing to prove, is still
	// owed. The rest is asked of a fill once, as for any key the cache cannot answer: its upstream's
	// skip accounts for it, and a group it brings stays owed, held. One no fill takes, or that a
	// fill refused or ended without proving, is given up, as a read under a lowered floor or raised
	// cap would give it up. A key the track proved and later forgot, as its expiry window does, is
	// asked again. Mirrors the Rust `Cursor::ask_kept_out`.
	#askKeptOut(unproven: Run[]): boolean {
		if (unproven.length === 0 && !this.#keptOut) return true;
		this.#keptOut ??= this.#keptOutOf();
		return this.#askUnproven(this.#keptOut, unproven).length === 0;
	}

	// Ask `kept`'s fills for the keys of `unproven` it has not asked yet, withdrawing what it no
	// longer wants, and return the keys still out: the rest is given up.
	#askUnproven(kept: KeptOut, unproven: Run[]): Run[] {
		const producer = this.#state.producer;
		if (!producer) return [];
		const fills = fillsOf(producer);
		const drift = this.#drift();
		// A wider budget asks again what a narrower one gave up as stale.
		const stale = kept.stale.length;
		kept.stale = kept.stale.filter((run) =>
			drift.budget.runs(run.start, run.end).every(([, budget]) => budget <= run.budget),
		);
		// What was proved since leaves what was asked, so a key forgotten again asks afresh.
		const moved =
			stale !== kept.stale.length ||
			unproven.length !== kept.unproven.length ||
			unproven.some((run, i) => run.start !== kept.unproven[i].start || run.end !== kept.unproven[i].end);
		kept.asked = unproven.flatMap((run) => intersect(kept.asked, run.start, run.end));
		kept.unproven = unproven;
		// A fill nobody wants any more is withdrawn.
		if (moved) fills.moved(kept.asker);
		// A stretch under one budget, cut below each group the cache let go of, whose newest group is
		// stale under it is given up whole: unasked, or withdrawn from the fill still out for it, as
		// `#askFills` gives up an owed run.
		const giveUp = (run: Run, budget: number) => {
			kept.asked = removeRun(kept.asked, run.start, run.end);
			insertStale(kept.stale, run.start, run.end, budget);
			fills.moved(kept.asker, run.start, run.end);
		};
		for (const run of unproven) {
			for (const gap of runGaps(keptDone(kept), run.start, run.end)) {
				for (const [stretch, budget] of drift.budget.runs(gap.start, gap.end)) {
					for (const part of this.#splitRun(stretch.start, stretch.end, drift)) {
						if (this.#driftedAt(part.end - 1n, drift, true)) {
							giveUp(part, budget);
							continue;
						}
						for (const asked of fills.ask(part.start, part.end, kept.asker))
							insertRun(kept.asked, asked.start, asked.end);
					}
				}
			}
		}
		const out: Run[] = [];
		for (const run of unproven) {
			for (const covered of [...fills.covered(run.start, run.end, kept.asker)]) {
				for (const [stretch, budget] of drift.budget.runs(covered.start, covered.end)) {
					for (const part of this.#splitRun(stretch.start, stretch.end, drift)) {
						if (this.#driftedAt(part.end - 1n, drift, true)) giveUp(part, budget);
						else insertRun(out, part.start, part.end);
					}
				}
			}
		}
		return out;
	}

	// The end of this read: nothing reads the kept-out keys now, so their fills are withdrawn, and a
	// read polled again asks anew. Mirrors the Rust cursor dropping `kept_out` as its feed ends.
	#done(): Recv {
		this.#withdraw(this.#keptOut);
		this.#withdraw(this.#bounding);
		return { kind: "done" };
	}

	// How a read of a released track whose history is still served ends, once no fill below where it
	// was cut owes it a group: cleanly if it reads only below the cut, by its ranges or its local cap
	// (see {@link withRange}), else as the cut ended the track. A fetch ends cleanly either way, so
	// it finds its group `NotFound`, as the Rust fetch past the track's limit does. Undefined for any
	// other track. Mirrors the Rust `Cursor::end_read`.
	#cutEnd(): Recv | undefined {
		const producer = this.#state.producer;
		const cut = producer && hooks.trackCut(producer);
		if (!cut) return undefined;
		const end = this.#cursor.peek().end;
		const read = this.#state.update.peek();
		if (
			cut.error === undefined ||
			this.#fetch !== undefined ||
			(end !== undefined && end <= cut.edge) ||
			below(read?.ranges ?? [], read?.placed, cut.edge)
		)
			return this.#done();
		return { kind: "error", error: cut.error };
	}

	// Let go of the kept-out keys asked about, withdrawing the fills nobody else waits on, once what
	// this reader reads moved: what is still owed is found and asked again once the read would
	// otherwise end, and a window no longer bounded owes none. Mirrors the Rust
	// `Cursor::let_go_kept_out`.
	#letGoKeptOut(): void {
		this.#withdraw(this.#keptOut);
		this.#withdraw(this.#routedOut);
		this.#withdraw(this.#bounding);
	}

	// Forget what `kept` asked about, withdrawing the fills nobody else waits on.
	#withdraw(kept: KeptOut | undefined): void {
		const producer = this.#state.producer;
		if (!kept || !producer) return;
		kept.unproven = [];
		kept.asked = [];
		kept.stale = [];
		fillsOf(producer).moved(kept.asker);
	}

	// The parts of `runs` the cache holds nothing for and the feed no longer waits for, waking this
	// reader when the next gap it waits for folds: what a fill may be asked, as the Rust
	// `Misses::judge` asks a miss.
	#unfed(producer: Producer, runs: readonly Run[]): Run[] {
		const unfed: Run[] = [];
		for (const run of runs) {
			const fed: Run[] = cachedIn(producer, run.start, run.end).map((key) => ({ start: key, end: key + 1n }));
			for (const awaited of awaitedRuns(producer, run.start, run.end)) {
				if (awaited.folds !== undefined) this.#wakeAt(awaited.folds.since(Instant.ZERO).asNanos());
				insertRun(fed, awaited.start, awaited.end);
			}
			for (const gap of runGaps(fed, run.start, run.end)) insertRun(unfed, gap.start, gap.end);
		}
		return unfed;
	}

	// A `KeptOut` whose asker wants only the keys it was asked about last that it has not given up
	// as stale, and whose refusal wakes the read to give them up.
	#keptOutOf(): KeptOut {
		const main = this.#askerOf();
		const kept: KeptOut = {
			asker: {
				wants: (start, end) =>
					intersect(kept.unproven, start, end).flatMap((run) => runGaps(kept.stale, run.start, run.end)),
				priority: () => main.priority(),
				order: () => main.order(),
				refuse: () => this.#fillMoves.update((moves) => moves + 1),
			},
			unproven: [],
			asked: [],
			stale: [],
		};
		this.#state.keptOut.push(kept.asker);
		return kept;
	}

	static {
		makeSubscriber = (name, state) => new Subscriber(name, state);
		// A sink reads its producer's verdict; a logical track's reader holds its own.
		hooks.trackAbsent = (track) => {
			if (!(track instanceof Subscriber)) return absentOf(track);
			const producer = track.#state.producer;
			return producer ? absentOf(producer) : track.#state.absent;
		};
		hooks.subscriberEnd = (subscriber) =>
			subscriber.#resume ? subscriber.#resume.end() : subscriber.#state.end.peek()?.at;
		hooks.subscriberHoldings = (subscriber) => subscriber.#holdings();
		hooks.askSubscriber = (subscriber, ask) => {
			if (subscriber.#resume) subscriber.#resume.ask(ask);
			else if (subscriber.#state.producer) hooks.askProducer(subscriber.#state.producer, ask);
		};
		hooks.skippedBelow = (subscriber, key) =>
			subscriber.#resume ? subscriber.#resume.skippedBelow(key) : skippedBelow(subscriber.#state, key);
		hooks.knowsEdge = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.knowsEdge();
			const producer = subscriber.#state.producer;
			return !producer || knowsEdge(producer);
		};
		hooks.vouchesEdge = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.vouchesEdge();
			const producer = subscriber.#state.producer;
			return !producer || vouchesEdge(producer);
		};
		hooks.sourceStart = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.start();
			// A live join still pending reads every group, so a fill asked below would claim
			// the history it never names. Mirrors the Rust `cursor.sync()` in `poll_start`.
			subscriber.#settle();
			// A live join still waiting to be placed has no start yet, and a start answered before it
			// names none for it for good. A closed track places it at once, as nothing more arrives.
			// Mirrors the Rust `poll_start`.
			if (subscriber.#window.reaching && subscriber.#state.closed.peek() === undefined) return "pending";
			const producer = subscriber.#state.producer;
			const start = producer && sourceStart(producer);
			if (start === "pending") return start;
			const floor = start === undefined ? undefined : max(start, subscriber.#cursor.peek().start);
			// The lowest group a fill brings this reader starts it too, as the Rust `poll_start`
			// has it: a group arriving first must not give up the history being filled below it.
			const filling = subscriber.#filling();
			if (filling === undefined) return floor;
			return floor === undefined ? filling : min(floor, filling);
		};
		hooks.readsSource = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.readsSource();
			const producer = subscriber.#state.producer;
			return producer !== undefined && ownPublisher(producer);
		};
		// Mirrors Rust `TrackState::source_start`. Only the source knows which groups it still
		// holds and which misses a fill handler can restore.
		hooks.sourceRangeStart = (subscriber, range, reach) => {
			if (subscriber.#resume) return subscriber.#resume.sourceRangeStart(range, reach);
			const { start, end } = range;
			const { producer, received, drops } = subscriber.#state;
			if (!producer) return { kind: "at", floor: start };
			const floor = wholeAround(producer, start)?.end ?? start;
			if (end !== undefined && floor >= end) return { kind: "empty" };
			// An earlier START would promise a group containing this time, but every candidate is gone.
			if (reach > floor && drops.covers(0n, reach + 1n)) return { kind: "named", at: reach };
			if (fillsOf(producer).serving) return { kind: "at", floor, first: floor };

			const keys = keysOf(producer);
			let first: bigint | undefined;
			for (let i = keyIndex(keys, floor); i < keys.length; i++) {
				const key = keys[i];
				if (end !== undefined && key >= end) break;
				if (filledAt(producer, key) || !cachedHolds(producer, key)) continue;
				first = key;
				break;
			}
			// Below the first held group (or an end the source has passed), name the first
			// non-skip. A time reaching past every group names misses from its time even on a
			// skip: a lower answer would claim a group contains that time.
			const until = first ?? (end !== undefined && received.peek() > end ? end : undefined);
			if (until !== undefined && reach < until && floor < until) {
				const named = reach > floor ? reach : (holeEnd(drops, floor, false) ?? floor);
				if (named < until) return { kind: "named", at: named };
			}
			return { kind: "at", floor, first };
		};
		hooks.rescanDrops = (subscriber) => {
			subscriber.#dropsSeen = undefined;
			subscriber.#resume?.rescanDrops();
		};
		hooks.placesAsUpstream = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.placesAsUpstream();
			const producer = subscriber.#state.producer;
			return producer !== undefined && receivedCopy(producer) && !subscriber.#state.dropsAnchors.peek();
		};
		hooks.tryRecvGroup = (subscriber, dispositions) => subscriber.#tryRecvGroup(dispositions);
		hooks.superseded = (subscriber, stale, skipped) => {
			subscriber.#onSkip = skipped;
			subscriber.#superseded = stale;
		};
		hooks.parked = (subscriber) => {
			subscriber.#parks = true;
			return subscriber;
		};
		hooks.serves = (subscriber) => {
			// Its live joins may have been placed as a local reader's: see the `cutoff` of its holdings.
			const max = subscriber.#resume ? undefined : subscriber.#window.liveBudget();
			const latest = max === undefined ? undefined : subscriber.#latestGroup();
			const cut =
				max !== undefined && latest !== undefined && subscriber.#holdings().cutoff?.(latest, max) !== undefined;
			subscriber.#session = true;
			subscriber.#joined = undefined;
			if (cut) subscriber.#resolve();
			subscriber.#resume?.serves();
			return hooks.parked(subscriber);
		};
		hooks.limitSkips = (subscriber, max) => {
			const had = subscriber.#maxSkips;
			subscriber.#maxSkips = max;
			return had;
		};
		hooks.joined = (subscriber) => subscriber.#resume?.joined() ?? subscriber.#joined;
		hooks.joinAt = (subscriber, joined) => {
			if (subscriber.#resume) subscriber.#resume.joinAt(joined);
			else if (subscriber.#window.liveBudget() !== undefined) subscriber.#joined = joined;
		};
		hooks.newestKept = (subscriber, start, end, delivered) => {
			if (subscriber.#resume) return subscriber.#resume.newestKept(start, end, delivered);
			if (subscriber.#joined === undefined) return undefined;
			const drift = subscriber.#drift();
			let newest: bigint | undefined;
			for (const { start: key } of subscriber.#buffered()) {
				if (key < start || key < subscriber.#nextKey || (end !== undefined && key >= end)) continue;
				if (newest !== undefined && key <= newest) continue;
				if (delivered.has(key) || subscriber.#delivered.has(key)) continue;
				if (subscriber.#keeps(key) && !subscriber.#givesUp(key, drift)) newest = key;
			}
			return newest;
		};
		hooks.keeps = (subscriber, key) => subscriber.#resume?.keeps(key) ?? subscriber.#keeps(key);
		hooks.fetches = (subscriber, fetches) => {
			// Judged as it registers, as the Rust `Subscription::history` is: a fetch marked again
			// changed, which counts it in the demand.
			const registers = subscriber.#wireFetch === undefined;
			subscriber.#wireFetch = fetches;
			const producer = subscriber.#state.producer;
			if (producer && !subscriber.#resume) apart(producer, subscriber.#state, registers && fetches);
			subscriber.#resume?.fetches(fetches);
		};
		hooks.wholeGroups = (subscriber, frameOf) => {
			subscriber.#whole = frameOf;
			subscriber.#resume?.wholeGroups(frameOf);
			return subscriber;
		};
		// A route copy judged for the logical reader that handed out `delivered`: what the copy
		// handed out itself counts too. A copy that is itself a front judges across its own copies.
		hooks.accountsFor = (subscriber, delivered, gaps, ordered) => {
			if (!subscriber.#resume) return subscriber.#accounts(gaps, ordered);
			const own = subscriber.#delivered;
			const left = gaps.flatMap((gap) => [...own.gaps(gap.start, gap.end)]);
			return subscriber.#resume.accounts(own.union(delivered), left, ordered);
		};
		hooks.skippedIn = (subscriber, start, end) =>
			subscriber.#resume?.skippedIn(start, end) ?? skippedIn(subscriber.#state.drops, start, end);
		hooks.fedIn = (subscriber, start, end) => {
			const serving = subscriber.#resume?.serving();
			return serving ? hooks.fedIn(serving, start, end) : subscriber.#state.drops.fedIn(start, end);
		};
		hooks.skipSource = (subscriber) => subscriber.#resume?.route ?? subscriber.#state.drops;
		hooks.skipsSince = (subscriber, seen, below) => {
			if (subscriber.#resume) return subscriber.#resume.skipsSince(seen, below);
			const drops = subscriber.#state.drops;
			if (seen.revision === drops.revision) return [];
			const changed = seen.revision === 0 ? [{ start: 0n, end: below }] : drops.since(seen.revision);
			seen.revision = drops.revision;
			const out: Run[] = [];
			for (const span of changed) {
				const to = min(span.end, below);
				if (span.start >= to) continue;
				for (const run of drops.overlapping(span.start, to)) {
					if (run.reason === "skip") insertRun(out, max(run.start, span.start), min(run.end, to));
				}
			}
			return out;
		};
		hooks.tryDrop = (subscriber, drain) => subscriber.#tryDrop(drain);
		hooks.fillRuns = (subscriber) =>
			subscriber.#asked.length +
			subscriber.#givenUp.length +
			subscriber.#staleGivenUp.size +
			subscriber.#heads.length +
			subscriber.#adopted.length +
			subscriber.#state.refused.peek().length;
		hooks.fillFloorSteps = (subscriber) => subscriber.#passed?.steps.length ?? 0;
		hooks.fillFloor = (subscriber) => {
			const drift = subscriber.#drift();
			const read = max(subscriber.#cursor.peek().start, subscriber.#nextKey);
			const walked = subscriber.#pastBudget(drift, read).passed;
			const delivered = subscriber.#delivered;
			const edge = drift.presentation;
			let live = max(delivered.runEnd(0n) ?? 0n, read);
			if (edge !== undefined) {
				for (; live < edge.key; live++) {
					if (delivered.has(live) || (!subscriber.#fetch && !subscriber.#window.contains(live))) continue;
					const reach = subscriber.#reach(live, drift.end);
					if (reach === undefined || edge.at - reach < drift.budget.widest()) break;
				}
				while (delivered.has(live)) live++;
			}
			return { walked, live };
		};
		// Mirrors the Rust `Subscriber::ask_unproven`: a copy that is another front's logical track
		// asks its serving copy the same way, one level per nesting.
		hooks.askUnproven = (subscriber, unproven) => {
			if (subscriber.#resume) return subscriber.#resume.askUnproven(unproven);
			const producer = subscriber.#state.producer;
			if (!producer) return [];
			subscriber.#routedOut ??= subscriber.#keptOutOf();
			const unfed = subscriber.#unfed(producer, unproven);
			const out = subscriber.#askUnproven(subscriber.#routedOut, unfed);
			return unfed.flatMap((run) => runGaps(out, run.start, run.end));
		};
		// A reader following route copies leaves its ranges to the serving copy, which resolves
		// their anchors against the groups it holds, then narrows them to its own local bounds.
		hooks.gapHeld = (subscriber, at, end) => subscriber.#gapHeld(at, end);
		hooks.servingRuns = (subscriber, start, end) => {
			const cursor = subscriber.#cursor.peek();
			const from = max(start, cursor.start);
			const to = min(end, cursor.end ?? end);
			return subscriber.#resume?.runs(from, to) ?? subscriber.#window.runs(from, to);
		};
		hooks.servingHolds = (subscriber, key) => {
			const cursor = subscriber.#cursor.peek();
			if (key < cursor.start || (cursor.end !== undefined && key >= cursor.end)) return false;
			if (subscriber.#resume) return subscriber.#resume.window().holds(key);
			subscriber.#settle();
			return subscriber.#window.holds(key);
		};
		hooks.servingEnd = (subscriber) => {
			const cursor = subscriber.#cursor.peek();
			if (!subscriber.#resume) return subscriber.#window.end() === undefined ? undefined : cursor.end;
			const end = subscriber.#resume.servingEnd();
			return end === undefined ? undefined : min(end, cursor.end ?? end);
		};
		hooks.joinStart = (subscriber, placed, budget, vouch) => subscriber.#joinStart(placed, budget, vouch);
		hooks.unasked = (subscriber, start, end, max) => subscriber.#unasked(start, end, max);
		hooks.freshStart = (subscriber, placed, budget, cap) => subscriber.#freshStart(placed, budget, cap);
		hooks.nextSettledDrop = (subscriber, start, end) => subscriber.#nextSettledDrop(start, end);
		hooks.servingStarts = (subscriber, from) => {
			const resumed = subscriber.#resume?.starts(from);
			if (resumed) return resumed;
			subscriber.#settle();
			return subscriber.#window.starts(from);
		};
		hooks.servingResolved = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.resolved();
			subscriber.#settle();
			return subscriber.#window.resolved();
		};
		hooks.servingResolvedKeys = (subscriber, keys) => {
			if (keys.length === 0) return [];
			const resumed = subscriber.#resume?.resolved();
			if (resumed) {
				// A reader following route copies resolves its ranges by position, in key order, so
				// they are built and walked once for every key asked.
				const at = new Map<bigint, number>();
				let index = 0;
				for (const [held] of subscriber.#state.update.entries()) at.set(held, index++);
				return keys.map((key) => {
					const index = at.get(key);
					return index === undefined ? undefined : resumed[index];
				});
			}
			subscriber.#settle();
			return keys.map((key) => subscriber.#window.resolvedKey(key));
		};
		hooks.servingCovering = (subscriber, key) => {
			const resumed = subscriber.#resume?.covering(key);
			if (resumed) {
				// A reader following route copies keys its ranges by position, in key order.
				const keys = [...subscriber.#state.update.entries()].map(([held]) => held);
				return resumed.flatMap(([index, budget]) => {
					const held = keys[Number(index)];
					return held === undefined ? [] : [[held, budget] as [bigint, number]];
				});
			}
			subscriber.#settle();
			return subscriber.#window.covering(key);
		};
		hooks.placements = (subscriber) => subscriber.#resume?.placements ?? subscriber.#state.startChanged;
		hooks.editSubscriber = (subscriber, edit) => subscriber.#edit(edit);
		hooks.restateSubscriber = (subscriber, subscription) => subscriber.#update(subscription, false);
		hooks.preferences = (subscriber) => subscriber.#state.update;
		hooks.resolveRanges = (subscriber, subscription) => {
			const ranges = (subscription.ranges ?? [{}]).map((range, index) => [BigInt(index), range] as const);
			const placed = (key: bigint) => subscription.placed?.get(Number(key));
			return Window.keyed(ranges, subscriber.#latestGroup(), subscriber.#holdings(), placed).resolved();
		};
		hooks.tryNextGroup = (subscriber, floor, admit) => {
			subscriber.#raiseNext(floor);
			return subscriber.#tryNextGroup(admit);
		};
		hooks.peekGroup = (subscriber, ordered, floor) => {
			if (ordered) subscriber.#raiseNext(floor);
			return subscriber.#peekGroup(ordered);
		};
		hooks.forgetPastBudget = (subscriber, delivered, terms, keep) => {
			if (subscriber.#resume) return subscriber.#resume.forgetPast(delivered, terms, keep);
			return subscriber.#forgetPastBudget(delivered, terms, keep);
		};
		hooks.keyAfter = (subscriber, key) => subscriber.#keyAfter(key);
		hooks.refused = (subscriber) => subscriber.#settle() ?? subscriber.#resume?.refused();
		hooks.lowestBuffered = (subscriber, delivered, fresh) =>
			subscriber.#resume
				? subscriber.#resume.lowestBuffered(delivered, fresh)
				: subscriber.#lowestBuffered(delivered, fresh);
		hooks.fold = (subscriber, at) => subscriber.#fold(at);
		hooks.untell = (subscriber, start, end) => {
			if (start >= end) return;
			subscriber.#reported.set(start, end);
			// A copy that is itself a front has copies of its own that reported it.
			subscriber.#resume?.untell(start, end);
		};
		hooks.takeBack = (subscriber, runs) => subscriber.#takeBack(runs);
		hooks.maxAgeBound = (subscriber) =>
			subscriber.#resume ? subscriber.#resume.maxAgeBound() : subscriber.#state.info.peek()?.maxAge?.asMillis();
		hooks.wire = (subscriber) => subscriber.#wireRecord();
		hooks.deliveredRuns = (subscriber) => subscriber.#delivered.runs;
		hooks.reportedRuns = (subscriber) => subscriber.#reported.size;
		hooks.settleIfDropping = (subscriber, key) => {
			if (subscriber.#resume !== undefined ? subscriber.#resumeDropping : subscriber.#dropsSeen !== undefined) {
				subscriber.#settled(key, key + 1n);
			}
		};
		hooks.handedOut = (subscriber, key) => subscriber.#delivered.has(key);
		hooks.taking = (subscriber) => {
			// One staleness verdict for the whole walk, as the Rust `Subscriber::taking` takes.
			const drift = subscriber.#resume ? undefined : subscriber.#drift();
			return (key) => {
				if (drift) {
					if (key < subscriber.#nextKey) return false;
					// Stale under the current budget, it is skipped when reached or already was, which
					// stays so after the groups that convicted it leave: only a wider budget offers it
					// again, and at the track's max age bound none does.
					const judged = subscriber.#skipped.at(key)?.budget;
					if (judged !== undefined && judged >= drift.budget.at(key)) return false;
					if (subscriber.#givesUp(key, drift)) return false;
				}
				return subscriber.#nextInRange(key) === key && !subscriber.#delivered.has(key);
			};
		};
		// A front's subscriber buffers nothing itself: its copies hold the groups.
		hooks.hasUnreadGroup = (subscriber, start, end, delivered, afterExpiry) => {
			if (subscriber.#resume) return subscriber.#resume.hasUnreadGroup(start, end, delivered, afterExpiry);
			const taking = afterExpiry && hooks.taking(subscriber);
			subscriber.#buffer(start);
			return subscriber.#state.groups
				.peek()
				.some(
					(group) =>
						group.start >= start &&
						(end === undefined || group.start < end) &&
						!delivered.has(group.start) &&
						!failedGroup(group) &&
						(!taking ||
							(hooks.hasSuccessor(subscriber, group.start, end ?? UNBOUNDED) && taking(group.start))),
				);
		};
		hooks.spent = (subscriber, start, end, delivered) =>
			(subscriber.#state.closed.peek() !== undefined || subscriber.#complete()) &&
			!hooks.hasUnreadGroup(subscriber, start, end, delivered);
		hooks.awaitsFill = (subscriber) => subscriber.#fillWait;
		hooks.hasSuccessor = (subscriber, key, cap) => {
			const serving = subscriber.#resume?.serving();
			if (serving) return hooks.hasSuccessor(serving, key, cap);
			const end = subscriber.#local.end;
			return subscriber.#arrival(key, end === undefined ? cap : min(end, cap)) !== undefined;
		};
		hooks.staleAt = (subscriber, key, fetched, within) => {
			const serving = subscriber.#resume?.serving();
			if (serving) return hooks.staleAt(serving, key, fetched, within);
			return subscriber.#expiry(within ?? (fetched ? "fetched" : "own"), key);
		};
		hooks.supersededAt = (subscriber, key, within) => {
			const serving = subscriber.#resume?.serving();
			if (serving) return hooks.supersededAt(serving, key, within);
			return subscriber.#clockedAt(key, subscriber.#driftBy(within));
		};
		hooks.cachedGroup = (subscriber, key, from = 0) => {
			if (subscriber.#resume) return subscriber.#resume.cachedGroup(key, from);
			const producer = subscriber.#state.producer;
			return producer && cachedMirror(producer, key, from);
		};
		hooks.cachedKeys = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.cachedKeys(start, end);
			const producer = subscriber.#state.producer;
			return producer
				? cachedIn(producer, start, end).filter((key) => {
						return cachedSource(producer, key) !== undefined;
					})
				: [];
		};
		hooks.resetGroup = (subscriber, key, index) => {
			if (subscriber.#resume) return subscriber.#resume.resetGroup(key, index);
			const producer = subscriber.#state.producer;
			return producer && resetMirror(producer, key, index);
		};
		hooks.shownPast = (subscriber, key, at, index) => {
			if (subscriber.#resume) return subscriber.#resume.shownPast(key, at, index);
			const producer = subscriber.#state.producer;
			const group = producer && cachedAny(producer, key);
			return group && hooks.groupShownPast(group, at, index);
		};
		hooks.hasReset = (subscriber, key, index) => {
			const producer = subscriber.#state.producer;
			return producer !== undefined && resetHolds(producer, key, index);
		};
		hooks.cachedTimedId = (subscriber, key, index, timescale) => {
			if (subscriber.#resume) return subscriber.#resume.cachedTimedId(key, index, timescale);
			// The group itself, not a mirror of it: mirroring replays every frame it holds.
			const producer = subscriber.#state.producer;
			const group = producer && cachedSource(producer, key);
			return group && hooks.groupSourceTimedId(group, index, timescale);
		};
		hooks.judgedGroup = (subscriber, key) => {
			if (subscriber.#resume) return subscriber.#resume.judgedGroup(key);
			const group = hooks.cachedGroup(subscriber, key);
			if (group) hooks.expireGroup(group, hooks.staleAt(subscriber, key));
			return group;
		};
		hooks.landed = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.landed(start, end);
			const producer = subscriber.#state.producer;
			return producer && cachedLanded(producer, start, end);
		};
		hooks.failedLive = (subscriber) => subscriber.#state.failedLive;
		hooks.holdsGroup = (subscriber, key, whole) => {
			const producer = subscriber.#state.producer;
			return producer !== undefined && cachedHolds(producer, key, whole);
		};
		hooks.holeEnd = (subscriber, key, dropped) =>
			subscriber.#resume
				? subscriber.#resume.holeEnd(key, dropped)
				: holeEnd(subscriber.#state.drops, key, dropped);
		hooks.wholeEnd = (subscriber, key) => {
			// A reader following route copies knows what the serving copy holds, as the Rust
			// `Subscriber::span_end` asks it.
			if (subscriber.#resume) return subscriber.#resume.wholeEnd(key);
			const producer = subscriber.#state.producer;
			return producer && wholeAt(producer, key);
		};
		hooks.wholeAround = (subscriber, key) => {
			if (subscriber.#resume) return subscriber.#resume.wholeAround(key);
			const producer = subscriber.#state.producer;
			return producer && wholeAround(producer, key);
		};
		hooks.openAround = (subscriber, key) => {
			if (subscriber.#resume) return subscriber.#resume.openAround(key);
			const producer = subscriber.#state.producer;
			return producer && openAround(producer, key);
		};
		hooks.staleHeld = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.staleHeld(start, end);
			const held: Run[] = [];
			for (const run of subscriber.#state.drops.overlapping(start, end)) {
				if (run.maxAge !== undefined) insertRun(held, max(run.start, start), min(run.end, end));
			}
			return held;
		};
		hooks.trackAborted = (subscriber) => subscriber.#state.aborted;
		hooks.drained = (subscriber) => subscriber.#tailDrained();
		hooks.cutOff = (subscriber) => subscriber.#state.closed.peek() instanceof Error;
		hooks.judgedUnder = (subscriber) => {
			const producer = subscriber.#state.producer;
			return producer && judgingOf(producer);
		};
		hooks.staleDrop = (subscriber, key) => subscriber.#state.drops.at(key)?.maxAge;
		hooks.givenUp = (subscriber, key, lost) => {
			const { drops, refused } = subscriber.#state;
			const held = drops.at(key);
			const drop = lost && legacyDrop(held, subscriber.#state.producer) ? undefined : held;
			const own =
				subscriber.#unconfirmedRefusal(key, key + 1n) === undefined ? dropAt(refused.peek(), key) : undefined;
			// As in `givenUp`: only a drop that settles the reader hides its own refusal.
			const wins =
				drop &&
				(own === undefined ||
					settles(
						{ ...drop, start: key, end: key + 1n },
						subscriber.#drift().budget,
						subscriber.#coverage(),
					));
			return {
				error: wins ? holeError(drop) : own && holeError(own),
				changed: [
					drops.version,
					refused,
					subscriber.#state.end,
					subscriber.#state.closed,
					subscriber.#state.startChanged,
				],
			};
		};
		hooks.mayLand = (subscriber, land) => {
			if (subscriber.#resume) return subscriber.#resume.mayLand(land);
			const producer = subscriber.#state.producer;
			return producer !== undefined && mayLand(producer, land);
		};
		hooks.owes = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.owes(start, end);
			// A pending producer is already attached. Its info wakes #groupChanged
			// when it accepts, even if the answer brings no groups.
			if (!subscriber.#state.info.peek()) {
				return start < end && subscriber.closed.peek() === undefined && !subscriber.#settle();
			}
			if (start >= end) return false;
			const drift = subscriber.#drift();
			return (
				subscriber.#awaitsTime(end, drift) ||
				subscriber.#waitOwed(start, end, drift) ||
				subscriber.#yetToAsk(start, end)
			);
		};
		hooks.provenTrack = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.proven();
			const producer = subscriber.#state.producer;
			return producer !== undefined && provenOf(producer);
		};
		hooks.resumeSubscriber = (name, subscription, source) => {
			const state = new TrackState(subscription ?? Subscription.default());
			const subscriber = new Subscriber(name, state);
			subscriber.#resume = source({
				superseded: (key) => subscriber.#superseded?.(key) ?? false,
				skipped: (key, budget) => subscriber.#skip(key, budget),
				reoffer: (budget) =>
					subscriber.#skipped.size > 0 &&
					subscriber.#reoffer(budget().clamped(state.info.peek()?.maxAge?.asMillis())),
				subscription: state.update,
				retuned: () => state.update.retuned,
				cursor: subscriber.#cursor,
				closed: state.closed,
				info: () => state.info.peek(),
				commit: (info) => {
					if (state.info.peek() === undefined) state.info.set(info);
				},
				close: (abort) => {
					closeTrackState(state, abort);
				},
				absent: (error) => {
					if (state.closed.peek() !== undefined) return;
					state.absent = true;
					closeTrackState(state, error);
				},
			});
			return subscriber;
		};
		hooks.watchSubscriberError = (subscriber, fn) => {
			if (subscriber.#resume) return subscriber.#resume.watchError(fn);
			const check = (error: Error | null | undefined) => {
				if (error instanceof Error) fn(error);
			};
			const stop = subscriber.closed.subscribe(check);
			check(subscriber.closed.peek());
			return stop;
		};
		hooks.firstArrived = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.firstArrived();
			const producer = subscriber.#state.producer;
			return producer && lowestArrival(producer);
		};
		hooks.arrivedIn = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.arrivedIn(start, end);
			const producer = subscriber.#state.producer;
			return producer ? arrivedIn(producer, start, end) : [];
		};
		hooks.outsideSpans = (subscriber, start, end) => {
			if (subscriber.#resume) return subscriber.#resume.outsideSpans(start, end);
			const producer = subscriber.#state.producer;
			return producer ? outsideSpans(producer, start, end) : [{ start, end }];
		};
		hooks.latestKey = (subscriber) => (subscriber.#resume ? subscriber.#resume.latest() : subscriber.#state.latest);
		hooks.arrived = (subscriber) => (subscriber.#resume ? 0 : subscriber.#state.arrived);
		hooks.bufferedLargest = (subscriber) => subscriber.#bufferedLargest();
		hooks.deliveryStart = (subscriber, opening) => subscriber.#deliveryStart(opening);
		hooks.lowestHeld = (subscriber, from, below, servable) => subscriber.#lowestHeld(from, below, servable);
		hooks.objectLargest = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.objectLargest();
			const producer = subscriber.#state.producer;
			return producer && objectLargest(producer);
		};
		hooks.written = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.written();
			const producer = subscriber.#state.producer;
			return producer && written(producer);
		};
		hooks.largestFinished = (subscriber, position) => {
			if (subscriber.#resume) return subscriber.#resume.largestFinished(position);
			const state = subscriber.#state;
			const largest = state.largest.peek();
			return (
				state.largestGroup === "finished" &&
				largest?.group === position.group &&
				largest.frame === position.frame
			);
		};
		hooks.peekLargest = (subscriber) => {
			if (subscriber.#resume) return subscriber.#resume.peekLargest();
			const state = subscriber.#state;
			return {
				largest: state.largest.peek(),
				reported: state.producer && reportedObject(state.producer),
				ended: state.closed.peek() !== undefined || state.largestEnded.peek(),
			};
		};
		hooks.largestChanged = (subscriber, fn) => {
			const state = subscriber.#state;
			let fired = false;
			const once = () => {
				if (fired) return;
				dispose();
				fn();
			};
			const disposes = [
				state.largest.changed(once),
				state.largestEnded.changed(once),
				state.closed.changed(once),
			];
			const dispose = () => {
				fired = true;
				for (const close of disposes) close();
			};
			return dispose;
		};
		hooks.groupChanged = (subscriber, fn) => subscriber.#groupChanged(fn);
		hooks.askFetch = (subscriber, key, cached) => subscriber.#askFetch(key, cached);
		hooks.fillServing = (subscriber) => {
			const producer = subscriber.#state.producer;
			return producer && fillsOf(producer).servingChanged;
		};
		hooks.asFetch = (subscriber, recovering) => {
			subscriber.#fetch = recovering ? "recovery" : "fetch";
			subscriber.#state.fetch = true;
			// Its group resolves by start now; see `#holdings`.
			subscriber.#resolve();
			// The sink joined as a live subscriber; leave the live aggregate before anyone sees it.
			if (subscriber.#state.producer) unlive(subscriber.#state.producer, subscriber.#state);
			if (subscriber.#state.update.given()) subscriber.#state.update.touch();
		};
		// The key cursor lives here (it shares the buffer and the drift anchor with
		// the arrival cursor); `Ordered` is the handle that reaches it.
		ordered_ = {
			nextGroup: (subscriber) => subscriber.#nextGroup(),
			nextItem: (subscriber) => subscriber.#nextItem(),
			tryItem: (subscriber) => subscriber.#tryItem(),
			nextSkip: (subscriber) => subscriber.#nextSkip(),
			trySkip: (subscriber) => subscriber.#tryNextSkip(),
			readFrame: (subscriber) => subscriber.#readFrame(),
		};
	}

	// Refuse a read on this handle once `ordered()` has taken the subscription.
	#live() {
		if (this.#mode === "ordered") throw new Error("track is read in sequence order; use the Ordered handle");
	}

	/**
	 * Resolve this track's immutable publisher properties.
	 *
	 * Resolves once the wire layer commits the properties it received (TRACK_INFO on
	 * lite-05+, SUBSCRIBE_OK on moq-transport) or an untimed default (older lite drafts),
	 * so awaiting it never yields a placeholder. Rejects if
	 * the track is closed before the properties are known (e.g. a rejected subscription).
	 */
	info(): Promise<Info> {
		return resolveInfo(this.#state);
	}

	/** Settles once the track closes; see {@link Producer.closed}. */
	get closed(): GetPromise<Error | null> {
		return this.#state.outcome;
	}

	/** This subscriber's current options, including defaults and the last {@link update}. */
	get subscription(): Getter<Subscription | undefined> {
		return this.#state.update;
	}

	/**
	 * Resolve with the track's exclusive end once it is known, mirroring the Rust `finished`.
	 *
	 * Resolves as soon as the end is declared, which may be ahead of the live edge, so it
	 * says nothing about every group having arrived: read until the cursor returns
	 * `undefined` for that. Rejects with the abort, or if the track closes without an end.
	 */
	async finished(): Promise<Position> {
		if (this.#resume) return this.#resume.finished();
		for (;;) {
			const end = this.#state.end.peek()?.at;
			if (end !== undefined) return end;

			const closed = this.#released();
			if (closed instanceof Error) throw closed;
			if (closed !== undefined) throw new Error("track closed before its end was known");

			const producer = this.#state.producer;
			await Signal.race(
				this.#state.end,
				this.#state.closed,
				...(producer ? [hooks.trackReleased(producer)] : []),
			);
		}
	}

	// Whether the track aborted with every group this read could still get settled, so it ends cleanly
	// though the track did not: from the lowest group its range takes in to the declared end, nothing was
	// still in flight, and it misses nothing a fill was yet to bring back. Mirrors the Rust
	// `Subscriber::drained` and `Misses::unrecovered`.
	#tailDrained(): boolean {
		const end = this.#state.end.peek();
		if (typeof end?.tail !== "object") return false;
		const floor = max(this.#cursor.peek().start, this.#window.floor() ?? 0n);
		return floor >= end.tail.drainedFrom && !this.#lostToCache(floor, finalKey(end.at));
	}

	// Whether this read misses a group of `[start, end)` that arrived, or that it asked a fill for, with no
	// verdict on it: evicted before the read got there, and never recovered. Sparse keys nothing is known
	// of are not owed.
	#lostToCache(start: bigint, end: bigint): boolean {
		const unread = this.#unread(start, end);
		if (unread.length === 0) return false;
		const known = mergeRuns(hooks.arrivedIn(this, start, end), intersect(this.#asked, start, end));
		const drift = this.#drift();
		const verdicts = this.#verdicts(start, end, drift, this.#coverage());
		// Each stretch under one budget and one successor is judged by its newest key, as #askMiss does.
		for (const run of unread) {
			for (const missed of subtractRuns(intersect(known, run.start, run.end), verdicts)) {
				for (const [stretch] of drift.budget.runs(missed.start, missed.end)) {
					const parts = this.#splitRun(stretch.start, stretch.end, drift);
					if (parts.some((part) => !this.#driftedAt(part.end - 1n, drift))) return true;
				}
			}
		}
		return false;
	}

	// How a read that took every group it will get ends: as the track closed, unless it #tailDrained. Mirrors
	// the Rust `State::read_end`.
	#readEnding(): Error | null | undefined {
		const closed = this.#state.closed.peek();
		return closed instanceof Error && this.#tailDrained() ? null : closed;
	}

	// How this read's track ended: as it closed, or, while a release keeps it open for the history
	// below the cut, as that release left the track. Mirrors the Rust track outcome a reader sees.
	#released(): Error | null | undefined {
		const closed = this.#state.closed.peek();
		if (closed !== undefined) return closed;
		const producer = this.#state.producer;
		return producer && hooks.trackCut(producer) ? hooks.trackReleased(producer).peek() : undefined;
	}

	/**
	 * The lowest group this subscriber's ranges name, as resolved here: undefined while one reaches back to the oldest group still around, or a
	 * live join still waits on the first group from the live feed.
	 *
	 * Where a reader that waits on each group in key starts, rather than at whatever arrives
	 * first, which newest-first delivery makes the latest. Mirrors the Rust `Subscriber::floor`.
	 */
	floor(): bigint | undefined {
		let start: bigint | undefined;
		if (this.#resume) {
			for (const range of this.#resume.resolved()) {
				if (!range?.floored) return undefined;
				start = start === undefined ? range.start : min(start, range.start);
			}
		} else {
			this.#settle();
			start = this.#window.start();
		}
		return start === undefined ? undefined : max(start, this.#local.start);
	}

	/**
	 * The lowest group at or above `from` this subscriber's ranges
	 * cover, past the starts the publisher declared skipped (see {@link Producer.appendGroup}) and
	 * those given up for good, undefined when none does: the groups between are never read, so a
	 * reader waiting on each group in key need not wait for them. A wire before lite-07 forwards
	 * a skip as such a drop. `from` itself while a live join waits on the first group, which
	 * can't say yet. Mirrors the Rust `Subscriber::next_in_range`.
	 */
	#nextInRange(from: bigint): bigint | undefined {
		from = max(from, this.#local.start);
		if (this.#resume) {
			const resume = this.#resume;
			return firstOpen(resume.runs(from, UNBOUNDED), (key) => resume.holeEnd(key, true));
		}
		this.#settle();
		const drops = this.#state.drops;
		return firstOpen(this.#window.runs(from), (key) => holeEnd(drops, key, true));
	}

	/**
	 * Whether the publisher declared every start in `[start, end)` skipped, never to be produced,
	 * so no group can arrive there; see {@link Ordered.isSkipped}. Mirrors the Rust
	 * `Subscriber::is_skipped`.
	 */
	isSkipped(start: bigint, end: bigint): boolean {
		if (end <= start) return true;
		const run = [{ start, end }];
		if (this.#resume) {
			const resume = this.#resume;
			return firstOpen(run, (key) => resume.holeEnd(key, false)) === undefined;
		}
		const drops = this.#state.drops;
		return firstOpen(run, (key) => holeEnd(drops, key, false)) === undefined;
	}

	/**
	 * The largest location: the current one at first, then each newer
	 * one (skipping any in between), and `undefined` once the track ends.
	 *
	 * The largest is the track's newest group at the newest frame (0 while empty), as
	 * the publisher reported it and its feed delivered since, so it can name a frame before its
	 * group arrives. A largest past the cap or below the floor reports nothing: the cache does not
	 * stand in for it, so a cap moved below the largest stays pending. Moving the bounds wakes a
	 * pending read, which reports the largest once it is within them and newer than the last report.
	 */
	async largest(): Promise<Position | undefined> {
		if (this.#largestDone) return undefined;
		if (this.#resume) {
			const largest = await this.#resume.largest(this.#largestSeen);
			if (largest) this.#largestSeen = largest;
			else this.#largestDone = true;
			return largest;
		}
		for (;;) {
			const { start, end } = this.#cursor.peek();
			const largest = this.#state.largest.peek();
			const within =
				largest && largest.group >= start && (end === undefined || largest.group < end) ? largest : undefined;
			const seen = this.#largestSeen;
			if (within && (!seen || after(within, seen))) {
				this.#largestSeen = within;
				return within;
			}
			if (this.#released() !== undefined || this.#state.largestEnded.peek()) {
				this.#largestDone = true;
				return undefined;
			}
			const producer = this.#state.producer;
			await Signal.race(
				this.#state.largest,
				this.#state.closed,
				this.#state.largestEnded,
				this.#cursor,
				...(producer ? [hooks.trackReleased(producer)] : []),
			);
		}
	}

	/**
	 * The publisher's answer to the subscription: the track's largest location, or `undefined` while
	 * it has no group yet, which {@link largest} waits out.
	 *
	 * Resolves at once on a local track. A received one is answered once its publisher says where the
	 * live edge is, as `SUBSCRIBE_OK` does on moq-transport and `SUBSCRIBE_START` on moq-lite-07,
	 * where only a range from the oldest group hears that the track is empty: any other hears with
	 * its first group, as does every range on an older moq-lite, whose publishers never say. A track
	 * that ends first counts as answered, and one refused or aborted rejects with why.
	 *
	 * Asks the route serving now, so call it again rather than keep an old answer. It ignores the
	 * bounds {@link largest} reports within. Mirrors the Rust `Subscriber::answered`.
	 */
	async answered(): Promise<Position | undefined> {
		if (this.#resume) return this.#resume.answered();
		for (;;) {
			const closed = this.#released();
			if (closed instanceof Error) throw closed;
			const producer = this.#state.producer;
			if (!producer || knowsEdge(producer)) return this.#state.largest.peek();
			if (closed !== undefined) throw new Error("track closed before it was answered");
			await Signal.race(
				this.#state.startChanged,
				this.#state.info,
				this.#state.end,
				this.#state.closed,
				hooks.trackReleased(producer),
			);
		}
	}

	// Where delivery starts once `first` goes out first: the lowest group below it this read holds
	// unread and serves, or no higher than `source`, where the source's feed starts, passing every
	// group from there that was given up or is held and can't be served. Never above `first`. A
	// newest-first read has yet to deliver what it holds below the first out, and a newer group's
	// stream can beat where the source's feed starts. Mirrors the Rust
	// `track::Subscriber::delivery_start`.
	#deliveryStart({ first, source, givenUp }: Opening): bigint {
		const lowest = this.#lowestHeld(0n, first, true)?.key ?? first;
		let start = source === undefined ? lowest : min(source, lowest);
		// This stops at the lowest servable group at the latest. Adjacent runs given up with
		// different errors stay separate, so walk them all.
		while (start < first) {
			const held = this.#lowestHeld(start, start + 1n, false);
			const end = givenUp.at(start)?.end ?? (held?.servable === false ? start + 1n : undefined);
			if (end === undefined) break;
			start = min(end, first);
		}
		return start;
	}

	// The lowest group at or above `from` and below `below` this read holds unread in its window,
	// only one whole from the frame asked when `servable`, and whether it is, on any copy it reads.
	// Mirrors the Rust `track::Subscriber::lowest_unread` and the publisher's `servable`.
	#lowestHeld(from: bigint, below: bigint, servable: boolean): Held | undefined {
		if (this.#resume) return this.#resume.lowestHeld(from, below, servable);
		const groups = this.#buffered();
		for (let index = lowerBound(groups, max(from, this.#cursor.peek().start)); index < groups.length; index++) {
			const group = groups[index];
			if (group.start >= below) return undefined;
			if (!this.#window.contains(group.start) || this.#delivered.has(group.start)) continue;
			const whole = !this.#lacksHead(group) || this.#fetchesHead(group.start);
			if (whole || !servable) return { key: group.start, servable: whole };
		}
		return undefined;
	}

	// Whether the head of held group `key` can still come from a fill, which {@link #askHead}
	// would ask. Mirrors the Rust `group::Consumer::fetches_from`.
	#fetchesHead(key: bigint): boolean {
		const end = key + 1n;
		if (dropAt(this.#state.refused.peek(), key) || runGaps(this.#givenUp, key, end).length === 0) return false;
		const producer = this.#state.producer;
		if (!producer) return false;
		const fills = fillsOf(producer);
		return fills.serving || !fills.covered(key, end, this.#askerOf()).next().done;
	}

	// The newest frame buffered for this subscriber, which a wire answer names as its edge:
	// a newest group with no frames yet falls back to the newest older group that does, and it
	// reads as undefined once the newest group was evicted or received, since what is left can
	// no longer say where the edge is.
	#bufferedLargest(): Position | undefined {
		if (this.#resume) return this.#resume.bufferedLargest();
		const latest = this.#state.latest;
		if (latest === undefined) return undefined;

		this.#buffer(latest);
		const groups = this.#state.groups.peek();
		const newest = groups[groups.length - 1];
		if (!newest || newest.start !== latest) return undefined;

		const edge = () => {
			const group = groups.findLast((group) => group.frameCount > 0);
			return group && { group: group.start, frame: group.frameCount - 1 };
		};
		const found = edge();
		// One this reader deferred may lie above the newest buffered.
		if (!this.#state.deferred || (found && found.group >= this.#state.deferred.end)) return found;
		this.#buffer(0n);
		return edge();
	}

	/**
	 * An independent subscriber to the same track, with its own cursor and its own replay of
	 * the retained window.
	 *
	 * Reads here do not consume anything this one would deliver, which is what lets a
	 * publisher read the cache alongside the cursor it is serving from. Resolving the track
	 * again through the broadcast would not do: a dynamic serve is one request per peer
	 * subscription, so that mints a second producer the application has to answer separately.
	 * A routed track's fork follows the same logical track across route swaps.
	 *
	 * @internal Wire layers only.
	 */
	fork(options?: Subscription): Subscriber {
		if (this.#resume) return this.#resume.fork(options);
		const producer = this.#state.producer;
		if (!producer) throw new Error("track has no producer to fork from");
		return producer.subscribe(options);
	}

	/**
	 * Limit subsequent reads to these groups and return this reader for chaining. Mirrors the
	 * Rust `with_range`.
	 *
	 * Both bounds are assigned, in either direction: an omitted start is group 0 and an
	 * omitted end removes the cap. They narrow the subscription's ranges, never widen them.
	 * Lowering the floor or raising the cap offers the groups it newly covers that the track
	 * still caches and this reader never handed out; a group is never handed out twice while the
	 * subscription's ranges hold it (see {@link update}). A local
	 * filter, not a request: it leaves the wire subscription alone, so to change what is asked
	 * for, replace {@link Subscription.ranges} with {@link update}. One exception: on a track
	 * served across route changes, lowering the floor asks the serving route again for the groups
	 * it newly covers within the subscription's ranges, since the route that delivered them may
	 * be gone. {@link largest} reports within these bounds.
	 *
	 * @internal Wire layers only: a local filter wastes the bandwidth of what it drops.
	 */
	withRange(groups: Groups): this {
		const before = this.#cursor.peek();
		this.#local = groupBounds(groups);
		this.#bound();
		const { start } = this.#cursor.peek();
		const producer = this.#state.producer;
		if (!this.#resume && !this.#left && producer && start < before.start) {
			this.#buffered();
			// The ordered cursor let go of what it passed below the old floor; the arrival
			// cursor keeps it buffered, which this skips.
			reofferCached(
				producer,
				this.#state,
				start,
				before.start,
				(key) => !this.#delivered.has(key) && this.#window.contains(key),
			);
		}
		return this;
	}

	/** Close the track (optionally with an error), closing any pending groups. Idempotent. */
	close(abort?: Error) {
		if (!this.#left) {
			const arrivals = this.#state.timeline.filter((group) => !failedGroup(group));
			this.#arrivals = arrivals.map((group) => ({
				start: group.start,
				arrived: hooks.groupArrived(group),
			}));
		}
		this.#left = true;
		this.#state.waitingOrdered = false;
		// Settle if we're first (the producer may already have); either way drop anything
		// still buffered. Groups parked at the withRange cap deliberately outlive a clean
		// producer close, so the subscriber leaving is what must release them: closing
		// and clearing wakes a pending read to observe the end instead of hanging.
		closeTrackState(this.#state, abort);
		this.#resume?.close(abort);
		this.#state.groups.mutate((groups) => {
			for (const group of groups) hooks.releaseGroupReader(group, abort);
			groups.length = 0;
		});
		if (this.#frameGroup) hooks.releaseGroupReader(this.#frameGroup, abort);
		this.#frameGroup = undefined;
		// A group an ordered read holds behind a gap is buffered too, so the read ends without it.
		if (this.#items?.held) hooks.releaseGroupReader(this.#items.held, abort);
		if (this.#items) this.#items.held = undefined;
		this.#state.timeline.length = 0;
		this.#state.deferred = undefined;
		// A lookup still out holds a fill, or a probe whose reader keeps its group wanted.
		for (const { stage } of this.#lookups) leaveLook(stage);
		this.#lookups = [];
		this.#wall.timer?.abort();
		this.#wall.timer = undefined;
		// A deadline kept in #arrivals may still arm a wakeup.
		this.#wall.at = Number.POSITIVE_INFINITY;
	}

	/**
	 * Receive every group on this track once, as it becomes available. Once holds while the ranges
	 * hold the group throughout: ranges {@link update} replaced off a group may forget it, so ranges
	 * holding it again may hand it out again, as a new subscription would.
	 *
	 * Groups may arrive out of order or with gaps due to network conditions; unlike
	 * {@link Ordered.nextGroup}, one that arrives after a newer group was already returned
	 * is still delivered. When several groups are buffered, a backlog or a replayed cache,
	 * they come in the subscription's {@link Order}: newest first unless `"ascending"`, which
	 * reads them oldest first.
	 *
	 * Once the track closes cleanly, a reader with nothing left in range finishes. So does a
	 * read whose {@link Subscription.ranges} all end, once every group in them was handed out,
	 * dropped, skipped as stale, or will never arrive, while the track goes on, as in Rust;
	 * later reads return `undefined` immediately too, and widening the ranges with {@link update}
	 * reads on without replaying groups returned while the ranges held them throughout.
	 * A live range skips a group only to avoid blocking: one that landed since the join and holds
	 * something to read is delivered however far the live edge ran ahead, while one still missing or
	 * empty is given up once it falls further behind than that range's {@link Live.max}. The backlog
	 * from before the join is written off past it too, so the default subscription's zero starts at
	 * the live edge.
	 * Widening the budget retries up to 4,096 runs of groups skipped as stale, even after eviction.
	 * Beyond that limit the lowest runs are forgotten. Request older history with a new subscription.
	 * The budget remains attached after return, so a pending frame read rejects if a stalled
	 * group becomes stale while newer data advances.
	 *
	 * The first call commits this track to arrival order: {@link ordered} throws afterwards.
	 */
	async recvGroup(): Promise<GroupConsumer | undefined> {
		this.#live();
		this.#mode = "arrival";
		for (;;) {
			const recv = this.#tryRecvGroup();
			switch (recv.kind) {
				case "group":
					return recv.group;
				case "drop":
					continue;
				case "done":
					return undefined;
				case "error":
					throw recv.error;
				case "idle":
				case "boundary":
					break;
			}

			// While open, wait for more groups or a cap raise.
			await this.#wait();
		}
	}

	// Park until a group read may go differently.
	#wait(): Promise<void> {
		return new Promise((resolve) => {
			const dispose = this.#groupChanged(() => {
				dispose();
				resolve();
			});
		});
	}

	// Package-internal synchronous half of recvGroup. The lite publisher uses this so applying
	// control state, popping the group, and positioning its frames are one JavaScript turn.
	#tryRecvGroup(dispositions: Dispositions = false): Recv {
		// A front never reports a failed group as a drop, whatever the mode: it reads its own copies
		// for budget skips only. Another route may still have the group.
		if (this.#resume) return this.#tryResumed(false, dispositions !== false);
		const refused = this.#settle();
		if (refused) return { kind: "error", error: refused, refused: true };
		this.#state.waitingOrdered = false;
		this.#fillWait = false;
		const { start, end } = this.#cursor.peek();

		if (dispositions) {
			const dropped = this.#tryDrop();
			if (dropped) return dropped;
		}
		const drift = this.#drift();
		this.#reoffer(drift.budget);
		const unread = this.#writeOffDeferred(drift, dispositions);
		if (unread) return unread;
		const groups = this.#buffered();
		// Newest first, the stale groups at the oldest end are written off before one is picked,
		// as in Rust's `Cursor::poll_recv_with`, so their verdicts settle first.
		const ascending = this.#state.update.policy().order === "ascending";
		if (!ascending) {
			const dropped = this.#writeOffOldest(groups, start, end, drift, dispositions);
			if (dropped) return dropped;
		}
		// Keep unread groups below the floor until cache eviction: replacing the
		// subscription can lower it, just as raising the cap re-offers held groups. Found
		// after the re-offer, which may insert below the floor.
		const floor = lowerBound(groups, start);
		// The buffer is key-sorted, so it is walked in the subscription's Group Order: up from the
		// floor, or down from below the cap. A beyond-cap group stays held without blocking an
		// in-range one, which sorts in front of it.
		let index = ascending ? floor : lowerBound(groups, end ?? UNBOUNDED) - 1;

		for (;;) {
			if (index < floor) break;
			const group = groups[index];
			if (!group || (end !== undefined && group.start >= end)) break;
			// Kept, like a group below the floor: replacing the ranges can take it in.
			if (!this.#window.contains(group.start)) {
				index = this.#pastExcluded(groups, group.start, ascending);
				continue;
			}
			groups.splice(index, 1);
			// What lies below moved down into this slot, so a descending walk steps past it.
			if (!ascending) index--;
			// A group whose copy shed the front is no failure while a flight may still bring it.
			this.#fly(group);
			const failed = hooks.groupFailed(group);
			if (dispositions === true && failed) {
				// A reset supplies no verdict unless this reader judged the group itself.
				const hole = holeOf(failed);
				const maxAge = hole.reason === "old" ? group.staleUnder : undefined;
				const dropped = this.#report(group.start, group.start + 1n, { ...hole, maxAge, failed: true });
				if (dropped) return dropped;
				continue;
			}
			if (this.#delivered.has(group.start)) {
				group.close();
				continue;
			}
			// Let go once past the max age with nothing to judge it, it is a miss asked upstream.
			if (this.#expires(group.start)) {
				group.close();
				continue;
			}
			// A stalled header cannot outlive the wall budget.
			const waiting = !this.#keeps(group.start) && this.#recoveryUnaccounted(group, drift);
			const stale =
				this.#givesUp(group.start, drift, waiting) ?? (this.#superseded?.(group.start) ? "budget" : undefined);
			if (stale) {
				group.close();
				const dropped = this.#writeOff(group.start, drift, stale, dispositions);
				if (dropped) return dropped;
				continue;
			}
			if (waiting) {
				this.#fillWait = true;
				groups.splice(ascending ? index : index + 1, 0, group);
				return { kind: "idle" };
			}
			// A group missing its head comes from the fill asked for it, in its turn.
			if (this.#lacksHead(group)) {
				if (this.#askHead(group.start)) {
					// Back in its slot, and the walk moves past it.
					if (ascending) groups.splice(index++, 0, group);
					else groups.splice(index + 1, 0, group);
					continue;
				}
				group.close();
				continue;
			}
			this.#handOut(group.start, false);
			return { kind: "group", group: this.#guard(group) };
		}

		const closed = this.#readEnding();
		if (closed instanceof Error) return { kind: "error", error: closed };
		// A clean close completes this range, retaining groups a later cap raise can read. What it
		// misses there is judged first, which starts no fill on a closed track.
		if (closed !== undefined) {
			this.#askFills(start, end ?? UNBOUNDED, drift);
			return this.#done();
		}
		// Nothing buffered: ask a fill for what this reader misses, and wait while one owes it.
		const owed = this.#askFills(start, end ?? UNBOUNDED, drift);
		// A time start still looked up may yet take in a group held already.
		const waiting = owed !== undefined || this.#window.lookups().length > 0 || this.#parksOnAnswer();
		// Checking a bounded window for exhaustion can ask for fills too.
		const exhausted = !waiting && this.#exhausted();
		// A fill can refuse a miss synchronously, before the publisher arms its next wakeup.
		if (dispositions) {
			const dropped = this.#tryDrop();
			if (dropped) return dropped;
		}
		if (waiting) return { kind: "idle" };
		if (exhausted) return { kind: "done" };
		const cut = this.#cutEnd();
		if (cut) return cut;
		if (!this.#complete() || this.#starting(groups)) return { kind: "idle" };
		// An open track can still raise the cap. Keep the groups beyond it.
		return this.#parked(groups) ? { kind: "boundary" } : this.#done();
	}

	// Where a walk of the key-sorted `groups` resumes past `key`, which the window leaves out: the
	// next group the window admits in the walk's direction, or past either end. One seek over the
	// excluded groups, which stay buffered for a widening, rather than a step per group.
	#pastExcluded(groups: readonly GroupConsumer[], key: bigint, ascending: boolean): number {
		if (ascending) {
			const next = this.#window.next(key);
			return next === undefined ? groups.length : lowerBound(groups, next);
		}
		const below = this.#window.prev(key);
		return below === undefined ? -1 : lowerBound(groups, below + 1n) - 1;
	}

	// Write off the stale groups at the oldest end of `groups` within `[start, end)`, up to the first
	// one still fresh. Mirrors the newest-first loop in Rust's `Cursor::poll_recv_with`.
	#writeOffOldest(
		groups: GroupConsumer[],
		start: bigint,
		end: bigint | undefined,
		drift: Drift,
		dispositions: Dispositions,
	): (Recv & { kind: "drop" }) | undefined {
		let index = lowerBound(groups, start);
		for (;;) {
			const group = groups[index];
			if (!group || (end !== undefined && group.start >= end)) return undefined;
			if (!this.#window.contains(group.start)) {
				index = this.#pastExcluded(groups, group.start, true);
				continue;
			}
			if (this.#delivered.has(group.start)) {
				groups.splice(index, 1);
				group.close();
				continue;
			}
			const stale = failedGroup(group) ? undefined : this.#givesUp(group.start, drift);
			if (!stale) return undefined;
			groups.splice(index, 1);
			group.close();
			const dropped = this.#writeOff(group.start, drift, stale, dispositions);
			if (dropped) return dropped;
		}
	}

	// Skip group `key`, stale under `drift` for `stale`'s reason, and report it as this read reports
	// what it gives up.
	#writeOff(
		key: bigint,
		drift: Drift,
		stale: Stale,
		dispositions: Dispositions,
	): (Recv & { kind: "drop" }) | undefined {
		const budget = drift.budget.at(key);
		const named = namedFor(drift, key, stale);
		let dropped: (Recv & { kind: "drop" }) | undefined;
		if (dispositions) {
			dropped = this.#report(key, key + 1n, staleHole(named));
		} else {
			this.#giveUp({ start: key, end: key + 1n }, staleHole(named));
		}
		// Stale at the bound, or past the track's max age, is final: settled as handed out,
		// compacted the same way, as the Rust `retire_written_off` does, so nothing counts on this
		// reader to hand it out once what convicted it leaves.
		if (stale === "maxAge" || (drift.bound !== undefined && budget >= drift.bound)) this.#handOut(key, false);
		else {
			// Keep the verdict on a group a fill answered: once the cache lets it go, asking for it again
			// would only bring it back to be written off again. Mirrors the Rust `Cursor::settle_filled`.
			const run = { start: key, end: key + 1n };
			if (intersect(this.#asked, run.start, run.end).length > 0) {
				insertRun(this.#givenUp, run.start, run.end);
				this.#staleGivenUp.set(run.start, run.end, { ...run, budget });
			}
			this.#skip(key, budget);
		}
		return dropped;
	}

	// The first part of `[from, to)` this cursor has not reported yet within its window, now
	// reported, with why.
	#report(
		from: bigint,
		to: bigint,
		hole: Hole & { failed?: boolean; refusal?: Error },
	): (Recv & { kind: "drop" }) | undefined {
		const { start, end } = this.#cursor.peek();
		const low = max(from, start);
		const high = min(to, end ?? to);
		const runs = hole.reason === "skip" ? this.#window.runs(low, high) : this.#window.missable(low, high);
		for (const run of runs) {
			const dropped = this.#reportRun(run.start, run.end, hole);
			if (dropped) return dropped;
		}
		return undefined;
	}

	// The first part of `[from, to)` nothing reported already, now reported, with why. Mirrors the
	// Rust `Record::report`.
	#reportRun(
		from: bigint,
		to: bigint,
		hole: Hole & { failed?: boolean; refusal?: Error },
	): (Recv & { kind: "drop" }) | undefined {
		const start = max(from, this.#floor);
		if (start >= to) return undefined;
		const [gap] = runGaps(this.#reported.overlapping(start, to), start, to);
		if (!gap) return undefined;
		const maxAge = this.#items ? hole.maxAge : undefined;
		if (maxAge !== undefined) this.#hasStaleReport = true;
		this.#reported.set(gap.start, gap.end, {
			start: gap.start,
			end: gap.end,
			maxAge,
		});
		const dropped: Recv & { kind: "drop" } = { kind: "drop", ...gap, reason: hole.reason, maxAge: hole.maxAge };
		if (hole.failed) dropped.failed = true;
		if (hole.refusal) dropped.refusal = hole.refusal;
		return dropped;
	}

	// The next run this cursor gave up and has not reported, without taking a group. From the
	// first call on, a read without dispositions keeps its budget skips for it too. A resumed
	// one reports what its routes' copies gave up.
	#tryDrop(drain = false): (Recv & { kind: "drop" }) | undefined {
		if (this.#resume) {
			this.#resumeDropping = true;
			// A widened budget rejudges only when the logical record is pulled again.
			this.#rejudgeResumed();
			for (;;) {
				// What any copy declared skipped, one the front served before too, goes first: a skip
				// is the most authoritative verdict, so a copy's drop of the same keys, such as the
				// serving copy giving up a gap it never received, goes out over none of it.
				const skipped = this.#resume.trySkip((start, end) => this.#reportRun(start, end, skipHole()));
				if (skipped) return skipped;
				const queued = this.#nextResumedDrop();
				if (queued) return queued;
				const drops = this.#resume.takeDrops(this.#delivered, drain ? {} : undefined);
				if (!drops.length) return undefined;
				for (const drop of drops) this.#queueResumedDrop(drop);
			}
		}
		this.#settle();
		const { start, end } = this.#cursor.peek();
		// The whole span is folded in again only after the window, the budget, or what settles a
		// stale run moved, since out-of-window and unsettling runs were skipped and may be owed
		// now; otherwise only the runs that changed are, so a drop costs each reader the runs it
		// touches.
		const { drops, refused, producer } = this.#state;
		this.#reports = true;
		// A front collects drops before taking a group. Judge evicted history now,
		// before handing out the next group folds the front's read cursor past it.
		if (producer && ownPublisher(producer) && !fillsOf(producer).serving && start < appended(producer)) {
			this.#askFills(start, min(end ?? UNBOUNDED, appended(producer)));
		}
		// A recovery asks for just this key. Its own fill decides it, even if
		// the subscription that lost the delivery still reports OLD to siblings.
		if (this.#fetch === "recovery" && legacyDrop(drops.at(start), producer)) {
			const own = dropAt(refused.peek(), start);
			return own && this.#report(start, start + 1n, own);
		}
		const refusals = refused.peek();
		const refusalFeed = refusals.length > 0 ? this.#refusalFeed() : undefined;
		const refusalEnd = refusalFeed && this.#state.end.peek();
		const refusalStart = refusalFeed && this.#state.startChanged.peek();
		const revision = this.#revision;
		const { budget, named, bound } = this.#drift();
		const coverage = this.#coverage();
		const seen = this.#dropsSeen;
		const full =
			!seen ||
			seen.refused !== refusals ||
			seen.refusalFeed !== refusalFeed ||
			seen.refusalEnd !== refusalEnd ||
			seen.refusalStart !== refusalStart ||
			seen.start !== start ||
			seen.end !== end ||
			seen.revision !== revision ||
			!budget.equals(seen.budget) ||
			!sameCoverage(seen.coverage, coverage);
		const changed: Run[] = full ? [{ start, end: end ?? UNBOUNDED }] : drops.since(seen.drops);

		this.#dropsSeen = {
			drops: drops.revision,
			refused: refusals,
			refusalFeed,
			refusalEnd,
			refusalStart,
			start,
			end,
			revision,
			budget,
			coverage,
		};
		// The change log is in revision order. Its live runs are disjoint, so one
		// sorted sweep can withdraw superseded verdicts and overlay their replacements.
		const cuts: Run[] = [];
		const received: DropRun[] = [];
		changed.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
		for (const span of changed) {
			const from = max(span.start, start);
			const to = end === undefined ? span.end : min(span.end, end);
			if (from >= to) continue;
			cuts.push({ start: from, end: to });
			// The reader's own refusals too: clearing the span above took out those it covered.
			const own = this.#confirmedRefusals(from, to, refusalFeed);
			// A received stale run that does not settle this reader is unknown to it.
			for (const run of givenUp(drops, own, from, to, budget, coverage))
				for (const part of this.#standing(producer, run)) received.push({ ...part, received: true });
		}
		if (full || cuts.length) {
			const pending = [...this.#pending];
			const local = pending.filter((run) => !run.received);
			if (!full) {
				const previous = pending.filter((run) => run.received);
				for (const run of subtractRuns(previous, cuts)) received.push(run);
				received.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
			}
			this.#pending = new Queue(insertDrops(local, received));
		}
		while (this.#pending.first) {
			const head = this.#pending.first;
			let run = head;
			// A received run the track has since forgotten, expired or superseded, is unknown again:
			// only the part it still holds as it was folded in is owed.
			if (run.received) {
				const own = this.#confirmedRefusals(run.start, run.end, refusalFeed);
				const held = givenUp(drops, own, run.start, run.end, budget, coverage).find((given) =>
					sameVerdict(given, head),
				);
				if (!held) {
					this.#pending.shift();
					continue;
				}
				run = { ...run, start: max(run.start, held.start), end: min(run.end, held.end) };
			}
			// Named only now, so what is pending still matches the track's own run.
			run = namedSettled(run, named, bound);
			const dropped = this.#report(run.start, run.end, run);
			const through = dropped?.end ?? run.end;
			if (through < head.end) head.start = through;
			else this.#pending.shift();
			if (dropped) return dropped;
		}
		return undefined;
	}

	// A fill can answer before the live feed catches up with widened demand. A range START says
	// where that range begins, so it cannot account for a group another range may still deliver.
	// While a demand range can still deliver the group, wait for the feed to account for it.
	#refusalFeed(): Producer | undefined {
		const state = this.#state;
		const producer = state.producer;
		if (!producer || !wireFed(producer) || !provenOf(producer)) return undefined;
		if (state.closed.peek() !== undefined || state.end.peek()?.tail === "settled") return undefined;
		return producer;
	}

	#confirmedRefusals(start: bigint, end: bigint, feed: Producer | undefined): readonly DropRun[] {
		const runs = this.#state.refused.peek();
		if (!feed || runs.length === 0) return runs;
		return intersectDrops(runs, start, end).flatMap((run) =>
			runGaps([...unsettledFeedRuns(feed, run.start, run.end)], run.start, run.end).map((part) => ({
				...run,
				...part,
			})),
		);
	}

	#unconfirmedRefusal(start: bigint, end: bigint): bigint | undefined {
		const runs = this.#state.refused.peek();
		if (runs.length === 0) return undefined;
		const feed = this.#refusalFeed();
		if (!feed) return undefined;
		for (const run of this.#deferredRefusals(feed, start, end)) return run.start;
		return undefined;
	}

	*#deferredRefusals(feed: Producer, start: bigint, end: bigint): Iterable<Run> {
		for (const refused of intersect(this.#state.refused.peek(), start, end))
			yield* unsettledFeedRuns(feed, refused.start, refused.end);
	}

	// A bounded read still waits on a deferred refusal within budget. Age each stretch by its
	// own successor, as for an active fill, even though the fill's handle has closed.
	#ageRefusals(feed: Producer, start: bigint, end: bigint, drift: Drift): boolean {
		let waiting = false;
		const wanted = [...this.#deferredRefusals(feed, start, end)].flatMap((run) =>
			runGaps(this.#givenUp, run.start, run.end),
		);
		for (const open of wanted) {
			for (const [stretch, budget] of drift.budget.runs(open.start, open.end)) {
				if (budget === NO_MAX_DELAY) {
					waiting = true;
					continue;
				}
				for (const run of this.#splitRun(stretch.start, stretch.end, drift)) {
					if (this.#driftedAt(run.end - 1n, drift, true)) {
						insertRun(this.#givenUp, run.start, run.end);
						this.#giveUp(run, staleHole(budget));
						if (drift.bound === undefined || budget < drift.bound) {
							this.#staleGivenUp.set(run.start, run.end, { start: run.start, end: run.end, budget });
						}
					} else waiting = true;
				}
			}
		}
		return waiting;
	}

	// The groups this reader reads, and its local cap; see `Coverage`.
	#coverage(): Coverage {
		if (this.#window.pending) return undefined;
		return { runs: this.#window.runs(), cap: this.#local.end };
	}

	// A group from the routes' copies; see #resume.
	#tryResumed(ordered: boolean, dispositions = false, admit?: bigint): Recv {
		const resume = this.#resume as ResumeSource;
		// A lite publisher reads its drops here rather than through #tryDrop.
		if (dispositions) this.#resumeDropping = true;
		// Rejudge before polling copies so a widened budget untells copies before their
		// fill probe consumes stale verdicts.
		this.#rejudgeResumed();
		for (;;) {
			if (dispositions) {
				// The skips any copy declared go first, as in #tryDrop: a lite publisher reads its drops here.
				const skipped = resume.trySkip((start, end) => this.#reportRun(start, end, skipHole()));
				if (skipped) return skipped;
				const queued = this.#nextResumedDrop();
				if (queued) return queued;
			}
			const recv = resume.tryGroup(ordered, this.#delivered, dispositions, admit);
			if (recv.kind === "drop") {
				this.#queueResumedDrop(recv);
				continue;
			}
			if (recv.kind === "group") {
				// Passing the keys below it hands them out as far as #delivered knows, so first take what
				// the copies gave up there: a session-fed copy reports a key it passed to take this group.
				if (ordered) {
					const key = recv.group.start;
					for (const drop of resume.takeDrops(this.#delivered, { passing: key })) {
						this.#queueResumedDrop(drop);
					}
				}
				this.#handOut(recv.group.start, ordered);
			} else if (recv.kind === "done" || recv.kind === "idle") {
				// As on a direct reader, report a terminal error only after draining buffered groups.
				const closed = this.#state.closed.peek();
				if (closed instanceof Error) return { kind: "error", error: closed };
				if (recv.kind === "idle" && !this.#exhausted()) return recv;
				// The read may have let go of a copy on its way here, keeping a skip it declared: that goes
				// out before the end, as the Rust publisher drains drops on `Recv::Finished`.
				if (dispositions) {
					const skipped = resume.trySkip((start, end) => this.#reportRun(start, end, skipHole()));
					if (skipped) return skipped;
					const queued = this.#nextResumedDrop();
					if (queued) return queued;
				}
				// As the Rust front's reader: whatever ended it, an ordered read passed its range.
				if (ordered) this.#passEnd();
				return { kind: "done" };
			}
			return recv;
		}
	}

	// Queue a run a resumed reader's copy gave up. Each copy reports to its own route; this
	// reader's record keeps one route's run from going out over what another's already settled.
	#queueResumedDrop(dropped: Recv & { kind: "drop" }): void {
		const { start, end, reason, maxAge } = dropped;
		this.#pending.push({ start, end, reason, maxAge });
	}

	// The lowest queued run's first part nothing already reported blocks, now reported; the rest
	// of that run waits its turn. Mirrors the Rust `Record::next_pending`.
	#nextResumedDrop(): (Recv & { kind: "drop" }) | undefined {
		const resume = this.#resume;
		while (this.#pending.first) {
			const run = this.#pending.first;
			// Queued under what the reader asked then, which it may have widened since.
			const named =
				run.maxAge === undefined || !resume
					? run
					: namedSettled(run, resume.askedBudget(), resume.maxAgeBound());
			const dropped = this.#reportRun(named.start, named.end, named);
			const through = dropped?.end ?? named.end;
			if (through < run.end) run.start = through;
			else this.#pending.shift();
			if (dropped) return dropped;
		}
		return undefined;
	}

	// The live edge reached the end, with no hole a wire subscription's pending tail still
	// owes below it. Reader completion does not settle the tail: open streams remain
	// accounted for by the wire layer, and an abort still wins on the next read.
	#complete(): boolean {
		const end = this.#state.end.peek();
		return (
			end !== undefined &&
			reaches(this.#state.received.peek(), this.#state.drops, end, this.#state.refused.peek()) &&
			!this.#state.owed.peek()
		);
	}

	// Package-internal readiness half of recvGroup. Each registration fires at most once, and
	// the caller disposes the losers after whichever source wakes it. A declared end wakes it
	// too, so a publisher can forward the end before the live edge reaches it.
	#groupChanged(fn: () => void): Dispose {
		// A group an ordered read holds finishing may rule out the range it waits on.
		const held = this.#items?.held;
		const finished = held ? [hooks.groupFinished(held).changed(fn)] : [];
		if (this.#resume) {
			const resumed = [
				this.#resume.changed(fn),
				this.#cursor.changed(fn),
				this.#state.closed.changed(fn),
				...finished,
			];
			return () => {
				for (const close of resumed) close();
			};
		}
		const producer = this.#state.producer;
		const dispose = [
			this.#state.groups.changed(fn),
			this.#state.drops.version.changed(fn),
			this.#state.refused.changed(fn),
			this.#fillMoves.changed(fn),
			...this.#lookups.flatMap(({ stage }) =>
				stage.kind === "asked"
					? stage.lookup
						? [stage.lookup.changed.changed(fn)]
						: []
					: [stage.probe.group.closed.changed(fn), hooks.groupWrites(stage.probe.group).changed(fn)],
			),
			// A handler opening takes a miss nobody could ask before, and a release that keeps this read
			// open for the history below its cut ends what it reads past that.
			...(producer
				? [fillsOf(producer).servingChanged.changed(fn), hooks.trackReleased(producer).changed(fn)]
				: []),
			// A frame past a time start a received copy waits on, or its group ending, places it with
			// no change to the track. Mirrors the Rust `TrackState::watch_places`.
			...(producer && receivedCopy(producer) && !this.#state.dropsAnchors.peek()
				? this.#window.asks().flatMap((time) => {
						const group = unplacingAt(producer, time);
						return group ? [group.closed.changed(fn), hooks.groupWrites(group).changed(fn)] : [];
					})
				: []),
			this.#state.startChanged.changed(fn),
			// A group lost, gained, or started below the newest may make a gap below it fillable.
			this.#state.lostChanged.changed(fn),
			// A group starting may settle a time end, or move the cap it holds reads back with, and an
			// answer about an ended copy's final group lets an open range go on to it or end.
			...(this.#window.settled && this.#state.asks.length === 0 ? [] : [this.#state.timelineChanged.changed(fn)]),
			// Accepting the track may refuse a time anchor, with no group arriving to say so.
			this.#state.info.changed(fn),
			this.#state.dropsAnchors.changed(fn),
			this.#cursor.changed(fn),
			// A widened budget re-offers the groups it skipped as stale.
			this.#state.update.revision.changed(fn),
			this.#state.closed.changed(fn),
			this.#state.outcome.changed(fn),
			this.#state.end.changed(fn),
			this.#state.received.changed(fn),
			this.#state.owed.changed(fn),
			...finished,
		];
		if (this.#state.waitingOrdered)
			dispose.push(this.#state.timelineChanged.changed(fn), this.#wall.revision.changed(fn));
		// A bounded window ends once the feed stops owing its last hole, which only time decides,
		// and a fill's hole stops holding a read once the budget convicts it, as a live join's lookup does.
		else if (this.#window.end() !== undefined || this.#window.joins || this.#fillWait)
			dispose.push(this.#wall.revision.changed(fn));
		return () => {
			for (const close of dispose) close();
		};
	}

	/**
	 * Take the next buffered group without blocking, honoring the same cursor bounds as
	 * {@link recvGroup}.
	 *
	 * Returns `undefined` when nothing is deliverable right now, which is not by itself the
	 * end of the track: a group may still arrive. Use it to drain what the retained window already holds, where
	 * waiting for a key nothing will republish would park forever.
	 *
	 * @internal
	 */
	tryRecvGroup(): GroupConsumer | undefined {
		this.#live();
		this.#mode = "arrival";
		return taken(() => this.#tryRecvGroup());
	}

	// The key cursor behind {@link Ordered}, which owns the only public door to it.
	async #nextItem(): Promise<Item | undefined> {
		for (;;) {
			const recv = this.#tryItem();
			switch (recv.kind) {
				case "group":
				case "gap":
					return recv;
				case "done":
					return undefined;
				case "error":
					throw recv.error;
				case "idle":
					break;
			}
			await this.#wait();
		}
	}

	// The next group in key order, past any gap.
	async #nextGroup(): Promise<GroupConsumer | undefined> {
		for (;;) {
			const item = await this.#nextItem();
			if (!item || item.kind === "group") return item?.group;
		}
	}

	// Opt-in skip-run channel for {@link Ordered.nextSkip}. Mirrors the Rust `Ordered::poll_next_skip`.
	async #nextSkip(): Promise<Skip | undefined> {
		for (;;) {
			const recv = this.#trySkipRecv();
			if (recv.kind === "skip") return { start: recv.start, end: recv.end };
			if (recv.kind === "done") return undefined;
			await this.#wait();
		}
	}

	#tryNextSkip(): Skip | undefined {
		const recv = this.#trySkipRecv();
		return recv.kind === "skip" ? { start: recv.start, end: recv.end } : undefined;
	}

	#trySkipRecv(): SkipRecv {
		if (this.#resume) {
			if (!(this.#skipCursor instanceof ResumeSkipCursor)) this.#skipCursor = new ResumeSkipCursor();
			return this.#resume.trySkipRun(this.#skipCursor);
		}
		if (!(this.#skipCursor instanceof PlainSkipCursor)) this.#skipCursor = new PlainSkipCursor();
		const skips = this.#skipCursor;
		this.#settle();
		const { start, end } = this.#cursor.peek();
		const final = this.#finalKey();
		const spanEnd = end === undefined ? (final ?? UNBOUNDED) : final === undefined ? end : min(end, final);
		const drops = this.#state.drops;
		const full =
			!skips.scanned ||
			skips.scanned.start !== start ||
			skips.scanned.end !== end ||
			skips.scanned.revision !== this.#revision ||
			skips.scanned.final !== final;
		const placed = this.#placedIn(start, spanEnd);
		if (full) {
			skips.queued = [];
			if (start < spanEnd) {
				for (const run of drops.overlapping(start, spanEnd)) {
					if (run.reason === "skip") skips.queue(run.start, run.end, start, spanEnd, placed);
				}
			}
			skips.scanned = { start, end, revision: this.#revision, final };
			skips.seen = drops.revision;
		} else if (drops.revision !== skips.seen) {
			for (const changed of drops.since(skips.seen)) {
				const from = max(changed.start, start);
				const to = min(changed.end, spanEnd);
				if (from >= to) continue;
				for (const run of drops.overlapping(from, to)) {
					if (run.reason === "skip") skips.queue(run.start, run.end, start, spanEnd, placed);
				}
			}
			skips.seen = drops.revision;
		}
		const next = skips.pop();
		if (next) return { kind: "skip", start: next.start, end: next.end };
		if (this.#state.outcome.peek() !== undefined) return { kind: "done" };
		return { kind: "idle" };
	}

	// The first group the track's declared end excludes whole, undefined while it is open ended.
	#finalKey(): bigint | undefined {
		if (this.#resume) return this.#resume.finalKey();
		const end = this.#state.end.peek()?.at;
		return end && finalKey(end);
	}

	// The synchronous half of #nextItem: the next group, or a gap the read gave up on below it,
	// as the Rust `Ordered::poll_item` merges them. Every gap below the declared end goes out
	// before the end.
	#tryItem(): ItemRecv {
		let items = this.#items;
		if (!items) {
			items = this.#items = { gaps: new Queue<DropRun>(), at: 0n };
			// The drop record starts before the first read, so the cursor keeps what it gives up.
			this.#findGaps(items);
		}
		const read = this.#readHeld(items);
		this.#findGaps(items);
		// No group exists at or past the declared end, so no gap there is owed: a drop the publisher
		// recorded there before it finished goes unreported, as a peer past its SUBSCRIBE_END never
		// names one.
		const final = items.gaps.length > 0 ? this.#finalKey() : undefined;
		if (final !== undefined) {
			while (items.gaps.last && items.gaps.last.start >= final) items.gaps.pop();
			if (items.gaps.last && items.gaps.last.end > final) items.gaps.last.end = final;
		}
		switch (read.kind) {
			case "group": {
				const key = read.group.start;
				const lowest = this.#lowestGap(items);
				// The gap lies wholly below it, or around it: the part below goes first.
				if (lowest && lowest.span.start < key) {
					// What lies above the group, or above the run when it ends before it, waits.
					const resume = lowest.span.end <= key ? lowest.span.end : key + 1n;
					const below = { start: lowest.span.start, end: min(lowest.span.end, key) };
					// The cursor hands out nothing below a group it handed out in key order, so any group
					// read while one is held lies below it and goes out first.
					if (items.held) throw new Error(`a group is held past ${key}`);
					items.held = read.group;
					return this.#takeGap(items, lowest.index, below, resume);
				}
				// A group handed out is no gap, even one a drop also named, as a cut group is.
				if (lowest && lowest.span.start === key) this.#cutGap(items, lowest.index, key, key + 1n);
				items.at = max(items.at, key + 1n);
				this.#fold(this.#delivered.runEnd(0n) ?? 0n);
				return read;
			}
			// Every gap below the declared end goes out before the end, but none past a group still
			// held.
			case "done":
			case "error": {
				const lowest = this.#lowestGap(items);
				if (lowest && !(items.held && items.held.start < lowest.span.start)) {
					return this.#takeGap(items, lowest.index, lowest.span, lowest.span.end);
				}
				return read;
			}
			case "drop":
				// Only a read with dispositions reports a drop, which this one finds through the record.
				throw new Error("an ordered read took a drop");
			default: {
				// What the read still owes lies above the gap, so the gap goes first. A group still held
				// lies below it, as handing it out or passing it settles.
				const lowest = this.#lowestGap(items);
				if (!lowest || (items.held && items.held.start < lowest.span.start)) return { kind: "idle" };
				const owed = this.#nextInRange(items.at);
				const ready = lowest.span.start <= items.at || owed === undefined || owed >= lowest.span.start;
				if (!ready || this.#gapHeld(items.at, lowest.span.end)) return { kind: "idle" };
				return this.#takeGap(items, lowest.index, lowest.span, lowest.span.end);
			}
		}
	}

	// Whether a time start still waiting below `end` holds back a gap an ordered read at `at` would
	// return, as #waitTimeStart holds a group: the group containing it may lie below the gap, and an
	// ordered read never goes back. A resumed reader asks its serving copy, whose runs it reads. Mirrors
	// the Rust `Cursor::poll_gap_held`.
	#gapHeld(at: bigint, end: bigint): boolean {
		if (this.#resume) return this.#resume.gapHeld(at, end);
		this.#settle();
		const start = max(max(this.#cursor.peek().start, this.#nextKey), at);
		return this.#waitTimeStart(start, end, this.#drift());
	}

	// The group held behind a gap, while the bounds still cover it, else the cursor's next. A group
	// read is settled, so no later cut or drop of it is a gap.
	#readHeld(items: Items): Recv {
		const held = items.held;
		if (held) {
			items.held = undefined;
			// One step: the cursor runs first, refusing every group past this one, then the group is
			// judged. A group below goes first, as the read never goes back, and a front's backfill is
			// asked. A closed track skips the run, draining what it holds before its abort. A failure
			// the run meets waits for the judgment: a group the ranges cover goes out first, and the
			// next read runs into it again. Mirrors the Rust `Ordered::read`.
			let failed: Recv | undefined;
			// What the run came to short of a group: it parked, or the read ended.
			let run: Recv | undefined;
			if (this.#state.closed.peek() === undefined) {
				const read = this.#tryNextGroup(held.start);
				if (read.kind === "group") {
					items.held = held;
					this.#settled(read.group.start, read.group.start + 1n);
					return read;
				}
				if (read.kind === "error") failed = read;
				else run = read;
			}
			// Settled, so a range the groups or an upstream answer placed since counts where it placed.
			// A refusal fails every read until the ranges change, this one included, keeping the group
			// for them to judge afresh.
			const refused = this.#settle() ?? this.#resume?.refused();
			if (refused) {
				items.held = held;
				return { kind: "error", error: refused };
			}
			// Only placed ranges count: a live join still waiting on a first group names every key.
			if (this.#placed(held.start)) return { kind: "group", group: held };
			// A range still to be placed may come to hold it: neither handed out nor passed until it
			// places, since it may or may not name it and the read never goes back. The cap or a declared
			// end does not end the wait, as an upstream still answers where the start lies; the track
			// closing does, as nothing places it any more. Whatever places it moves the window, and the
			// group finishing may rule it out, either waking the read. Without an end of its own, the
			// next key held past it bounds it.
			if (this.#mayHold(held.start, held.end ?? this.#keyAfter(held.start))) {
				items.held = held;
				return failed ?? { kind: "idle" };
			}
			// The bounds moved off it. With nothing the placed ranges cover above, it waits for them to
			// widen again, the read waiting or ending as the run capped at it saw, so it takes no group
			// past it; otherwise the read passes it. A closed track skipped the run, so it runs capped
			// now: a group below goes first, and a group past it, refused, stays buffered while the read
			// ends as the track did, keeping this one for a widening. Mirrors the Rust `Ordered::read`
			// and `Subscriber::held`.
			if (this.#placedIn(held.start, UNBOUNDED).length === 0) {
				let read = failed ?? run ?? this.#tryNextGroup(held.start);
				if (read.kind === "group") {
					items.held = held;
					this.#settled(read.group.start, read.group.start + 1n);
					return read;
				}
				if (read.kind === "idle" && run === undefined) {
					const closed = this.#readEnding();
					read = closed instanceof Error ? { kind: "error", error: closed } : this.#done();
				}
				// Either end keeps it, as the buffer keeps a group past the cap, for a widening to read.
				items.held = held;
				return read.kind === "done" || read.kind === "error" ? read : { kind: "idle" };
			}
			held.close();
			if (failed) return failed;
		}
		const read = this.#tryNextGroup();
		if (read.kind === "group") this.#settled(read.group.start, read.group.start + 1n);
		return read;
	}

	// Whether a range not yet placed may still come to hold `key`, which ends at time `end` if known,
	// within the bounds. A resumed reader asks its own window, which places a range once a copy does.
	// Mirrors the Rust `Subscriber::held`.
	#mayHold(key: bigint, end: bigint | undefined): boolean {
		const cursor = this.#cursor.peek();
		if (key < cursor.start || (cursor.end !== undefined && key >= cursor.end)) return false;
		// Once the track closed, nothing places a range any more.
		if (this.#state.closed.peek() !== undefined) return false;
		return (this.#resume ? this.#resume.window() : this.#window).mayHold(key, end);
	}

	// The first key buffered past `key`, on any copy for a resumed reader. Time starts resolve against
	// group keys, and no group spans another's start, so group `key` holds no time at or past it.
	// Mirrors the Rust `TrackState::key_after`.
	#keyAfter(key: bigint): bigint | undefined {
		if (this.#resume) return this.#resume.keyAfter(key);
		this.#buffer(key);
		// Buffered in key order, and every one past the held group, so this stops at the first.
		for (const group of this.#buffered()) if (group.start > key) return group.start;
		return undefined;
	}

	// Whether the placed ranges and the bounds name group `key`. Mirrors the Rust `Subscriber::held`.
	#placed(key: bigint): boolean {
		const cursor = this.#cursor.peek();
		if (key < cursor.start || (cursor.end !== undefined && key >= cursor.end)) return false;
		return (this.#resume ? this.#resume.window() : this.#window).placed(key, key + 1n).length > 0;
	}

	// The parts of `[start, end)` this reader's placed ranges and bounds cover now. Mirrors the Rust
	// `Subscriber::placed_in_range`.
	#placedIn(start: bigint, end: bigint): Run[] {
		const cursor = this.#cursor.peek();
		const from = max(start, cursor.start);
		const to = cursor.end === undefined ? end : min(end, cursor.end);
		if (from >= to) return [];
		return (this.#resume ? this.#resume.window() : this.#window).placed(from, to);
	}

	// Take every run the record gave up into the gaps waiting, in whatever order they come. A drop
	// replaces what it overlaps, and a skip was never a group, so it removes them. Runs come lowest
	// first, so one past every gap waiting is appended without copying the rest.
	#findGaps(items: Items): void {
		const earlier: DropRun[] = [];
		for (let dropped = this.#tryDrop(true); dropped; dropped = this.#tryDrop(true)) {
			const last = items.gaps.last;
			const gap: DropRun = { start: dropped.start, end: dropped.end, reason: dropped.reason };
			if (last && last.end > gap.start) earlier.push(gap);
			else if (gap.reason !== "skip") {
				if (last && last.end === gap.start && sameHole(last, gap)) last.end = gap.end;
				else items.gaps.push(gap);
			}
		}
		// The record reports each key once, even when different copies report out of order.
		if (earlier.length) {
			earlier.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
			items.gaps = new Queue(insertDrops([...items.gaps], earlier).filter((run) => run.reason !== "skip"));
		}
	}

	// The lowest gap waiting that the placed ranges and the bounds cover, as its index and the first
	// part of it they cover, since they may have moved since it was found. A gap they exclude waits, in
	// case they widen, and so does one only a range still to be placed may name, as a held group does.
	// Mirrors the Rust `Ordered::lowest_gap`.
	#lowestGap(items: Items): { index: number; span: Run } | undefined {
		for (let index = 0; index < items.gaps.length; index++) {
			const gap = items.gaps.at(index) as DropRun;
			const [span] = this.#placedIn(gap.start, gap.end);
			if (span) return { index, span };
		}
		return undefined;
	}

	// Pass every key below the bounded window's end for good, as an ordered read that ran out of it:
	// a group created there later is late, so later reads end at once too. Only below the cap: a read
	// that ran out under a lowered cap still owes what lies above it. Mirrors the Rust
	// `Cursor::pass_end`.
	#passEnd(): void {
		// A resumed reader's ranges resolve on the copy serving it.
		const window = this.#resume ? this.#resume.servingEnd() : this.#window.end();
		if (window === undefined) return;
		const cap = this.#cursor.peek().end;
		const end = cap === undefined ? window : min(cap, window);
		// Passing the keys hands them out as far as #delivered knows, so first take what the copies
		// gave up there, as a group handed out does.
		if (this.#resume) {
			for (const drop of this.#resume.takeDrops(this.#delivered, { passing: end })) {
				this.#queueResumedDrop(drop);
			}
		}
		const floor = this.#delivered.runEnd(0n) ?? 0n;
		this.#delivered.passBelow(end);
		const forgot = this.#delivered.runEnd(0n) ?? 0n;
		if (forgot > floor) this.#stoppedReading(floor, forgot);
		if (!this.#resume) this.#nextKey = max(this.#nextKey, end);
		this.#fold(forgot);
	}

	// Take `given` from the gap at `index` as an item, which the read has now moved past. What lies
	// below `given`, which the bounds leave out, and from `resume` on stay gaps.
	#takeGap(items: Items, index: number, given: Run, resume: bigint): Item {
		const error = this.#cutGap(items, index, given.start, resume);
		items.at = max(items.at, given.end);
		// Told once: no later drop of these keys is a gap again.
		this.#settled(given.start, given.end);
		// Passed for good, as a group handed out is: an ordered read never goes back, so no group
		// below its end is handed out after it, whether it lands late here or on a resumed
		// reader's copy, and a fill no longer owes it there.
		const floor = this.#delivered.runEnd(0n) ?? 0n;
		this.#delivered.passBelow(given.end);
		const forgot = this.#delivered.runEnd(0n) ?? 0n;
		if (forgot > floor) this.#stoppedReading(floor, forgot);
		if (!this.#resume) this.#nextKey = max(this.#nextKey, given.end);
		this.#fold(forgot);
		const landed = hooks.landed(this, given.start, given.end);
		return { kind: "gap", start: given.start, end: given.end, error, landed };
	}

	// Remove `[from, resume)` from the gap at `index`, returning its error.
	#cutGap(items: Items, index: number, from: bigint, resume: bigint): Error {
		const gap = items.gaps.at(index) as DropRun;
		const kept: DropRun[] = [];
		if (gap.start < from) kept.push({ ...gap, end: from });
		if (gap.end > resume) kept.push({ ...gap, start: resume });
		if (index === 0 && !kept.length) items.gaps.shift();
		else {
			const gaps = [...items.gaps];
			gaps.splice(index, 1, ...kept);
			items.gaps = new Queue(gaps);
		}
		return holeError(gap);
	}

	// Record `[start, end)` as settled: handed out, or told as a gap.
	#settled(start: bigint, end: bigint): void {
		start = max(start, this.#floor);
		if (start < end) {
			this.#reported.set(start, end, { start, end });
		}
	}

	// Reopen stale fill give-ups on a plain copy/reader whose judged budget is narrower than
	// `budget`, leaving already-reported final runs settled. Mirrors the Rust `Cursor::rejudge`.
	#rejudgeStaleGivenUp(budget: Budget): void {
		const widened: Run[] = [];
		for (const run of this.#staleGivenUp.all) {
			for (const [part, within] of budget.runs(run.start, run.end)) {
				if (within > run.budget) insertRun(widened, part.start, part.end);
			}
		}
		if (widened.length === 0) return;
		this.#staleGivenUp.clear(widened);
		let untold = false;
		for (const run of widened) {
			const start = max(run.start, this.#floor);
			if (start >= run.end) continue;
			const open = runGaps(this.#reported.overlapping(start, run.end), start, run.end);
			if (this.#items) {
				for (const rep of this.#reported.overlapping(start, run.end)) {
					if (rep.maxAge !== undefined) insertRun(open, max(rep.start, start), min(rep.end, run.end));
				}
			}
			for (const part of open) {
				cutRun(this.#givenUp, part.start, part.end);
				insertRun(this.#unjudged, part.start, part.end);
				if (this.#pending.first) {
					this.#pending = new Queue(
						[...this.#pending].flatMap((drop) =>
							drop.received || drop.maxAge === undefined
								? [drop]
								: removeRun([drop], part.start, part.end),
						),
					);
				}
				if (this.#items && this.#reported.overlapping(part.start, part.end).length > 0) {
					this.#reported.set(part.start, part.end);
					this.#items.gaps = new Queue(removeRun([...this.#items.gaps], part.start, part.end));
					untold = true;
				}
			}
		}
		if (untold) this.#dropsSeen = undefined;
	}

	// Reopen stale reports in the logical record after its resumed budget widens. Returned gaps
	// are overwritten as final reports, so they remain excluded across switches.
	#rejudgeResumed(): void {
		const resume = this.#resume;
		if (!resume) return;
		const withdrawable = this.#items !== undefined;
		if (!(withdrawable && this.#hasStaleReport) && !this.#pending.first && !resume.hasStaleDrops()) {
			this.#rejudged = undefined;
			return;
		}
		const budget = resume.gapBudget();
		const rev = resume.staleDropsRev();
		if (
			this.#rejudged &&
			this.#rejudged.withdrawable === withdrawable &&
			this.#rejudged.rev === rev &&
			this.#rejudged.budget.equals(budget)
		) {
			return;
		}
		this.#rejudged = { budget, withdrawable, rev };
		const reopenedReported: Run[] = [];
		if (withdrawable && this.#hasStaleReport) {
			let hasStale = false;
			for (const run of this.#reported.all) {
				if (run.maxAge === undefined) continue;
				for (const [part, within] of budget.runs(run.start, run.end)) {
					if (within > run.maxAge) reopenedReported.push(part);
					else hasStale = true;
				}
			}
			this.#hasStaleReport = hasStale;
		}
		const reopenedPending: Run[] = [];
		let pending: DropRun[] | undefined;
		if (this.#pending.first) {
			pending = [...this.#pending];
			for (const run of pending) {
				if (run.received || run.maxAge === undefined) continue;
				for (const [part, within] of budget.runs(run.start, run.end)) {
					if (within <= run.maxAge) continue;
					// Keys that count as delivered, as a fold leaves them, are never handed out again, so
					// withdrawing their verdict would leave them unanswered.
					for (const gap of this.#delivered.gaps(part.start, part.end))
						insertRun(reopenedPending, gap.start, gap.end);
				}
			}
		}
		const reopenedDrops = resume.rejudgeDrops(budget);
		if (reopenedReported.length === 0 && reopenedPending.length === 0 && reopenedDrops.length === 0) return;
		if (reopenedReported.length > 0) this.#reported.clear(reopenedReported);
		const reopened: Run[] = [];
		for (const run of reopenedReported) insertRun(reopened, run.start, run.end);
		const clipUntold = (runs: readonly Run[]): void => {
			for (const run of runs) {
				const start = max(run.start, this.#floor);
				if (start >= run.end) continue;
				for (const gap of runGaps(this.#reported.overlapping(start, run.end), start, run.end)) {
					insertRun(reopened, gap.start, gap.end);
				}
			}
		};
		clipUntold(reopenedPending);
		clipUntold(reopenedDrops);
		if (pending && reopenedPending.length > 0) {
			for (const run of reopenedPending) {
				pending = pending.flatMap((drop) =>
					drop.received || drop.maxAge === undefined ? [drop] : removeRun([drop], run.start, run.end),
				);
			}
			this.#pending = new Queue(pending);
		}
		if (reopened.length === 0) return;
		for (const run of reopened) {
			if (this.#items) this.#items.gaps = new Queue(removeRun([...this.#items.gaps], run.start, run.end));
			resume.untell(run.start, run.end);
		}
		resume.rescanDrops();
	}

	// Fold the record below `at`, where a key-order read is, into the floor, held below every run
	// still to report there: a run given up and not reported yet, and a gap found and not returned
	// that the read may still reach.
	// The record then holds only what lies ahead of the read, bounded however long it plays. A
	// session-fed read loses nothing, since every key it passed was handed out or reported; a group
	// a local track produces below the floor is told as nothing, where Rust, folding only under pool
	// pressure, would report it Old. A wire publisher's record is what its wire was told, which it
	// keeps.
	#fold(at: bigint): void {
		if (this.#wired) return;
		const items = this.#items;
		if (items) {
			// A gap the bounds left out below where the read is can never come in key order, and an
			// ordered read never goes back, so it is dropped rather than held for a widening.
			while (items.gaps.first && items.gaps.first.end <= items.at) items.gaps.shift();
			if (items.gaps.first && items.gaps.first.start < items.at) items.gaps.first.start = items.at;
			at = min(at, items.at);
		}
		for (const run of this.#pending) if (run.end > this.#floor) at = min(at, run.start);
		// A refusal this reader's fills met stays owed until #tryDrop tells it, as the Rust
		// `Misses::give_up` queues it: a front collects its copy's drops only after an ordered take
		// above it, which folds here first.
		if (at > this.#floor && this.#dropsSeen && this.#state.refused.peek().length > 0) {
			const cursor = this.#cursor.peek();
			const from = max(this.#floor, cursor.start);
			const limit = cursor.end === undefined ? at : min(at, cursor.end);
			// Sought, not scanned: a long read keeps every refusal it met, and they come lowest first.
			const feed = this.#refusalFeed();
			const refused = this.#state.refused.peek();
			const runs = feed ? this.#confirmedRefusals(from, limit, feed) : intersectDrops(refused, from, limit);
			for (const run of runs) {
				const parts = this.#window.missable(max(run.start, from), min(run.end, limit));
				const untold = parts.flatMap((part) =>
					runGaps(this.#reported.overlapping(part.start, part.end), part.start, part.end),
				);
				if (untold.length > 0) {
					at = min(at, untold[0].start);
					break;
				}
			}
		}
		if (at <= this.#floor) return;
		this.#floor = at;
		this.#reported.set(0n, at);
		this.#retireRefused(0n, at);
	}

	// Let go of the refusals in `[start, end)` this reader told, or passed below its floor, so a long
	// read keeps none it is done with. One still to tell stays until #tryDrop tells it.
	#retireRefused(start: bigint, end: bigint): void {
		const refused = this.#state.refused;
		const runs = refused.peek();
		const at = runsFrom(runs, start);
		if (at >= runs.length || runs[at].start >= end) return;
		// A reader that never looked at its drops has none to tell.
		if (!this.#dropsSeen) {
			refused.set(subtractRuns(runs, [{ start, end }]));
			return;
		}
		const told: Run[] = [];
		if (start < this.#floor) insertRun(told, start, min(end, this.#floor));
		for (const run of this.#reported.overlapping(max(start, this.#floor), end))
			insertRun(told, max(run.start, start), min(run.end, end));
		if (told.length > 0) refused.set(subtractRuns(runs, told));
	}

	// The key cursor passes `[start, end)` to hand out the group at `end`. Each key there that the
	// track owed and no group or drop accounts for was given up, whether the budget convicted it or
	// the tail's grace folded it, so it is stale. A wire-fed copy's feed owes every key from where it
	// starts, and a fill what this reader asked it for. Below the first group passed is where the
	// read joined, which is no gap.
	#passOwed(start: bigint, end: bigint, drift: Drift): void {
		const producer = this.#state.producer;
		if (start >= end || this.#nextKey === 0n || !this.#dropsSeen || !producer) return;
		const owed = [...intersect(this.#asked, start, end), ...intersect(this.#givenUp, start, end)];
		if (wireFed(producer)) owed.push(...this.#window.runs(max(start, feedFloor(producer) ?? 0n), end));
		// Only a drop that settles this reader reports the key; a stale verdict under a tighter budget
		// does not, so the key is still this reader's to give up.
		const { drops } = this.#state;
		const coverage = this.#coverage();
		const refusalFeed = this.#refusalFeed();
		if (refusalFeed) {
			// A widened feed under the old start can owe keys an ordered reader is aging out.
			for (const run of this.#deferredRefusals(refusalFeed, start, end))
				owed.push(...this.#window.runs(run.start, run.end));
		}
		for (const run of owed) {
			const own = this.#confirmedRefusals(run.start, run.end, refusalFeed);
			const given = givenUp(drops, own, run.start, run.end, drift.budget, coverage);
			// No group starts inside a whole one, so none was owed there.
			const lost = runGaps(given, run.start, run.end).flatMap((gap) =>
				outsideSpans(producer, gap.start, gap.end),
			);
			for (const passed of lost) {
				for (const [part, budget] of drift.budget.runs(passed.start, passed.end)) {
					this.#giveUp(part, staleHole(budget));
				}
			}
		}
	}

	// Hold `[start, end)` as given up by `drop`, its stale budget included, so it is never asked again
	// unless a budget wider than that takes it back. Mirrors the Rust `Misses::hold_verdict`.
	#adopt(start: bigint, end: bigint, drop: Hole): void {
		if (start >= end) return;
		const hole: Hole = { reason: drop.reason };
		if (drop.maxAge !== undefined) hole.maxAge = drop.maxAge;
		if (drop.cap !== undefined) hole.cap = drop.cap;
		this.#adopted = insertDrop(this.#adopted, start, end, hole);
	}

	// Keep a run the key cursor gave up, once the drop record started, so a read reports it.
	#giveUp(run: Run, hole: Hole): void {
		if (this.#reports) this.#pending = new Queue(insertDrop([...this.#pending], run.start, run.end, hole));
	}

	// The runs of `[start, end)` this reader has a verdict on: a drop that settles it, or what its
	// own fills answered, a group or a refusal within its budget, or it gave up. A stale verdict that does not settle it
	// is none: the reader asks the group again, and only that answer counts. Mirrors the Rust
	// `Misses::unanswered`.
	#verdicts(start: bigint, end: bigint, drift: Drift, coverage: Coverage): Run[] {
		const runs: Run[] = [];
		for (const drop of this.#state.drops.overlapping(start, end)) {
			const run = { ...drop, start: max(drop.start, start), end: min(drop.end, end) };
			for (const part of settled(run, drift.budget, coverage)) insertRun(runs, part.start, part.end);
		}
		for (const run of this.#confirmedRefusals(start, end, this.#refusalFeed())) {
			if (run.start < end && start < run.end) insertRun(runs, run.start, run.end);
		}
		for (const run of intersect(this.#givenUp, start, end)) insertRun(runs, run.start, run.end);
		for (const verdict of intersectDrops(this.#adopted, start, end)) {
			for (const part of settled(verdict, drift.budget, coverage)) insertRun(runs, part.start, part.end);
		}
		const timeline = this.#state.timeline;
		for (let i = lowerBound(timeline, start); i < timeline.length && timeline[i].start < end; i++) {
			const group = timeline[i];
			if (!failedGroup(group)) insertRun(runs, group.start, group.start + 1n);
		}
		return runs;
	}

	// In order, the group an unresolved time start resolves to comes first: it starts at or before that
	// time, below `key`, and may still land at or past the read's floor `start`, until the budget
	// gives up on it as on an owed group. Its landing, the answer placing the start, or that verdict
	// wakes the read; a closed track places the start.
	// Mirrors the Rust `Cursor::poll_time_start`.
	#waitTimeStart(start: bigint, key: bigint, drift: Drift): boolean {
		const producer = this.#state.producer;
		let waits = false;
		const coverage = this.#coverage();
		for (const time of this.#window.unresolvedIn(start, key)) {
			if (producer && answeredEmpty(producer, time)) continue;
			// Verdicts and drift only rule out later arrivals. An unread group already held
			// may still contain the time, so wait for placement even after its budget expires.
			if (this.#heldMayContain(start, time)) {
				waits = true;
				continue;
			}
			if (producer && wireFed(producer)) {
				const open = unaccounted(producer, start, time + 1n, (from, to) =>
					this.#verdicts(from, to, drift, coverage),
				);
				if (open === undefined) continue;
				if (open.folds !== undefined) this.#wakeAt(open.folds.since(Instant.ZERO).asNanos());
			}
			if (this.#staleAt(time, drift, true)) continue;
			waits = true;
		}
		if (waits) this.#state.waitingOrdered = true;
		return waits;
	}

	// Whether a buffered group may contain `time`: only one at the last key held at or below it can, as
	// no group spans another's start, unless its own end rules it out; and a range still to be placed
	// may come to hold it.
	#heldMayContain(floor: bigint, time: bigint): boolean {
		const held = this.#items?.held;
		if (held && floor <= held.start && held.start <= time) {
			const end = held.end ?? this.#keyAfter(held.start);
			if ((end === undefined || end > time) && this.#mayHold(held.start, end)) return true;
		}
		const groups = this.#buffered();
		const after = lowerBound(groups, time + 1n);
		const next = groups[after]?.start;
		for (let i = after - 1; i >= 0 && groups[i].start === groups[after - 1].start; i--) {
			const end = groups[i].end ?? next;
			if (groups[i].start >= floor && (end === undefined || end > time) && this.#mayHold(groups[i].start, end))
				return true;
		}
		return false;
	}

	// A missing group the subscription still owes holds sequence order until it lands,
	// is accounted for, or the same drift budget as a buffered group gives up on it.
	#waitOwed(start: bigint, end: bigint, drift: Drift): boolean {
		const producer = this.#state.producer;
		if (start >= end || !producer) return false;
		let owes = false;
		// A verdict extends only to the next budget, arrival or stamped successor.
		for (const [part] of drift.budget.runs(start, end)) {
			for (const run of this.#splitRun(part.start, part.end, drift)) {
				const owed = this.#firstOwed(producer, run.start, run.end);
				if (!owed) continue;
				owes = true;
				if (this.#holdsOrder(owed, drift)) return true;
			}
		}
		if (owes) return false;
		// A fill still owes a group below, which lands as a group does. Its staleness deadline wakes
		// the cursor too, so a fill that never answers cannot pin it.
		if (this.#askFills(start, end, drift) === undefined) return false;
		this.#state.waitingOrdered = true;
		return true;
	}

	// Whether a missing group the subscription owes in `[start, end)` under a budget wider than
	// `than` still holds sequence order: a stale group above it passes only the owed groups its own
	// budget gives up.
	#waitWider(start: bigint, end: bigint, drift: Drift, than: number): boolean {
		const producer = this.#state.producer;
		if (!producer) return false;
		for (const [part, budget] of drift.budget.runs(start, end)) {
			if (budget <= than) continue;
			for (const run of this.#splitRun(part.start, part.end, drift)) {
				const owed = this.#firstOwed(producer, run.start, run.end);
				if (owed && this.#holdsOrder(owed, drift)) return true;
			}
		}
		return false;
	}

	// The first missing group in `[start, end)` the live feed still owes this reader: only a hole in
	// its ranges is owed to it.
	#firstOwed(producer: Producer, start: bigint, end: bigint): { key: bigint; folds?: Instant } | undefined {
		for (const run of this.#window.runs(start, end)) {
			const owed = owedGroup(producer, run.start, run.end);
			const unconfirmed = this.#unconfirmedRefusal(run.start, owed?.key ?? run.end);
			if (unconfirmed !== undefined) return { key: unconfirmed };
			if (owed) return owed;
		}
		return undefined;
	}

	// Whether the owed group `owed` still holds sequence order within its budget, waking the read
	// when that may change.
	#holdsOrder(owed: { key: bigint; folds?: Instant }, drift: Drift): boolean {
		if (this.#staleAt(owed.key, drift, true)) return false;
		if (owed.folds !== undefined) this.#wakeAt(owed.folds.since(Instant.ZERO).asNanos());
		this.#state.waitingOrdered = true;
		return true;
	}

	// The first buffered candidate in range that the budget spares: the lowest for an ordered
	// take, else the first in the subscription's Group Order, as #tryRecvGroup picks it. An ordered
	// take may still wait on an owed hole below it, so a resumed reader must keep its place. An
	// arrival take passes a group missing its head, so its peek does too: a resumed reader picks
	// across copies by what each offers.
	#peekGroup(ordered: boolean): bigint | undefined {
		if (this.#resume) return this.#resume.peek(ordered, this.#delivered);
		this.#settle();
		const cursor = this.#cursor.peek();
		const start = ordered ? max(cursor.start, this.#nextKey) : cursor.start;
		const drift = this.#drift();
		// What a widened budget offers again, as the arrival take does first.
		if (!ordered) this.#reoffer(drift.budget);
		const groups = this.#buffered();
		const offers = (group: GroupConsumer) =>
			!this.#delivered.has(group.start) &&
			!this.#givesUp(group.start, drift) &&
			(ordered || (!this.#lacksHead(group) && !this.#superseded?.(group.start)));
		if (!ordered && this.#state.update.policy().order !== "ascending") {
			let index = lowerBound(groups, cursor.end ?? UNBOUNDED) - 1;
			while (index >= 0 && groups[index].start >= start) {
				const group = groups[index];
				if (!this.#window.contains(group.start)) {
					index = this.#pastExcluded(groups, group.start, false);
					continue;
				}
				if (offers(group)) return group.start;
				index--;
			}
			return undefined;
		}
		let index = lowerBound(groups, start);
		while (index < groups.length) {
			const group = groups[index];
			if (cursor.end !== undefined && group.start >= cursor.end) return undefined;
			if (!this.#window.contains(group.start)) {
				index = this.#pastExcluded(groups, group.start, true);
				continue;
			}
			if (offers(group)) {
				if (ordered && this.#waitTimeStart(start, group.start, drift)) return undefined;
				return group.start;
			}
			index++;
		}
		return undefined;
	}

	// The synchronous half of #nextGroup. A group at or past `admit` stays next, and the read reports
	// idle, as the Rust `Subscriber::poll_group_in` refuses one outside its bounds.
	#tryNextGroup(admit?: bigint): Recv {
		const recv = this.#resume ? this.#tryResumed(true, false, admit) : this.#tryNextBuffered(admit);
		// One cursor: the frame helpers must not keep draining a group this read just
		// moved past, or interleaved reads would run backwards.
		if (recv.kind === "group" && this.#frameGroup && this.#frameGroup.start < recv.group.start) {
			this.#frameGroup.close();
			this.#frameGroup = undefined;
		}
		return recv;
	}

	#tryNextBuffered(admit?: bigint): Recv {
		const refused = this.#settle();
		if (refused) return { kind: "error", error: refused, refused: true };
		this.#state.waitingOrdered = false;
		this.#fillWait = false;
		const groups = this.#buffered();
		const cursor = this.#cursor.peek();
		let start = max(cursor.start, this.#nextKey);
		// It passed the groups it never buffered below there too, outside every range it read so far.
		const deferred = this.#state.deferred;
		if (deferred && deferred.start < start)
			this.#state.deferred = start < deferred.end ? { start, end: deferred.end } : undefined;
		// A group landing after the read passed its key is old: the read never goes back.
		for (let group = groups[0]; group && group.start < start; group = groups[0]) {
			groups.shift();
			group.close();
			// The record tells nothing twice, so a key already handed out or given up stays told.
			this.#giveUp({ start: group.start, end: group.start + 1n }, late());
		}
		// One anchor for the whole pass, so walking a backlog off stays linear.
		const drift = this.#drift();

		for (let index = 0; ; ) {
			const group = groups[index];
			if (!group || (cursor.end !== undefined && group.start >= cursor.end)) break;
			// Out of range for now, but kept until the cursor passes it: an anchor still
			// resolving, or an update widening the ranges, may take it in.
			if (!this.#window.contains(group.start)) {
				index++;
				continue;
			}
			// Refused: it stays next, unjudged, so nothing behind it is passed either, not even as
			// stale or headless. Judged after the ranges, as the Rust peek is.
			if (admit !== undefined && group.start >= admit) return { kind: "idle" };
			// Let go once past the max age with nothing to judge it, as #tryRecvGroup does: the cursor
			// stays put, so the key reads as a miss a fill asks upstream. Letting it go already took
			// its mirror out of this buffer in place, so the walk stays at `index`.
			if (this.#expires(group.start)) {
				group.close();
				continue;
			}
			// Every frame this group could still hold is past the budget, so keep
			// scanning: one pass walks a whole backlog off rather than replaying it.
			const stale = this.#givesUp(group.start, drift);
			if (stale) {
				// Passing it passes the owed keys below it too, which the budget gives up with it, but
				// for one a wider budget still holds, and for the group a time start below it resolves
				// to, judged by its own budget.
				if (this.#waitTimeStart(start, group.start, drift)) return { kind: "idle" };
				if (this.#waitWider(start, group.start, drift, drift.budget.at(group.start))) return { kind: "idle" };
				this.#passOwed(start, group.start, drift);
				this.#giveUp(
					{ start: group.start, end: group.start + 1n },
					staleHole(namedFor(drift, group.start, stale)),
				);
				const passed = this.#nextKey;
				this.#pass(groups, index);
				// The cursor passed what lies below it, which a fill no longer owes this reader.
				this.#stoppedReading(passed, this.#nextKey);
				// Holes below a skipped group are undeliverable, even ones the wall clock
				// still spares because their successor arrived late.
				start = this.#nextKey;
				index = 0;
				group.close();
				continue;
			}
			if (this.#waitTimeStart(start, group.start, drift)) return { kind: "idle" };
			// One kept past its budget waits on no hole below it that budget covers, as a group given up
			// passes them.
			const overtaken = this.#keeps(group.start) && this.#staleAt(group.start, drift);
			const waits = overtaken
				? this.#waitWider(start, group.start, drift, drift.budget.at(group.start))
				: this.#waitOwed(start, group.start, drift);
			if (waits) return { kind: "idle" };
			// A group missing its head comes from the fill asked for it, in its turn.
			if (this.#lacksHead(group)) {
				if (this.#askHead(group.start)) {
					// Its staleness deadline wakes the cursor, as for any owed hole.
					this.#fillWait = true;
					return { kind: "idle" };
				}
				// Given up: past it, as past any group no fill can serve, and the owed keys below it.
				this.#passOwed(start, group.start, drift);
				this.#giveUp({ start: group.start, end: group.start + 1n }, headless());
				const passed = this.#nextKey;
				this.#pass(groups, index);
				this.#stoppedReading(passed, this.#nextKey);
				start = this.#nextKey;
				index = 0;
				group.close();
				continue;
			}
			this.#passOwed(start, group.start, drift);
			this.#pass(groups, index);
			this.#handOut(group.start, true);
			this.#fly(group);
			return { kind: "group", group: this.#guard(group) };
		}

		const closed = this.#readEnding();
		if (closed instanceof Error) return { kind: "error", error: closed };
		// A clean close completes this range, retaining groups a later cap raise can read. What it
		// misses there is judged first, which starts no fill on a closed track.
		if (closed !== undefined) {
			this.#askFills(start, cursor.end ?? UNBOUNDED, drift);
			return this.#done();
		}
		// Nothing buffered: ask a fill for what this reader misses, and wait while one owes it.
		if (this.#askFills(start, cursor.end ?? UNBOUNDED, drift) !== undefined) {
			// Its staleness deadline wakes the cursor, as for any owed hole.
			this.#state.waitingOrdered = true;
			return { kind: "idle" };
		}
		const end = this.#state.end.peek()?.at;
		// A time start still looked up may yet take in a group held already.
		if (this.#window.lookups().length > 0 || this.#parksOnAnswer()) return { kind: "idle" };
		if (this.#exhausted()) {
			this.#passEnd();
			return { kind: "done" };
		}
		const cut = this.#cutEnd();
		if (cut) return cut;
		if (
			!this.#parked(groups) &&
			!this.#starting(groups, start) &&
			(this.#complete() || (end !== undefined && start >= finalKey(end)))
		) {
			return this.#done();
		}
		return { kind: "idle" };
	}

	/**
	 * Reads the next frame across groups, in sequence order, with its group and frame numbers.
	 * Treat the returned frame bytes as read-only; they are shared with other consumers.
	 *
	 * Groups are acquired through the same key cursor as {@link Ordered.nextGroup},
	 * so frames never run backwards: a late lower-key group is skipped, and so is
	 * one every frame of which its live range's {@link Live.max} proves is too old. A group that
	 * fails, for any reason, is a gap the cursor reads past, resyncing from the next group; only
	 * the track's own end throws.
	 */
	async #readFrame(): Promise<({ group: bigint; frame: number } & Frame) | undefined> {
		for (;;) {
			if (!this.#frameGroup) {
				this.#frameGroup = await this.#nextGroup();
				if (!this.#frameGroup) return undefined;
			}
			const group = this.#frameGroup;

			let next: ({ index: number } & Frame) | undefined;
			try {
				next = await group.readFrameIndex();
			} catch {
				// A failed group is that group's gap: resync from the next one. Only the track's
				// own end, from the next group read, ends this one, after any group it finished.
				this.#frameGroup = undefined;
				group.close();
				continue;
			}

			if (next) {
				return {
					group: group.start,
					frame: next.index,
					payload: next.payload,
					timestamp: next.timestamp,
				};
			}

			// The group is exhausted (or the budget abandoned its stall); move on.
			this.#frameGroup = undefined;
			group.close();
		}
	}

	/**
	 * Read this track's groups in sequence order instead of arrival order.
	 *
	 * Both cursors draw from the same buffer, so a track is read one way or the other: this
	 * hands the subscription to the returned {@link Ordered} and leaves this handle inert.
	 * {@link recvGroup} throw afterwards. Throws once a
	 * {@link recvGroup} call has already committed the track to arrival order.
	 *
	 */
	ordered(): Ordered {
		if (this.#mode === "ordered") throw new Error("track is already read in sequence order");
		if (this.#mode === "arrival") throw new Error("track is already read in arrival order");
		this.#mode = "ordered";
		return makeOrdered(this);
	}

	/**
	 * Ask the publisher for a group starting after the newest one this node holds, judged by the
	 * track's {@link Info.refresh}, resolving once the request is sent. Mirrors the Rust
	 * `Subscriber::refresh`.
	 *
	 * The request is made now. It is sent once the newest group is old enough, when whatever
	 * serves this node's copy reads it: the session forwarding it upstream, or a local publisher
	 * watching {@link Demand.refresh}. Concurrent requests coalesce into one, and all of them
	 * resolve when it is sent. Aborting `options.signal` before then withdraws this caller's
	 * request and rejects with the signal's reason; one already sent stays sent. It resolves at
	 * once when there is nothing to send: a track that does not refresh, a ratio the newest group
	 * is under, a track with no group yet (whose first is already asked for), or a request
	 * already sent. It also resolves when a newer group lands first, which answers it. It rejects
	 * if the track closes before then. A resumed reader asks the copy serving it, and asks the next
	 * one if that copy closes first.
	 *
	 * The answer arrives like any other group: the first group this subscriber receives that
	 * starts after the newest held when it was called. A group already on its way when the
	 * request reached the publisher answers it, so across hops "made after this call" is best
	 * effort; a reader that needs that puts its own marker in the frame.
	 */
	refresh(options?: RefreshOptions): Promise<void> {
		if (this.#resume) return this.#resume.refresh(options?.signal);
		const producer = this.#state.producer;
		if (options?.signal?.aborted) return Promise.reject(options.signal.reason);
		return producer ? hooks.requestProducer(producer, options?.signal) : Promise.resolve();
	}

	// Edit the ranges by key, as `hooks.editSubscriber` does: only the ranges it adds resolve, and
	// every other stays where it resolved. Mirrors the Rust `Subscriber::edit`.
	#edit(edit: Edit): void {
		const add = edit.add.map(([key, range]) => [key, rangesOf([range])[0]] as const);
		const order = this.#state.update.policy().order;
		const moved = this.#state.update.edit({ retire: edit.retire, add, placed: edit.placed });
		const reordered = order !== this.#state.update.policy().order;
		if (moved) this.#awaitsAnswer = (this.#awaitsAnswer && this.#window.reaching) || this.#unanswered();
		// A refused time start resolves every range again, as the Rust `Filter::stale` has it.
		if (moved && this.#refusal) this.#resolve();
		else if (
			moved &&
			this.#window.edit(edit.retire, add, this.#latestGroup(), this.#holdings(), (key) =>
				this.#state.update.placed(key),
			)
		) {
			// Leaves the lookups the retired ranges asked, which a settled window never reads again.
			if (this.#lookups.length > 0) this.#lookUp();
			this.#moved();
		} else this.#ask();
		// A fill's order follows its readers, so its handler wakes to serve the new first group.
		if (reordered) this.#fillsMoved();
	}

	/**
	 * Update this subscription's options (e.g. a range's priority), triggering a SUBSCRIBE_UPDATE to the
	 * publisher. Replacing the ranges resolves them again, without redelivering a group read
	 * while they held it throughout; ranges replaced off a group may forget it, so ranges holding
	 * it again may hand it out again, as a new subscription would. An arrival reader can receive
	 * the unread groups it still holds that the new ranges take in. Changing only a live join's
	 * {@link Live.max} keeps where it joined, and a wider one offers the held groups it had skipped.
	 * Mirrors the Rust `Subscriber::update`.
	 */
	update(options: Subscription) {
		this.#update(options, true);
	}

	// {@link update}, keeping a live join whose max alone changed where it joined only with `retune`;
	// without, as a subscription restated whole, every range is placed afresh. Mirrors the Rust
	// `Subscriber::replace`.
	#update(options: Subscription, retune: boolean): void {
		const subscription = subscriptionDefaults(options);
		const order = this.#state.update.policy().order;
		const replaced = this.#state.update.set(subscription, retune);
		const reordered = order !== this.#state.update.policy().order;
		if (replaced) this.#awaitsAnswer = (this.#awaitsAnswer && this.#window.reaching) || this.#unanswered();
		if (replaced === "replaced" || (replaced && this.#refusal)) this.#resolve();
		else if (
			// Only a policy or a live join's max changed: each keeps where it resolved.
			replaced &&
			this.#window.edit([], replaced, this.#latestGroup(), this.#holdings(), (key) =>
				this.#state.update.placed(key),
			)
		)
			this.#moved();
		else this.#ask();
		// A fill's order follows its readers, so its handler wakes to serve the new first group.
		if (reordered) this.#fillsMoved();
	}
}

/**
 * A {@link Subscriber} that reads groups in sequence order.
 *
 * Created by {@link Subscriber.ordered}, which takes the subscription over: the two
 * cursors draw from one buffer, so a track is read one way or the other and never both.
 * Every group this returns has a higher key than the last, so a late arrival is
 * reported as a gap rather than delivered out of turn, as is every group the read gives up on
 * (see {@link Ordered.nextGroup}).
 *
 * A live range's {@link Live.max} applies as it does on the arrival cursor, and only to avoid
 * blocking: a group that landed since the join is returned in order however far newer ones ran
 * ahead, and one the read would wait for is given up past the budget. The wall clock
 * starts at the next arrival. Media time measures from a whole group's end or the lowest
 * known timestamp in any higher group, even across holes. The budget follows a
 * group already handed out too: a stalled group's pending frame read rejects once newer
 * content has pulled that far ahead, after every frame already here.
 *
 * A history or VOD read asks a key range, which never goes stale. A subscribed track waits for a
 * missing group the feed still owes, within the budget, or until it resolves without one.
 * Local tracks skip missing groups. An unlimited or long budget
 * only avoids blocking where the feed signals its gaps: moq-lite, whose publisher sends
 * `SUBSCRIBE_DROP` for every group it won't deliver, or an ordered moq-transport FETCH.
 * Over a moq-transport SUBSCRIBE, which signals no gaps, that wait can last until the
 * track ends.
 */
export class Ordered {
	/** The lowest resolved start of the ranges as of the last read. See {@link Subscriber.floor}. */
	floor(): bigint | undefined {
		return this.#subscriber.floor();
	}

	/** The track name. */
	readonly name: string;

	#subscriber: Subscriber;

	private constructor(subscriber: Subscriber) {
		this.name = subscriber.name;
		this.#subscriber = subscriber;
	}

	static {
		makeOrdered = (subscriber) => new Ordered(subscriber);
	}

	/** Resolve this track's immutable publisher properties; see {@link Subscriber.info}. */
	// fallow-ignore-next-line unused-class-member
	info(): Promise<Info> {
		return this.#subscriber.info();
	}

	/** Settles once the track closes; see {@link Producer.closed}. */
	get closed(): GetPromise<Error | null> {
		return this.#subscriber.closed;
	}

	/** This subscriber's current options, including defaults and the last {@link update}. */
	get subscription(): Getter<Subscription | undefined> {
		return this.#subscriber.subscription;
	}

	/** The largest location; see {@link Subscriber.largest}. */
	largest(): Promise<Position | undefined> {
		return this.#subscriber.largest();
	}

	/** The publisher's answer to the subscription; see {@link Subscriber.answered}. */
	answered(): Promise<Position | undefined> {
		return this.#subscriber.answered();
	}

	/** Resolve with the track's exclusive end once known; see {@link Subscriber.finished}. */
	finished(): Promise<Position> {
		return this.#subscriber.finished();
	}

	/**
	 * Whether the publisher declared every start in `[start, end)` skipped, never to be produced
	 * (which {@link Producer.appendGroup} does between groups), so no group can arrive there: true
	 * for an empty range. Unlike the gaps, this ignores the ranges. A copy knows only the skips its
	 * wire forwarded.
	 *
	 * What tells a reader that nothing lies between two groups, or before a track's first. It
	 * knows only the skips recorded so far, so `false` means "not known skipped": a skip still in
	 * flight reads `false`, as does one a local producer's cache expired below its edge. Mirrors
	 * the Rust `Ordered::is_skipped`.
	 */
	isSkipped(start: bigint, end: bigint): boolean {
		return this.#subscriber.isSkipped(start, end);
	}

	/**
	 * Limit subsequent reads to these groups and return this reader for chaining; see
	 * {@link Subscriber.withRange}. An ordered read never goes back, so lowering the floor
	 * below a group it already returned offers nothing, not even a gap it passed while the
	 * range left it out.
	 *
	 * @internal Wire layers only: a local filter wastes the bandwidth of what it drops.
	 */
	withRange(groups: Groups): this {
		this.#subscriber.withRange(groups);
		return this;
	}

	/** Update this subscription's options; see {@link Subscriber.update}. */
	update(options: Subscription) {
		this.#subscriber.update(options);
	}

	/** Ask for a group newer than the newest held; see {@link Subscriber.refresh}. */
	refresh(options?: RefreshOptions): Promise<void> {
		return this.#subscriber.refresh(options);
	}

	/** Close the track (optionally with an error), closing any pending groups. Idempotent. */
	close(abort?: Error) {
		this.#subscriber.close(abort);
	}

	/**
	 * Return the next group with a strictly-greater sequence number than the last returned,
	 * passing any gap {@link nextItem} would report below it. Mirrors the Rust `next_group`.
	 *
	 * Late arrivals (key at or below the last returned) are silently skipped. A live range's
	 * {@link Live.max} bounds only how long this waits for a group (the default subscription's zero
	 * never waits behind a newer one): every group that landed since the join is returned. Like {@link Subscriber.recvGroup}, a read whose ranges all end
	 * finishes once nothing in them is left to deliver; on a local track that includes a key
	 * below a group the producer created, which this read hands out first. Later reads return `undefined`
	 * immediately too; widening the ranges with {@link update} reads on above the end the read
	 * passed (or the cap, when that was lower), so a group created below that end afterward is
	 * never handed out.
	 */
	nextGroup(): Promise<GroupConsumer | undefined> {
		return ordered_.nextGroup(this.#subscriber);
	}

	/**
	 * Take the next group as {@link nextGroup} would, without waiting: `undefined` when nothing
	 * is deliverable right now, which is not by itself the end of the track. Mirrors the Rust
	 * `poll_next_group`.
	 */
	tryNextGroup(): GroupConsumer | undefined {
		for (;;) {
			const item = this.tryNextItem();
			if (item?.kind !== "gap") return item?.group;
		}
	}

	/**
	 * The next group, as {@link nextGroup} returns it, or a gap this reader gave up on below it.
	 * Mirrors the Rust `next_item` and its `Item`.
	 *
	 * A gap is every group the publisher or a relay dropped, the transport evicted, a {@link Live.max}
	 * aged out, a fill could not find, or that landed after the read passed its key. It carries
	 * the keys it spans and is returned once, after any group the read still owes below it and
	 * before the next group above it, or when the track ends. Keys the publisher declared skipped
	 * were never groups, so they are no gap, and nor is a key a local track never produced.
	 * Unlike Rust, nor is a group a local track produces after the read moved past its key: the
	 * read keeps no record below where it is, so its memory stays bounded. A session-fed track
	 * reports such a key at the latest when the read passes it.
	 */
	nextItem(): Promise<Item | undefined> {
		return ordered_.nextItem(this.#subscriber);
	}

	/**
	 * Take the next item as {@link nextItem} would, without waiting: `undefined` when nothing
	 * is ready right now, which is not by itself the end of the track. Mirrors the Rust
	 * `poll_next_item`.
	 */
	tryNextItem(): Item | undefined {
		const recv = ordered_.tryItem(this.#subscriber);
		switch (recv.kind) {
			case "group":
			case "gap":
				return recv;
			case "error":
				throw recv.error;
			case "done":
				return undefined;
			default:
				return undefined;
		}
	}

	/**
	 * The next run of group keys `[start, end)` the publisher declared skipped, within this
	 * subscription's placed ranges. Mirrors the Rust `Ordered::next_skip`.
	 *
	 * Opt-in: readers that never call this keep no skip cursor. Unlike {@link nextItem}, this
	 * channel is independent of the key-ordered cursor, so a late skip (one replacing an earlier
	 * drop or aged-out gap below a group already handed out) is still reported here and may lie
	 * below keys already returned, overriding the earlier gap. Each skipped key is normally
	 * yielded once; under memory pressure a coalesced run may overlap an earlier one, so callers
	 * should union returned runs idempotently.
	 *
	 * Resolves to `undefined` once the track has closed and every recorded skip has been drained.
	 */
	nextSkip(): Promise<Skip | undefined> {
		return ordered_.nextSkip(this.#subscriber);
	}

	/**
	 * Take the next declared skip run as {@link nextSkip} would, without waiting: `undefined` when
	 * none is ready right now, which is not by itself the end of the track. Mirrors the Rust
	 * `Ordered::poll_next_skip`.
	 */
	tryNextSkip(): Skip | undefined {
		return ordered_.trySkip(this.#subscriber);
	}

	/**
	 * Read the next frame across groups, in sequence order, with its group and frame numbers.
	 * Mirrors the Rust `Ordered::read_frame`.
	 *
	 * Rides the same cursor as {@link nextGroup} and shares this handle's contract: a
	 * buffered backlog is drained in full up to the point a {@link Live.max} proves it useless.
	 * Taking a group there abandons what is left of the one this was reading.
	 *
	 * A group that ends early is a gap this read continues past, whatever ended it: the budget
	 * giving up on it, the cache evicting it, or its publisher aborting it. So a reader of the
	 * latest value never handles a group's error; read with {@link nextItem} and each group's own
	 * `readFrame` to learn why one failed. Otherwise it ends as {@link nextGroup} does: a track
	 * that aborted still hands out the groups it finished before its error.
	 *
	 * A promise cannot be cancelled, so keep a pending one instead of reading again: it still
	 * takes the next frame. Treat the returned frame bytes as read-only; they are shared with
	 * other consumers.
	 *
	 * @example
	 * ```ts
	 * // The latest value of a track, such as a snapshot or a renewed token.
	 * const tokens = broadcast.track("token").subscribe().ordered();
	 * for (let next = await tokens.readFrame(); next; next = await tokens.readFrame()) {
	 *     console.log(new TextDecoder().decode(next.payload));
	 * }
	 * ```
	 */
	readFrame(): Promise<
		| ({
				/** The key of the frame's group. */
				group: bigint;
				/** The frame's position within its group, from 0. */
				frame: number;
		  } & Frame)
		| undefined
	> {
		return ordered_.readFrame(this.#subscriber);
	}
}
