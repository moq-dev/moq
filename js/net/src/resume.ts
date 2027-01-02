/**
 * Serve a front's logical track straight from its routes' copies. Mirrors `model::resume` in
 * `rs/moq-net`.
 *
 * A {@link Front} is one broadcast served through one route at a time: the origin re-sources it
 * when another route of the same identity takes over, since routes with one identity serve one
 * stream and so hold the same groups and frames. A reader of a logical track reads the
 * serving route's copy directly, through its own subscription: nothing is copied, and with one
 * route it is a passthrough.
 *
 * When the front switches, each reader subscribes to the new copy from the newest group it
 * handed out. A replaced copy keeps delivering until the new copy delivers its first group, then
 * is bounded just below it (or at the newest group handed out, if later), so a group only the old
 * route got after the switch is not lost. It is kept while it may still deliver a group under its
 * bound the reader lacks (unread, or still landing within the grace a passed group is waited for),
 * and while a group still read is read from it or may continue from it (it holds that group, or may
 * yet get it). Nothing under the bound is waited for past the reader's budget.
 *
 * A new copy is asked from where the reader got to, so it never has the groups below the reader's
 * local floor that the copies it replaced cached. Lowering that floor asks the newest route for
 * them through a backfill: another copy of that route, bounded to the groups the floor newly
 * covers, and kept like a replaced copy. A switch asks the same way for the groups below where the
 * reader got to that it still lacks, from the lowest one: one late, reordered, or in flight on the
 * replaced route still arrives within the reader's budget, as it would on one cursor. An ordered
 * read counts that budget once for each gap, from when a group above it first arrived, however many
 * routes it is switched through meanwhile.
 *
 * A group carries on across the switch through its {@link Recover}: once its copy stalls while a
 * newer route serves, it continues from the serving route's copy of the same group at the same
 * frame, found in that copy's cache or fetched from it. An open frame asks from its own
 * index, since the group cursor has already advanced and only the reader knows the byte offset.
 * Once its copy fails, any other copy still holding the group continues it first, since a
 * group's name fixes its content.
 *
 * A group is handed out once however many copies deliver it: the reader skips any key its
 * subscriber already handed out, the same record that keeps a direct reader from taking a
 * re-created group twice.
 *
 * A reader asked for dispositions reports what the serving copy gave up, other than a route
 * failure, once no copy it replaced may still deliver it, and counts it as handed out so no copy
 * serves it later.
 *
 * The logical track ends cleanly once its serving copy does and no group the reader lacks may
 * still land below that end on a copy it replaced. Its `closed` settles, and the reader keeps each
 * copy only while it holds something left to read, as a direct reader keeps its buffer. It follows
 * the route only for the groups still read, so one whose route dies continues from the copy served
 * next, and leaves it once it holds nothing left to read. Its end is the first one any copy
 * declared, which a later mid-group end may refine; a copy declaring another breaks the track's
 * identity, which hurts only its own broadcast, so nothing checks that copies agree.
 *
 * @module
 */
import { Duration, Instant, now, sleepUntil } from "@moq/clock";
import { type Dispose, type Getter, race, Signal } from "@moq/signals";
import type { Audience } from "./bandwidth.ts";
import * as broadcast from "./broadcast.ts";
import { Cover } from "./cover.ts";
import type * as datagram from "./datagram.ts";
import { DatagramFront } from "./datagram_front.ts";
import { Delivered } from "./delivered.ts";
import { samePlaced } from "./demand.ts";
import { Dropped, NotFound, Retry, retry, StreamCode, StreamError } from "./error.ts";
import type { Consumer as GroupConsumer } from "./group.ts";
import {
	type Ask,
	after,
	type Coverage,
	type Dispositions,
	type DropRun,
	type Expiry,
	type FoldTerms,
	finalKey,
	type GroupRecover,
	type Held,
	hooks,
	insertDrops,
	insertRun,
	type KeptRead,
	type Land,
	LegacyDrop,
	NO_MAX_DELAY,
	type ReadCursor,
	type RecoverCause,
	type Recv,
	type Replacement,
	type ResumeShell,
	type ResumeSource,
	type Run,
	removeRun,
	runGaps,
	type SkipProofs,
	type SkipRunCursor,
	type SkipsSeenState,
	type SourceStart,
	settles,
	skipHole,
	staleHole,
	subtractRuns,
	type Within,
} from "./internal.ts";
import { grace, Ledger, MAX_RUNS } from "./ledger.ts";
import { type Kind, keyOf, type Lister, type Tracks, type TracksUpdate } from "./listing.ts";
import type * as Meta from "./meta.ts";
import { Queue } from "./queue.ts";
import { Examined, type Judge, setup } from "./rival.ts";
import { closing, Incompatible, streamFailed, unroutable } from "./route_error.ts";
import { Skips } from "./skips.ts";
import { budget, live, Standby } from "./standby.ts";
import type { Timescale } from "./time.ts";
import * as track from "./track.ts";
import { max, min, UNBOUNDED } from "./util/key.ts";
import {
	AT_KEYS,
	asked,
	type Budget,
	EMPTY,
	isEmpty,
	isLive,
	policyOf,
	type Resolved,
	rangesPolicy,
	rangeTime,
	sameSpans,
	UNHELD,
	Window,
	widest,
	withPolicy,
} from "./window.ts";
import { type Broadcast as BroadcastWire, type FetchOptions, metaWireOf, registerWire, wireOf } from "./wire.ts";

/**
 * Whether `err` is the route failing to deliver rather than judging what it carried, so a new copy
 * may fix it. Mirrors the Rust `Error::retryable`.
 *
 * @internal
 */
export function routeFailed(err: Error): boolean {
	return retry(err) !== Retry.Never;
}

// A local broadcast's producer closing unfinished ends that track rather than failing a route:
// a same-name replacement track on the local broadcast must not continue a dropped producer.
function localDropped(err: Error, source: Source): boolean {
	return source.local && err instanceof Dropped;
}

// Whether `err` from `source` is a retryable route/delivery failure rather than a terminal verdict.
function sourceFailed(err: Error, source: Source): boolean {
	return routeFailed(err) && !localDropped(err, source);
}

// Whether `err` from `source` judges its route rather than the track: a received route that lost
// the content refuses nothing, and the read waits for the next route. A local broadcast's word is
// the track's verdict. Mirrors the Rust front's `strands`.
function strands(err: Error, source: Source): boolean {
	return unroutable(err) && !source.local;
}

// A reset gives up this delivery, without judging the group's content.
function deliveryLoss(error: Error): boolean {
	return (
		error instanceof StreamError &&
		(error instanceof LegacyDrop ||
			error.code === StreamCode.TooFarBehind ||
			error.code === StreamCode.DeliveryTimeout ||
			error.code === StreamCode.Evicted)
	);
}

// Charge at issue, including a reset before the first frame. Progress cannot
// replenish the allowance: replaying a compressed prefix would cost quadratic work.
// Only an unroutable refusal gives its charge back: with no route to ask, it sent
// nothing the limit bounds.
class Attempts {
	#route?: number;
	#count = 0;

	take(route: number, failure: Error): void {
		if (route !== this.#route) {
			this.#route = route;
			this.#count = 0;
		}
		if (this.#count === 2) throw failure;
		this.#count++;
	}

	spent(route: number): boolean {
		return route === this.#route && this.#count === 2;
	}

	refused(route: number, error: Error): void {
		if (route === this.#route && unroutable(error)) this.#count--;
	}
}

// A copy's delivery failure says nothing about its content. A terminal track verdict does.
// Mirrors the Rust `copy_failed`, treating a local producer's Dropped as terminal.
function copyFailed(copy: Copy): boolean {
	const error = copy.sub.closed.peek();
	return error instanceof Error && sourceFailed(error, copy.source);
}

// Whether the copy's route failed, even after its declared end settled, which ends its readers
// cleanly: a group it closed short may hold more on the route replacing it. Only a route going
// away counts then: a subscription reset alone leaves the route serving, and nothing replaces
// it. Mirrors the Rust `route_lost`, whose copies abort after their end only with the session.
function routeLost(copy: Copy): boolean {
	const aborted = hooks.trackAborted(copy.sub);
	return copyFailed(copy) || (aborted !== undefined && closing(aborted));
}

// Whether the copy's route finished the track and still answers. While no other route serves, that
// makes its word on each group final: every route serves what one publisher wrote, and the publisher
// is done. Waiting for a route only staged instead can last as long as a dead session goes unnoticed.
// Mirrors the Rust `copy_finished`.
function copyFinished(copy: Copy): boolean {
	return copy.sub.closed.peek() === null && hooks.subscriberEnd(copy.sub) !== undefined && !routeLost(copy);
}

// Every `track.Info` field, so one added later fails to compile until it is listed here. `ietf` is
// compared, like Rust's moq-transport `properties`.
const INFO_FIELDS = Object.keys({
	compression: true,
	timescale: true,
	maxAge: true,
	priority: true,
	refresh: true,
	ietf: true,
} satisfies Record<keyof track.Info, true>) as (keyof track.Info)[];

/** Two copies claiming the same content must agree on all of it, like Rust's `Info` equality. */
function compatible(a: track.Info, b: track.Info): boolean {
	return INFO_FIELDS.every((field) => {
		const [l, r] = [a[field], b[field]];
		if (field === "refresh") {
			const [x, y] = [a.refresh.interval, b.refresh.interval];
			return a.refresh.ratio === b.refresh.ratio && (x === null || y === null ? x === y : x.eq(y));
		}
		return Duration.is(l) && Duration.is(r) ? l.eq(r) : l === r;
	});
}

/** {@link lookup}, refusing a name the source has no track of with `NotFound`. */
async function ask(source: Source, name: string, retired: AbortSignal): Promise<track.Info> {
	const info = await lookup(source, name, retired);
	if (info === undefined) throw new NotFound(`track ${name}`);
	return info;
}

/**
 * Ask `source` what track `name` is, or `undefined` when it has no track of the name, abandoning
 * the question once `retired` aborts. A caller's `hold` keeps the track wanted until it or
 * `retired` aborts; without one, only until the answer.
 */
function lookup(
	source: Source,
	name: string,
	retired: AbortSignal,
	hold?: AbortSignal,
	read?: KeptRead,
): Promise<track.Info | undefined> {
	if (hold) return source.wire.resolveTrackInfo(name, AbortSignal.any([hold, retired]), read);
	const query = new AbortController();
	const onRetire = () => query.abort(retired.reason);
	if (retired.aborted) onRetire();
	else retired.addEventListener("abort", onRetire, { once: true });
	return source.wire.resolveTrackInfo(name, query.signal, read).finally(() => {
		retired.removeEventListener("abort", onRetire);
		query.abort();
	});
}

let sources = 0;

/** One route's broadcast, held while the front serves it or a reader still reads a copy of it. */
class Source {
	/**
	 * Names this source where it outlives its route, as a front's record of who said what a
	 * track is: a reference there would keep a retired route's session reachable.
	 */
	readonly id = sources++;
	readonly wire: BroadcastWire;
	/** What a metadata reader reads of it: its metadata copies where it keeps them apart, else `wire`. */
	readonly meta: BroadcastWire;
	/** The table's handle this was served from, so serving it again is a no-op. */
	readonly from: broadcast.Consumer;
	/** The local broadcast rather than a received route: its word on a track is the verdict. */
	readonly local: boolean;
	/** Whether the identity was carried rather than minted: only a carried identity resubscribes after delivering on non-unroutable errors. */
	readonly carried: boolean;
	/**
	 * Its route was withdrawn: it accepts nothing more, but each copy it accepted runs to its own
	 * end, with groups maybe still in flight.
	 */
	withdrawn = false;
	#consumer: broadcast.Consumer;
	#holds = 0;
	#claimLost?: () => boolean;

	constructor(from: broadcast.Consumer, local = false, claimLost?: () => boolean, carried = true) {
		this.from = from;
		this.local = local;
		this.carried = carried;
		this.#claimLost = claimLost;
		this.#consumer = from.clone();
		this.wire = wireOf(this.#consumer);
		this.meta = metaWireOf(this.#consumer);
	}

	/**
	 * Whether this is a lite-07 peer's claim whose identity lost the path: its refusal of a copy
	 * that delivered nothing is final, since nothing else of its identity answers for it. Mirrors
	 * the Rust front's `claim_lost`.
	 */
	claimLost(): boolean {
		return this.#claimLost?.() ?? false;
	}

	retain(): void {
		this.#holds++;
	}

	release(): void {
		if (this.#holds === 0) throw new Error("route released more often than retained");
		if (--this.#holds === 0) this.#consumer.close();
	}
}

/** What the front says about one logical track: the copy to read now, and how it ended. */
class Route {
	readonly name: string;
	/** Whether it serves the track's metadata copy, which each source keeps apart or not. */
	readonly meta: boolean;
	/** Bumped whenever `source` changes, so a reader can tell a replacement apart. */
	generation = 0;
	/** The serving route's broadcast; undefined between routes or once the front let go. */
	source?: Source;
	/** The last broadcast served, kept between routes: what a replacement must match. */
	served?: Source;
	/** No front is left to replace the copy: readers follow it to its end. */
	concluded = false;
	/** The front refused the replacement: the track ends with this once the serving copy runs out. */
	refusal?: Error;
	/**
	 * The source serving before the replacements that have yet to deliver, held until a copy of
	 * `source` delivers: a reader arriving meanwhile reads it too, as the readers before it do, so
	 * a replacement failing first leaves it serving. The Rust front only swaps once one delivers.
	 */
	incumbent?: Source;
	/**
	 * The source a read idles on, having lost the route, and whether its copy delivered first;
	 * cleared once asked again or replaced.
	 */
	#stranded?: { source: Source; delivered: boolean };
	/** The furthest a copy that failed was written; see {@link progressed}. */
	#reached?: track.Position;
	/** Bumped each time the table moves while the same route still wins; see {@link Front.moved}. */
	readonly news: Getter<number>;
	/**
	 * The {@link news} when the route last asked a source for a copy. A route's loss can arrive
	 * after the table moved past it, on another stream than the route news, so a read that loses
	 * its copy then asks again at once rather than wait. Mirrors the Rust front's `Track::asked`
	 * and the Rust route's `served_at`.
	 */
	asked: number;
	/**
	 * The source the front is splicing in while its copy's info is in flight: a short close on the
	 * serving copy waits for it rather than standing. Mirrors the Rust route's `staged`.
	 */
	staged?: Source;
	/** Stops waiting for the copies of a withdrawn `source` to end before `staged` serves; see {@link defer}. */
	#deferred?: Dispose;
	/** Bumped on every change above, waking parked reads. */
	readonly changed = new Signal(0);
	/** Bumped whenever a reader joins, leaves, or edits its preferences, which may move the readers' budget. */
	readonly preferences = new Signal(0);
	readonly readers = new Set<Reader>();
	/** What any copy of the track declared skipped, which outlives that copy. */
	readonly skips = new Skips();
	// A generation can have several underlying tracks, e.g. when a failed subscription is
	// renewed. Share revisions only between readers of the same history, even after replacement.
	#harvest = new WeakMap<
		object,
		{ generation: number; below: bigint; seen: SkipsSeenState; released: SkipsSeenState }
	>();
	/** Called once the last reader leaves. */
	idle: () => void = () => {};
	/** Called once a reader subscribes a copy, or moves one onto a new source. */
	copied: () => void = () => {};
	/** Called once a read strands after the table already moved, to ask again. */
	again: () => void = () => {};

	constructor(name: string, meta: boolean, news: Getter<number>) {
		this.name = name;
		this.meta = meta;
		this.news = news;
		this.asked = news.peek();
	}

	/** The copy of this track `source` serves. */
	view(source: Source): BroadcastWire {
		return this.meta ? source.meta : source.wire;
	}

	#bump(): void {
		this.changed.update((n) => n + 1);
	}

	/** Keep skips below the largest resume floor, or the whole history on replacement and close. */
	keepSkips(copy: Copy, floor?: bigint): void {
		const source = hooks.skipSource(copy.sub);
		let held = this.#harvest.get(source);
		if (!held || held.generation < copy.generation) {
			held = { generation: copy.generation, below: 0n, seen: { revision: 0 }, released: { revision: 0 } };
			this.#harvest.set(source, held);
		}
		// Closing a backfill or an older subscription to this source must not widen the
		// serving copy's floor. Share a separate cursor across all full scans.
		if (floor === undefined) {
			const runs = hooks.skipsSince(copy.sub, held.released, UNBOUNDED);
			if (runs.length) this.skips.learn(runs);
			return;
		}
		const below = max(held.below, floor);
		// The first revision scan covers the prefix. A wider reader also needs older skips
		// above the previous floor, before advancing past any changes in that span.
		const extra = held.below > 0n && held.below < below ? hooks.skippedIn(copy.sub, held.below, below) : [];
		const changed = hooks.skipsSince(copy.sub, held.seen, below);
		if (extra.length || changed.length) this.skips.learn(extra.concat(changed));
		held.below = below;
	}

	/** Serve the track from `source` from now on, subscribing every reader to it. */
	serve(source: Source): void {
		// A refusal ends the track: no later source continues it, compatible or not.
		if (this.concluded || this.refusal || this.source === source) return;
		this.#undefer();
		this.#stranded = undefined;
		this.asked = this.news.peek();
		this.generation++;
		// An undelivered source hands over the incumbent it held, not itself.
		if (!this.incumbent) this.#hold(this.source);
		this.source = source;
		this.served = source;
		this.#bump();
		for (const reader of [...this.readers]) reader.sync();
	}

	/**
	 * Serve `to` again in place of `from`, a replacement whose copy failed before delivering, even
	 * past a refusal or a conclusion: `to` served before it, and concluding only stops a future
	 * source taking over. Returns whether `to` serves again.
	 */
	revert(from: Source, to: Source): boolean {
		// A concluded route serves nothing new, but the failed replacement was still its last.
		if (this.source !== from && !(this.concluded && this.source === undefined)) return false;
		this.#undefer();
		this.generation++;
		this.#hold(undefined);
		this.source = to;
		this.served = to;
		this.#bump();
		for (const reader of [...this.readers]) reader.sync();
		return true;
	}

	/**
	 * Between routes: readers wait for the next one, keeping what they have. The source that served
	 * stays the incumbent until a later one delivers, as a replacement's would.
	 */
	park(): void {
		this.#undefer();
		if (!this.source) {
			if (this.staged) this.unstage(this.staged);
			return;
		}
		this.staged = undefined;
		this.generation++;
		if (!this.incumbent) this.#hold(this.source);
		this.source = undefined;
		this.#bump();
	}

	/** The front asks `source` to take over, until {@link unstage} settles it. */
	stage(source: Source): void {
		this.#undefer();
		this.staged = source;
		this.asked = this.news.peek();
		this.#bump();
	}

	/**
	 * Keep serving the withdrawn `source`, whose accepted copies may still have groups in flight,
	 * and leave `next` staged until {@link fallBack} or `next` delivering serves it. `stop` ends the
	 * wait for the latter.
	 */
	defer(next: Source, stop: Dispose): void {
		this.stage(next);
		this.#deferred = stop;
	}

	#undefer(): void {
		const stop = this.#deferred;
		if (!stop) return;
		this.#deferred = undefined;
		this.staged = undefined;
		stop();
	}

	/** Whether a source waits for the serving one's copies to end; see {@link defer}. */
	get deferred(): boolean {
		return this.#deferred !== undefined;
	}

	/**
	 * Whether a source is about to replace the serving one, so what its copies closed short may
	 * continue there. A withdrawn one's copies end as with one route instead.
	 */
	get replacing(): boolean {
		return this.staged !== undefined && !this.source?.withdrawn;
	}

	/** A copy of `failed` failed: serve the source deferred behind it, if any. Whether it did. */
	fallBack(failed: Source): boolean {
		const next = this.staged;
		if (!this.#deferred || !next || this.source !== failed) return false;
		this.unstage(next);
		this.serve(next);
		return true;
	}

	/** The front settled whether `source` takes over, unless a later stage replaced it. */
	unstage(source: Source): void {
		if (this.staged !== source) return;
		this.staged = undefined;
		this.#bump();
	}

	/**
	 * A read idles on `source`, which lost the route after its copy `delivered` or not, until the
	 * table moves: see {@link Front.moved}. A table that moved since the route asked already did,
	 * so the read asks again once the caller is done.
	 */
	strand(source: Source, delivered: boolean): void {
		this.#stranded = { source, delivered };
		if (this.news.peek() !== this.asked) queueMicrotask(() => this.again());
	}

	/** The read idling on a lost route, which the table moving ends, if any. */
	unstrand(): { source: Source; delivered: boolean } | undefined {
		const stranded = this.#stranded;
		this.#stranded = undefined;
		return stranded;
	}

	/**
	 * Whether a copy that failed `written` this far got past every one that failed before it, which
	 * a replay of the same content does not: only then is its route asked again, so a route that
	 * keeps failing ends the track rather than being asked forever. Mirrors the Rust front's
	 * `reached`.
	 */
	progressed(written: track.Position | undefined): boolean {
		if (!written || (this.#reached && !after(written, this.#reached))) return false;
		this.#reached = written;
		return true;
	}

	/** Subscribe every reader afresh to the source that still serves, once its copy failed. */
	resubscribe(): void {
		if (!this.source) return;
		this.asked = this.news.peek();
		this.generation++;
		this.#bump();
		for (const reader of [...this.readers]) reader.sync();
	}

	/** End the track once the serving copy runs out, rather than replacing it. */
	refuse(err: Error): void {
		this.#undefer();
		this.refusal ??= err;
		this.#bump();
	}

	/**
	 * No front will replace the serving copy. Same generation: a reader on the copy keeps it as
	 * the serving one, while a reader arriving later finds nothing to read.
	 */
	conclude(): void {
		if (this.concluded) return;
		this.#undefer();
		this.concluded = true;
		this.staged = undefined;
		this.#hold(undefined);
		this.source = undefined;
		this.#bump();
	}

	/** A copy of `source` delivered: it no longer needs the source it replaced. */
	delivered(source: Source): void {
		if (source === this.source) this.#hold(undefined);
	}

	#hold(incumbent: Source | undefined): void {
		incumbent?.retain();
		this.incumbent?.release();
		this.incumbent = incumbent;
	}

	leave(reader: Reader): void {
		if (!this.readers.delete(reader)) return;
		// The readers' budget may narrow without the one that left.
		this.preferences.update((n) => n + 1);
		if (this.readers.size > 0) return;
		if (this.source) this.fallBack(this.source);
		// Nobody reads the track, so nothing is left to protect from the replacement.
		this.#hold(undefined);
		this.idle();
	}
}

/** The reader's ranges, and the live joins placed among them, resolved where its copies placed them. */
interface Resolution {
	from: readonly track.Range[];
	placed?: ReadonlyMap<number, bigint>;
	window: Window;
}

/** A route's copy, as one reader reads it. */
interface Copy {
	generation: number;
	source: Source;
	sub: track.Subscriber;
	/** Where the subscription was asked to start, so demand updates never ask for less. */
	floor?: bigint;
	/**
	 * A backfill asked from at or below a range's time start under the serving copy's resume point:
	 * its floor is where it was asked from, not a resume point of its own, so the group holding that
	 * time, which may lie under it, is read. A backfill of gaps alone owes nothing under its floor.
	 */
	backfill?: true;
	/** The reader's ranges {@link Copy.resolved} are for. */
	from?: readonly track.Range[];
	/**
	 * Each of those ranges resolved, by index, so clamping never widens one: as the reader
	 * had them when this one was subscribed or served again, or as this one resolved them itself.
	 * Never as it resolved them capped, which would keep the old cap once it lifts.
	 */
	resolved?: (Resolved | undefined)[];
	/** Replaced by a newer route. */
	replaced: boolean;
	/**
	 * Bounded once the newer copy delivered its first group: nothing past this group is taken
	 * from it. `null` when that leaves nothing. Unset while it is the only copy still feeding
	 * groups the newer one may never have.
	 */
	until?: bigint | null;
	/**
	 * The group channel ran out: failed, or cleanly with how many groups had arrived on the copy
	 * by then, since one arriving later is still in flight below its end, which a read still open
	 * takes.
	 */
	done?: Error | number;
	/**
	 * When the budget for every group under the bound started where the serving copy holds no newer
	 * group to judge it by: once the track ended, or for a backfill, when it was asked. Otherwise
	 * the serving copy's groups judge it; see `Reader.#expired`.
	 */
	since?: Instant;
	/** Groups still read that came from this copy, which keep a replaced copy subscribed. */
	lease: number;
	/** Stops forwarding the copy's placements to {@link Reader.placements}, once let go. */
	unplace?: Dispose;
	/**
	 * It handed out a group, or got one it holds back for a placement, so a failure is its route
	 * failing mid-serve rather than refusing.
	 */
	delivered?: boolean;
	/**
	 * One past the highest group the reader's window dropped from it, which it no longer offers
	 * though a widened window may name it again: a resume point, as {@link Copy.floor} is.
	 *
	 * The Rust reader has no counterpart: its front moves a track only once the old copy ends. This
	 * one moves as soon as a better route answers, so a replaced copy still delivering can place the
	 * window after the serving copy subscribed with nothing resolved, offering a group it leaves out.
	 */
	dropped?: bigint;
	/**
	 * The groups {@link Reader.backfillGaps} left it to drain that the reader still lacks, each one
	 * it held then: once one no longer drains here, or the copy is let go, the serving route is asked
	 * for it after all.
	 */
	drains?: Set<bigint>;
	/**
	 * Asked only for groups under the serving copy's resume point, which come as fills or from a
	 * feed asked below where it started: an ordered read waits on what it still owes there.
	 */
	fills?: true;
}

/**
 * Subscribe to a route's copy, or to a failed stand-in when that route can no longer serve. A
 * copy parks past the end of a bounded window: the logical reader judges that end across its
 * copies; see {@link Reader.exhausted}.
 */
function subscribe(
	wire: BroadcastWire,
	name: string,
	subscription: track.Subscription,
	audience: Audience | undefined,
): track.Subscriber {
	try {
		return hooks.parked(wire.subscribe(name, subscription, audience));
	} catch (err) {
		const failed = hooks.pendingTrack(name);
		hooks.abortTrack(failed, err instanceof Error ? err : new Error(String(err)));
		return hooks.parked(failed.subscribe(subscription));
	}
}

/**
 * Take a copy's next group, in sequence or arrival order. With `dispositions`, a run the copy gives
 * up on the way comes back first; see {@link Dispositions}.
 */
function take(copy: Copy, ordered: boolean, floor?: bigint, dispositions: Dispositions = false, admit?: bigint): Recv {
	return ordered ? hooks.tryNextGroup(copy.sub, floor, admit) : hooks.tryRecvGroup(copy.sub, dispositions);
}

/** Where `copy` stopped offering the groups below, which only a backfill of its route reads. */
function resumePoint(copy: Pick<Copy, "floor" | "dropped">): bigint | undefined {
	return copy.dropped === undefined ? copy.floor : max(copy.floor ?? 0n, copy.dropped);
}

/**
 * The time start of `range` that a copy asked from `floor` raised to it, if any: that copy's
 * resolution says nothing of which group holds it, which only a copy asked from below it places.
 * Mirrors the Rust `raised`.
 */
function raised(range: track.Range | undefined, floor: bigint | undefined): bigint | undefined {
	const start = range && rangeTime(range);
	return floor !== undefined && start !== undefined && start < floor ? start : undefined;
}

/** Since when an ordered read waits for the keys below `end`, up to the {@link GapWait} before it. */
interface GapWait {
	end: bigint;
	since: Instant;
}

/** The first group past where `copy` was replaced: 0 for one replaced before any group. */
function copyEnd(copy: Pick<Copy, "until">): bigint | undefined {
	if (copy.until === undefined) return undefined;
	return copy.until === null ? 0n : copy.until + 1n;
}

/** One reader's subscription to a logical track; see the module docs. */
class Reader implements ResumeSource {
	recovery(index: number) {
		return {
			priority: rangesPolicy(this.#mirrored?.ranges ?? []).priority,
			frameStart: this.#shell.info()?.compression === "none" ? index : 0,
		};
	}

	readonly route: Route;
	#shell: ResumeShell;
	/** The route generation last read. */
	#generation?: number;
	/** The reader's preferences as last mirrored into its copies; see {@link #follow}. */
	#mirrored?: track.Subscription;
	/**
	 * Oldest first, except that a backfill goes before the copy of the route it backfills: the last
	 * one is the serving route's own, when it is subscribed.
	 */
	#copies: Copy[] = [];
	/** The reader's ranges, and the {@link #window} they resolved to. */
	#resolution?: Resolution;
	/** The reader's cursor the copies were last bounded at: a lower start asks for a backfill. */
	#bounded: ReadCursor;
	/** The newest group handed out: where a new copy is asked to start. */
	#newest?: bigint;
	/**
	 * The lowest group the reader knows the track to have, one handed out or that arrived on a copy,
	 * kept past that copy being let go; see {@link #learnFirst}.
	 */
	#lowest?: bigint;
	/** What copies let go of had received past what the reader passed, within a ledger's own cap. */
	#received?: Ledger;
	/**
	 * The rest of the span of the last group handed out in key order, past its start, kept past the
	 * copy that held it whole being let go; see {@link outsideSpans}.
	 */
	#spanned?: Run;
	/**
	 * The skipped run from the start of each key run the cursor keeps out of a gap under the serving
	 * copy's resume point, recorded as the copies declare it, so it outlives the copy and the cache
	 * that held it. Only that run, at most two a gap however many routes come and go: the rest is
	 * asked of the serving route again; see {@link #asking}.
	 */
	#skipped = new Delivered();
	/**
	 * Set once the route changed, so the serving copy's resume point may pass over groups the
	 * reader lacks. Kept until the gaps are backfilled; see {@link #backfillGaps}.
	 */
	#resumed = false;
	/**
	 * The groups a backfill of route `generation` failed to get, which that route is not asked
	 * for again until the route or the reader's preferences change: a backfill it refuses would
	 * only fail again, and asking each read would spin. Mirrors the Rust `Reader::refused`.
	 */
	#refused?: { generation: number; start: bigint; end: bigint };
	/** Bumped when this reader subscribes a new copy or a copy's last lease ends, waking its parked reads. */
	#changed = new Signal(0);
	/** Bumped whenever a copy may place one of the reader's ranges, as its window then reads it. */
	readonly placements = new Signal(0);
	#dispose: Dispose[] = [];
	#closed = false;
	/**
	 * Set once the logical track ended cleanly: the reader drains what its copies hold and follows
	 * the route only for the groups still read; see {@link #rerouted}. Holds the serving copy's
	 * largest then, kept once that copy goes.
	 */
	#ended?: ReturnType<typeof hooks.peekLargest> & { object?: track.Position };
	/**
	 * Copies of the routes served after the track ended, newest last, subscribed only while a group
	 * handed out is still read: they continue it off a route that dies, and hand out nothing.
	 * Mirrors the Rust `Phase::Finished { routed }`.
	 */
	#rerouted: Copy[] = [];
	/**
	 * The first end any copy declared: the logical track's, whichever copy serves. A copy declaring
	 * another breaks the track's identity, which hurts only its own broadcast, so nothing checks that
	 * copies agree.
	 */
	#declared?: track.Position;
	/** The subscriber's record of groups handed out, as the last read passed it. */
	#delivered = new Delivered();
	/** Runs the serving copy gave up and the reader has yet to report; see {@link #takeDrops}. */
	#drops = new Queue<DropRun>();
	/** Conservative hint: true while {@link #drops} may hold a stale drop that a widening could reopen. */
	#hasStaleDrops = false;
	/** Bumped when a stale drop enters narrower than {@link #lastGapBudget}. */
	#staleDropsRev = 0;
	/** Last clamped budget returned by {@link gapBudget}. */
	#lastGapBudget?: Budget;
	/** The route's {@link Skips} revision {@link trySkip} last folded in. */
	#skipsSeen = 0;
	/** The cursor and window {@link trySkip} last folded the route's skips in under. */
	#skipsView?: string;
	/** Runs of the route's skips folded in and not reported yet, highest first, never more than it holds. */
	#skipsQueued: Run[] = [];
	/** A copy that declared the track's end ran out cleanly at it, even if since let go. */
	#settled = false;
	/** Whether groups were ever asked for; until then the reader keeps no replaced copy. */
	#groupsRead = false;
	/** The groups handed out and still read, which other copies may back; see {@link #backs}. */
	readonly out = new Set<Recover>();

	/**
	 * What a group moved onto another copy is judged by: this reader's budget and cursor cap, not the
	 * cap of the copy it moved off, which stops at the switch's boundary. Mirrors the Rust
	 * `Recover::cap`.
	 */
	readonly within: Within;
	/** Every group handed out and still open, which ends with the reader. */
	#open = new Set<GroupConsumer>();
	/**
	 * When an ordered read began waiting for the groups below a held one, each step for the keys
	 * under its `end` past the step before, lowest first; see {@link #clockGaps}. Mirrors the Rust
	 * `Reader::waits`.
	 */
	#waited: GapWait[] = [];
	/** The soonest deadline a read waits on, armed to wake it then. */
	#wall?: { at: number; timer: AbortController };
	/** Records the properties a copy committed, and which source it came from. */
	#record: (info: track.Info, source: Source) => void;
	/** The first frame of each group the reader reads whole from, applied to every copy; see `hooks.wholeGroups`. */
	#whole?: (key: bigint) => number | undefined;
	/** Whether the reader is a wire fetch, and whether a change since it registered joined it to the demand; see `hooks.fetches`. */
	#fetches?: { fetches: boolean; joined: boolean };
	/** Whether the reader is a session's; see `hooks.serves`. */
	#session = false;
	/** Where the reader's live joins started, as the serving copy last knew it, which each copy asked later keeps; see `hooks.joined`. */
	#joined?: bigint;
	/** The connection whose subscription this is, which every copy counts in. */
	readonly #audience?: Audience;

	/**
	 * `parent` is the newest copy of the reader this one forks, if any; `audience` is the connection
	 * whose subscription this is, which every copy counts in.
	 */
	constructor(
		route: Route,
		shell: ResumeShell,
		record: (info: track.Info, source: Source) => void,
		parent?: Copy,
		audience?: Audience,
	) {
		this.route = route;
		this.#audience = audience;
		this.#shell = shell;
		this.within = {
			budget: () => this.#readerBudget(),
			end: () => shell.cursor.peek().cap,
			changed: [shell.cursor, shell.subscription],
		};
		this.#record = record;
		this.#mirrored = shell.subscription.peek();
		this.#bounded = shell.cursor.peek();
		route.readers.add(this);
		route.preferences.update((n) => n + 1);
		this.#dispose.push(
			shell.subscription.subscribe(() => {
				this.#follow();
				route.preferences.update((n) => n + 1);
			}),
			shell.cursor.subscribe(() => this.#follow()),
		);
		// A fork starts on its parent's newest copy, at that copy's generation: the copy keeps its
		// retained groups even where no route serves the track, between routes or once the front
		// concluded.
		if (parent) {
			this.#generation = parent.generation;
			const asked: Pick<Copy, "from" | "resolved"> = {};
			const copy: Copy = {
				generation: parent.generation,
				source: parent.source,
				sub: parent.sub.fork(this.#wire(asked)),
				...asked,
				replaced: false,
				lease: 0,
			};
			this.#add(copy);
			this.#joinIncumbent(copy);
		}
		// Subscribed to the serving copy at once, so groups it has now are the reader's even if
		// the route changes before the first read, and to each copy after.
		this.sync();
	}

	/**
	 * Follow the route: apply the reader's preferences and cursor to its copies, subscribe to a
	 * new copy, and mark the ones it replaced.
	 */
	sync(): void {
		// A terminal failure leaves the existing copies readable, but no later route can revive them.
		if (this.#closed || this.failure) return;
		// Learned before a switch drops the only copy that knows it.
		this.joined();
		this.#follow();
		if (this.#ended) {
			this.#reroute();
			return;
		}
		const route = this.route;
		if (this.#generation === route.generation) return;
		this.#generation = route.generation;
		// What a former route gave up is no verdict on the one that serves now.
		this.#drops = new Queue();
		this.#hasStaleDrops = false;
		const source = route.source;
		if (!source) return;
		// The new copy starts at the boundary, so a lower group no replaced copy holds is asked of
		// its route once a read says which; see #backfillGaps.
		this.#resumed = true;
		// Where the reader placed its ranges, before a cap below narrows what the copies say of it.
		const resolved = this.#window().resolved();
		// One subscription split at one boundary: the largest group any copy holds, never below one
		// handed out. The new copy starts there, and each copy it replaces is capped there now, so
		// it finishes the groups up to it and sends nothing newer.
		const boundary = this.#boundary();
		// Cloned handles share closed, so a returning route reuses its subscription and
		// leases rather than replaying its cache and retaining another copy per flap. The newest
		// is the route's own copy, not a backfill of it.
		// A copy that failed is never reused: the route subscribes afresh after one.
		const index = this.#copies.findLastIndex(
			(copy) => copy.source.from.closed === source.from.closed && !(copy.sub.closed.peek() instanceof Error),
		);
		const [returning] = index === -1 ? [] : this.#copies.splice(index, 1);
		if (boundary !== undefined) {
			for (const copy of this.#copies) {
				// Harvested as it is replaced, so a reader joining now finds its skips too.
				if (!copy.replaced) this.route.keepSkips(copy);
				copy.replaced = true;
				this.#cap(copy, boundary);
			}
		} else {
			// Nothing held nor handed out: nothing to split, so the new copy serves it all. Kept and
			// asked for nothing, a copy's subscription would end with the track, and a fetch then
			// landing a later group would read as the whole of it. Only the incumbent's copy stays,
			// uncapped until the new copy delivers (see #observe), as the Rust front splices a
			// replacement only then; the rest go, as the Rust `Reader::sync` drops them.
			const incumbent = route.incumbent;
			this.#dropCopies((copy) => copy.source.from.closed !== incumbent?.from.closed);
			for (const copy of this.#copies) {
				if (!copy.replaced) this.route.keepSkips(copy);
				copy.replaced = true;
			}
		}
		if (returning) {
			const copy = returning;
			source.retain();
			copy.source.release();
			copy.source = source;
			copy.generation = route.generation;
			copy.replaced = false;
			copy.until = undefined;
			copy.since = undefined;
			copy.done = undefined;
			copy.drains = undefined;
			// Resume where a fresh copy would: a group it buffered while replaced, below the
			// boundary, is the capped copies' to deliver.
			if (boundary !== undefined) copy.floor = max(copy.floor ?? 0n, boundary);
			copy.backfill = undefined;
			copy.fills = undefined;
			// The copy's own resolution ends at its old cap; the reader's does not.
			copy.resolved = resolved;
			this.#update(copy);
			this.#bound(copy);
			this.#copies.push(copy);
			this.wake();
			route.copied();
			return;
		}
		const asked: Pick<Copy, "floor" | "from" | "resolved"> = { floor: boundary };
		const serving: Copy = {
			generation: route.generation,
			source,
			// The wire request carries the floor from the first message: some sessions read the
			// demand only once.
			sub: subscribe(route.view(source), route.name, this.#wire(asked), this.#audience),
			...asked,
			replaced: false,
			lease: 0,
		};
		this.#add(serving);
		this.#joinIncumbent(serving);
	}

	/**
	 * Arriving before the serving copy delivered, read the source it replaced too, as the readers
	 * before this one still do.
	 */
	#joinIncumbent(serving: Copy): void {
		const route = this.route;
		const incumbent = route.incumbent;
		if (!incumbent || serving.source !== route.source) return;
		if (hooks.latestKey(serving.sub) !== undefined) {
			this.#delivering(serving);
			return;
		}
		if (this.#copies.some((copy) => copy.source.from.closed === incumbent.from.closed)) return;
		const asked: Pick<Copy, "floor" | "from" | "resolved"> = { floor: serving.floor };
		this.#add(
			{
				generation: serving.generation - 1,
				source: incumbent,
				sub: subscribe(route.view(incumbent), route.name, this.#wire(asked), this.#audience),
				...asked,
				replaced: true,
				lease: 0,
			},
			this.#copies.indexOf(serving),
		);
	}

	/**
	 * Once the track ended, subscribe the serving route's copy for the groups still read, from the
	 * lowest, should the route have moved past the copies the reader holds: their recoveries
	 * continue there. Nothing is handed out from it, so the reader stays on the copy the track
	 * ended on.
	 */
	#reroute(): void {
		const route = this.route;
		const source = route.source;
		if (source && this.out.size > 0 && !this.copy(route.generation)) {
			let floor: bigint | undefined;
			for (const recover of this.out) floor = min(floor ?? recover.key, recover.key);
			const asked: Pick<Copy, "floor" | "from" | "resolved"> = { floor };
			const copy: Copy = {
				generation: route.generation,
				source,
				sub: subscribe(route.view(source), route.name, this.#wire(asked), this.#audience),
				...asked,
				replaced: false,
				lease: 0,
			};
			source.retain();
			this.#markFetch(copy);
			this.#bound(copy);
			this.#rerouted.push(copy);
		}
		this.#unroute();
	}

	/**
	 * Let go of the rerouted copies no group still read needs: each one a newer route superseded,
	 * and every one once none is read. Once the ended reader holds nothing left to hand out either,
	 * it leaves the route.
	 */
	#unroute(): void {
		if (!this.#ended) return;
		const newest = this.out.size > 0 ? this.#rerouted.at(-1) : undefined;
		this.#rerouted = this.#rerouted.filter((copy) => {
			if (copy === newest || copy.lease > 0) return true;
			this.#drop(copy);
			return false;
		});
		if (this.out.size === 0 && this.#copies.length === 0) this.route.leave(this);
	}

	/** The newest group handed out or held by any copy. */
	get newest(): bigint | undefined {
		return this.#boundary();
	}

	/**
	 * Where a switch splits the subscription: the largest group any copy holds, never below the
	 * newest handed out. `undefined` while neither exists, when the new copy is asked for the ranges
	 * as the copies it replaces were, and they go. Mirrors the Rust `Reader::boundary`.
	 */
	#boundary(): bigint | undefined {
		let boundary = this.#newest;
		for (const copy of this.#copies) {
			const latest = hooks.latestKey(copy.sub);
			if (latest !== undefined && (boundary === undefined || latest > boundary)) boundary = latest;
		}
		return boundary;
	}

	/**
	 * Take nothing past group `until` from replaced `copy`, and ask for nothing past it on the wire:
	 * the copy replacing it starts there. A cap only narrows. Mirrors the Rust `Copy::cap`, by group
	 * only: a JS switch resumes no group partway, so it has no frame to stop the old copy at.
	 */
	#cap(copy: Copy, until: bigint): void {
		if (copy.until === null || (copy.until !== undefined && copy.until <= until)) return;
		// Its own resolution, which capping its end must not move: from here on the copy resolves the
		// capped request, which says nothing of where the reader's range lies past the cap.
		const own = hooks.servingResolved(copy.sub);
		const kept = copy.resolved ?? [];
		copy.resolved = own.map((at, index) => kept[index] ?? at);
		copy.until = until;
		this.#update(copy);
		this.#bound(copy);
	}

	/** Read `copy` as the newest one, or at `index`, recording the properties it commits. */
	#add(copy: Copy, index = this.#copies.length): void {
		const { source } = copy;
		// An arrival take can pass the peeked group, so judge the actual group before the
		// subscriber marks it delivered. A nested front passes the verdict down to its copies.
		hooks.superseded(
			copy.sub,
			(key) => this.#superseded(copy, key) || this.#shell.superseded(key),
			this.#shell.skipped,
		);
		source.retain();
		if (this.#session) hooks.serves(copy.sub);
		else if (this.#joined !== undefined) hooks.joinAt(copy.sub, this.#joined);
		this.#readWhole(copy);
		this.#markFetch(copy);
		this.#bound(copy);
		copy.unplace = hooks.placements(copy.sub).subscribe(() => this.placements.update((n) => n + 1));
		this.#copies.splice(index, 0, copy);
		this.route.copied();
		const shell = this.#shell;
		const record = this.#record;
		copy.sub.info().then(
			(info) => {
				record(info, source);
				shell.commit(info);
			},
			() => {
				// A terminal refusal before metadata is the subscription's answer too. An info
				// reader never polls the group cursor that would otherwise propagate it.
				if (this.#shell.info() === undefined) this.#end((copy) => copy.sub.closed.peek());
			},
		);
		copy.sub.finished().then(
			// A copy already let go says nothing more about the track.
			(end) => {
				if (!this.#copies.includes(copy)) return;
				this.#declare(end);
				this.#learnEnd();
			},
			() => {},
		);
		void copy.sub.closed.then(async (closed) => {
			if (closed !== null) {
				// Not one this reader let go of, which says nothing of its route.
				if (this.#serving() === copy) this.route.fallBack(copy.source);
				this.#settleLoss(copy, closed);
				return;
			}
			// The serving copy closing cleanly is the logical track's end, once nothing it replaced
			// may still deliver below it.
			for (;;) {
				this.sync();
				if (this.#closed || this.#serving() !== copy || this.#conclude()) return;
				await this.#moved();
			}
		});
		this.#changed.update((n) => n + 1);
	}

	/**
	 * What `copy` is asked for: the reader's own preferences, from its floor and through its
	 * replacement. Mirrors the Rust `Copy::wire`.
	 */
	#wire(copy: Pick<Copy, "floor" | "until" | "from" | "resolved"> & { sub?: track.Subscriber }): track.Subscription {
		const preferences = this.#shell.subscription.peek() ?? track.Subscription.default();
		const ranges = preferences.ranges ?? [{}];
		if (copy.from === undefined || !sameSpans(copy.from, ranges)) {
			copy.from = ranges;
			// Replaced ranges resolve against its cache now, as any subscriber's do. A new copy starts
			// from where the reader's ranges resolved.
			copy.resolved = copy.sub
				? hooks.resolveRanges(copy.sub, { ...preferences, ranges })
				: this.#window().resolved();
		}
		// A live join placed already, here or where the reader's own request came from, is asked
		// placed, so the copy starts it there and still expires it under its max.
		const wire = asked(ranges, copy.floor, copyEnd(copy), copy.resolved ?? [], preferences.placed);
		const { placed: _, ...rest } = preferences;
		return wire.placed.size > 0
			? { ...rest, ranges: wire.ranges, placed: wire.placed }
			: { ...rest, ranges: wire.ranges };
	}

	/**
	 * The reader's ranges resolved, a time start or live join where the first copy to place it
	 * placed it, whatever its failover cap: that bounds what the copy delivers, not where the ranges
	 * resolve. Kept once placed, past that copy being let go. A range stays as first held, unplaced,
	 * while its start waits on a copy to place it. A copy resolves a time start against the groups
	 * it holds, which may place it below where the reader's window did: the window decides what is
	 * handed out. Mirrors the Rust `Reader::window`.
	 */
	#window(): Window {
		const ranges = this.#ranges();
		const placed = this.#shell.subscription.peek()?.placed;
		let resolution = this.#resolution;
		if (
			!resolution ||
			(resolution.from !== ranges && !sameSpans(resolution.from, ranges)) ||
			!samePlaced(resolution.placed, placed)
		) {
			resolution = this.#fresh(ranges);
			this.#resolution = resolution;
		}
		if (resolution.window.settled) return resolution.window;
		for (const copy of this.#copies) {
			if (resolution.window.settled) break;
			// A copy whose delivery failed places a time start past its last group as if nothing
			// followed, but the front's next copy continues the track: only that copy knows which
			// group holds it, until the track concludes.
			if (!this.route.concluded && copyFailed(copy)) continue;
			if (!copy.from || !sameSpans(copy.from, ranges)) continue;
			// A failed copy no longer updates its subscriber. Use its last resolution.
			const own =
				copy.sub.closed.peek() instanceof Error ? (copy.resolved ?? []) : hooks.servingResolved(copy.sub);
			const cap = copyEnd(copy);
			// A failover cap at or below where a range starts empties the copy's range, which then
			// says nothing of where the reader's own range starts. One at or below where it ends cut
			// that end short, so it says nothing of where the reader's range ends. A backfill asked from
			// at or below a range's time start is capped past it, so one answering at or past its cap
			// still says where the range starts.
			const resolved = own.map((at, index) => {
				// A copy asked from above a range's time start says nothing of where it starts: a
				// backfill asked from below places it; see #backfillGaps.
				if (!at || raised(ranges[index], copy.floor) !== undefined) return undefined;
				const time = rangeTime(ranges[index]);
				const places = copy.fills && time !== undefined && cap !== undefined && time < cap;
				if (cap !== undefined && !places && at.end !== undefined && at.end <= at.start) return undefined;
				return cap === undefined || (at.end !== undefined && at.end < cap) ? at : { ...at, end: undefined };
			});
			this.#resolve(resolved);
		}
		return resolution.window;
	}

	/**
	 * A resolution of the reader's `ranges` with nothing placed but a live join already placed where
	 * its preferences say, as each copy is asked to place it. Mirrors the Rust `mirrored_window`.
	 */
	#fresh(ranges: readonly track.Range[]): Resolution {
		const placed = this.#shell.subscription.peek()?.placed;
		const keyed = ranges.map((range, index) => [BigInt(index), range] as const);
		const at = (key: bigint) => placed?.get(Number(key));
		return { from: ranges, placed, window: Window.keyed(keyed, undefined, UNHELD, at) };
	}

	/**
	 * The time starts of the unsettled ranges that the serving copy's resume point raised, by key:
	 * no copy asked from there places them, only a backfill from below. Mirrors the Rust
	 * `Reader::raised`.
	 */
	#raised(): Map<bigint, bigint> {
		const raisedAt = new Map<bigint, bigint>();
		const floor = this.#copies.at(-1)?.floor;
		const window = this.#resolution?.window;
		if (floor === undefined || !window || window.settled) return raisedAt;
		const ranges = this.#ranges();
		for (const key of window.unsettled()) {
			const time = raised(ranges[Number(key)], floor);
			if (time !== undefined) raisedAt.set(key, time);
		}
		return raisedAt;
	}

	/**
	 * Whether a start raised from `time` still needs a backfill under `resumed` to place it.
	 * {@link #backfillGaps} asks by this and {@link #fillOwes} keeps by it, so a backfill is asked
	 * once and kept until it answers.
	 */
	#owesStart(key: bigint, time: bigint, resumed: bigint, delivered: Delivered): boolean {
		const end = this.#ranges()[Number(key)]?.end;
		return !delivered.judged(time, min(resumed, (end ?? resumed) + 1n));
	}

	/**
	 * Place each unsettled {@link #window} range where a copy resolved it, on its own: one whose
	 * start still waits leaves the rest placed, so a publisher names their starts. Mirrors the Rust
	 * `Reader::resolve`.
	 */
	#resolve(resolved: readonly (Resolved | undefined)[]): void {
		const resolution = this.#resolution;
		if (!resolution) return;
		const placed: [bigint, track.Range][] = [];
		for (const key of resolution.window.unsettled()) {
			const range = resolution.from[Number(key)];
			if (range === undefined) continue;
			const at = resolved[Number(key)];
			if (!at) {
				// A range the copy left unresolved keeps its time start or live join, which only a copy
				// can place.
				const unplaced = (rangeTime(range) ?? 0n) > 0n || isLive(range);
				// Placed as it is: nothing of it waits on a copy.
				if (!unplaced || isEmpty(range)) placed.push([key, range]);
				continue;
			}
			if (range.end !== undefined && at.end === 0n) {
				placed.push([key, EMPTY]);
				continue;
			}
			const out: track.Range = {};
			// One that reached back to the oldest group still does, as on a plain reader; a live join
			// starts where the copy placed it.
			if (at.floored) out.start = at.start;
			if (range.end !== undefined) out.end = at.end === undefined ? range.end : at.end - 1n;
			placed.push([key, out]);
		}
		if (placed.length > 0) resolution.window.edit([], placed, undefined, AT_KEYS);
	}

	/** The reader's ranges, as its preferences name them. */
	#ranges(): readonly track.Range[] {
		return (this.#shell.subscription.peek() ?? track.Subscription.default()).ranges ?? [{}];
	}

	/** The widest max age the reader's ranges ask, in milliseconds; see {@link widest}. */
	widest(): number {
		return widest(this.#ranges());
	}

	/** Freshness bound in milliseconds the newest copy holds readers to, falling back to logical track info while pending. */
	maxAgeBound(): number | undefined {
		const newest = this.#copies.at(-1);
		return (newest && hooks.maxAgeBound(newest.sub)) ?? this.#shell.info()?.maxAge?.asMillis();
	}

	/** The parts of `[start, end)` the serving copy still holds as a received stale run. */
	staleHeld(start: bigint, end: bigint): Run[] {
		const serving = this.#serving();
		return serving ? hooks.staleHeld(serving.sub, start, end) : [];
	}

	/** Clamped max-age budget for rejudging stale reports against the serving copy's bound. */
	gapBudget(): Budget {
		const budget = this.askedBudget().clamped(this.maxAgeBound());
		this.#lastGapBudget = budget;
		return budget;
	}

	/** {@link gapBudget} as the reader asked it, before the bound clamps it. */
	askedBudget(): Budget {
		this.sync();
		const window = this.#window();
		const resolved = window.resolved();
		const latest = this.latest();
		const ranges = new Map(
			this.#ranges().flatMap((range, index) => {
				const time = rangeTime(range);
				return resolved[index] !== undefined || time === undefined ? [[BigInt(index), range] as const] : [];
			}),
		);
		const pending = this.#ranges().flatMap((range, index) => {
			const time = rangeTime(range);
			return resolved[index] === undefined && time !== undefined ? [time] : [];
		});
		const latestPending = pending.reduce((found, time) => max(found, time), 0n);
		const groups = pending.length > 0 ? this.cachedKeys(0n, latestPending + 1n) : [];
		const layers = this.#ranges().flatMap((range, index) => {
			const time = rangeTime(range);
			if (resolved[index] !== undefined || time === undefined) return [];
			let low = 0;
			let high = groups.length;
			while (low < high) {
				const middle = low + ((high - low) >> 1);
				if (groups[middle] <= time) low = middle + 1;
				else high = middle;
			}
			let floor = low === 0 ? 0n : groups[low - 1];
			if (latest !== undefined && latest <= time) floor = max(floor, latest);
			const end = range.end === undefined ? UNBOUNDED : range.end + 1n;
			if (floor >= end) return [];
			const cover = new Cover();
			cover.add(floor, end, 1);
			return [[NO_MAX_DELAY, cover.runs()] as const];
		});
		return window.budgetOf(ranges).withLayers(layers);
	}

	/** Whether the serving copy's drop queue holds any stale drop that a widening could reopen. */
	hasStaleDrops(): boolean {
		if (!this.#drops.first) this.#hasStaleDrops = false;
		return this.#hasStaleDrops;
	}

	/** Bumped if a stale drop narrower than the last gap budget enters the drop queue. */
	staleDropsRev(): number {
		return this.#staleDropsRev;
	}

	/** Reopen stale drops queued on the reader whose judged max age is narrower than `budget`. */
	rejudgeDrops(budget: Budget): Run[] {
		if (!this.#drops.first) {
			this.#hasStaleDrops = false;
			return [];
		}
		if (!this.#hasStaleDrops) return [];
		let hasStale = false;
		const reopened: Run[] = [];
		for (const run of this.#drops) {
			if (run.maxAge === undefined) continue;
			for (const [part, within] of budget.runs(run.start, run.end)) {
				if (within > run.maxAge) insertRun(reopened, part.start, part.end);
				else hasStale = true;
			}
		}
		this.#hasStaleDrops = hasStale;
		if (reopened.length === 0) return reopened;
		this.#drops = new Queue(subtractRuns([...this.#drops], reopened));
		if (!this.#drops.first) this.#hasStaleDrops = false;
		return reopened;
	}

	/** Whether the reader's window names `key`; see {@link #window}. */
	#inWindow(key: bigint): boolean {
		return this.#window().contains(key);
	}

	/**
	 * Whether the reader's window and cursor name a group from `floor` up to `key` that `delivered`
	 * lacks and that may yet land on `copy`: one outside the cursor never lands on a copy, nor one
	 * `copy` declares skipped, nor any on a failed copy, which receives nothing more. Mirrors the
	 * Rust `Reader::owes_below`.
	 */
	#owesBelow(copy: Copy, floor: bigint, key: bigint, delivered: Delivered): boolean {
		if (copy.sub.closed.peek() instanceof Error) return false;
		const cursor = this.#shell.cursor.peek();
		return this.#window()
			.runs(max(floor, cursor.start), min(key, cursor.end ?? key))
			.some((run) =>
				[...delivered.gaps(run.start, run.end)].some((gap) => {
					for (let at = gap.start; at < gap.end; ) {
						const past = hooks.holeEnd(copy.sub, at, false);
						if (past === undefined || past <= at) return true;
						at = past;
					}
					return false;
				}),
			);
	}

	/**
	 * Whether a fill still owes a group below `key` that `delivered` lacks, the reader's window and
	 * cursor name, and the reader or a copy has not recorded skipped, as its own ordered read waits
	 * for it: one a fill of its route has yet to answer, or its received route's live feed owes within
	 * the budget. Each fill judges its own drops: another route giving a group up says nothing of this
	 * one. Arms that read's wakeups, which wake this one. `next` is the copy an ordered read is about
	 * to hand out `key` from, judged too if it recovers it from a cache. Mirrors the Rust
	 * `Reader::fill_owes_below`.
	 */
	#fillOwesBelow(next: Copy, key: bigint, delivered: Delivered, cached: boolean): boolean {
		const floor = delivered.runEnd(0n) ?? 0n;
		const cursor = this.#shell.cursor.peek();
		const budget = this.#readerBudget();
		const stale = (copy: Copy, key: bigint) => hooks.staleAt(copy.sub, key, undefined, this.within).expired();
		for (const copy of this.#copies) {
			// A cache recovery bypasses the serving cursor's take, so check its gaps here too.
			if (!(copy.fills || (cached && copy === next)) || !this.#feeds(copy)) continue;
			const start = max(floor, copy.backfill ? cursor.start : max(cursor.start, copy.floor ?? 0n));
			const end = min(min(key, copyEnd(copy) ?? key), cursor.end ?? key);
			// Every run is probed, since that asks its fill: the answers come together, not a round trip each.
			const owed = this.#owedIn(start, end, delivered)
				.flatMap((open) => budget.runs(open.start, open.end))
				.filter(([run]) => !stale(copy, run.end - 1n) && hooks.owes(copy.sub, run.start, run.end));
			if (owed.length > 0) return true;
		}
		return false;
	}

	/**
	 * The keys of `[start, end)` within the window that `delivered` lacks, where a group may still
	 * start: neither recorded skipped by the reader or a copy, nor inside the span of a group a copy
	 * holds whole. Mirrors the Rust `Reader::open_in`.
	 */
	#openIn(start: bigint, end: bigint, delivered: Delivered): Run[] {
		if (start >= end) return [];
		const skipped = this.skippedIn(start, end);
		return this.#window()
			.runs(start, end)
			.flatMap((run) => [...delivered.gaps(run.start, run.end)])
			.flatMap((gap) => runGaps(skipped, gap.start, gap.end))
			.flatMap((open) => this.outsideSpans(open.start, open.end));
	}

	/**
	 * Start the wait for every key below `key`, which an ordered read is about to hold back, that no
	 * lower group already started it for: from when a successor first arrived on any copy still held. It
	 * outlives those copies, so the routes a reader is switched through share one budget for a gap
	 * rather than each starting its own. Mirrors the Rust `Reader::clock_gaps`.
	 */
	#clockGaps(key: bigint): void {
		const last = this.#waited.at(-1);
		if (key === 0n || (last && key <= last.end)) return;
		let since = now();
		for (const copy of this.#copies) {
			const at = hooks.supersededAt(copy.sub, key - 1n, this.within);
			if (at && since.since(at).asNanos() > 0) since = at;
		}
		// Past the bound the newest step grows, on the later clock, so no key waits short.
		if (last && this.#waited.length >= MAX_RUNS) {
			this.#waited.pop();
			if (last.since.since(since).asNanos() > 0) since = last.since;
		}
		this.#waited.push({ end: key, since });
	}

	/**
	 * {@link #openIn}, less the keys the reader waited its whole budget for, whichever routes it waited
	 * on. Arms a wakeup for when the next one runs out. Mirrors the Rust `Reader::owed_in`.
	 */
	#owedIn(start: bigint, end: bigint, delivered: Delivered): Run[] {
		const open = this.#openIn(start, end, delivered);
		if (this.#waited.length === 0 || open.length === 0) return open;
		const budget = this.#readerBudget();
		const owed: Run[] = [];
		for (const gap of open) {
			for (const [run, wait] of budget.runs(gap.start, gap.end)) {
				let from = run.start;
				for (const { end, since } of this.#waited) {
					if (from >= run.end) break;
					if (end <= from) continue;
					const to = min(end, run.end);
					if (!this.#passed(since, wait)) insertRun(owed, from, to);
					from = to;
				}
				if (from < run.end) insertRun(owed, from, run.end);
			}
		}
		return owed;
	}

	/** Whether the reader lacks a key of `[start, end)` and waited its whole budget for each it lacks. */
	#waitedOut(start: bigint, end: bigint, delivered: Delivered): boolean {
		return (
			this.#waited.length > 0 &&
			this.#openIn(start, end, delivered).length > 0 &&
			this.#owedIn(start, end, delivered).length === 0
		);
	}

	/**
	 * The runs of `[start, end)` outside the span of every group held whole, where one may still
	 * start. Mirrors the Rust `Reader::outside_spans`.
	 */
	outsideSpans(start: bigint, end: bigint): Run[] {
		let open = runGaps(this.#spanned ? [this.#spanned] : [], start, end);
		for (const copy of this.#copies) open = open.flatMap((run) => hooks.outsideSpans(copy.sub, run.start, run.end));
		return open;
	}

	/**
	 * Whether the newest copy died, with no route replacing it yet, while the reader is still owed a
	 * group below `key`, which copy `next` offers, within its budget: the route replacing it is asked
	 * for that group, so an ordered read waits for the switch rather than pass it. Judged on the dead
	 * copy and on the one offering `key`, since the dead one may hold nothing newer. Arms the wakeup
	 * for when the budget gives the group up. Mirrors the Rust `Reader::died_owing_below`.
	 */
	#diedOwingBelow(next: Copy, key: bigint, delivered: Delivered): boolean {
		const last = this.#copies.at(-1);
		if (!last || last.replaced || !copyFailed(last) || this.#unreplaced) return false;
		const cursor = this.#shell.cursor.peek();
		const start = max(delivered.runEnd(0n) ?? 0n, cursor.start);
		const open = this.#owedIn(start, min(key, cursor.end ?? key), delivered);
		if (open.length === 0) return false;
		const budget = this.#readerBudget();
		const stale = (copy: Copy, key: bigint) => hooks.staleAt(copy.sub, key, undefined, this.within).expired();
		// By its newest key, since an older one may be past the budget alone.
		return open
			.flatMap((gap) => budget.runs(gap.start, gap.end))
			.some(([run]) => !stale(last, run.end - 1n) && (next === last || !stale(next, run.end - 1n)));
	}

	/** Whether no later route replaces the newest copy: the track failed, or its front let go. */
	get #unreplaced(): boolean {
		return this.failure !== undefined || this.route.concluded || this.route.refusal !== undefined;
	}

	#update(copy: Copy, reopen = false): void {
		// A closed copy still resolves replaced ranges against the groups it holds, for the window.
		const wire = this.#wire(copy);
		const closed = copy.sub.closed.peek();
		if (!(closed instanceof Error)) {
			// A widened range can take in buffered groups without a new arrival or a closed copy.
			// Route caps only narrow a copy. Reopening one there can leave a drained subscription
			// waiting on `closed` forever. Reader updates mirror Rust's `Copy::reopen` explicitly.
			if (reopen && typeof copy.done === "number") copy.done = undefined;
			// Restated, as the reader's ranges were, unless they only retuned a live join's max: a join
			// whose max alone changed is then placed afresh rather than retuned where the copy placed
			// the old one. Mirrors the Rust `Copy::ask_whole`.
			if (this.#shell.retuned()) copy.sub.update(wire);
			else hooks.restateSubscriber(copy.sub, wire);
		} else {
			// Its ranges stay as resolved when it closed, but the groups it still holds are picked in
			// the reader's Group Order: each takes the reader's policy, which keeps where it resolved.
			// Mirrors the Rust `Copy::send`, which edits every copy.
			const policy = rangesPolicy(wire.ranges ?? []);
			const prefs = hooks.preferences(copy.sub);
			const held = prefs.held();
			const add: (readonly [bigint, track.Range])[] = [];
			const placed = new Map<bigint, bigint>();
			for (const [index, [key, range]] of [...prefs.entries()].entries()) {
				const at = held[index].placed;
				if (at !== undefined) placed.set(key, at);
				const { priority, order } = policyOf(range);
				if (priority !== policy.priority || order !== policy.order) add.push([key, withPolicy(range, policy)]);
			}
			if (add.length > 0) hooks.editSubscriber(copy.sub, { retire: [], add, placed });
		}
	}

	/**
	 * Apply the reader's preferences and cursor to every copy once they changed. Their signals
	 * notify a microtask after a change, so every read applies them first too: a copy then picks
	 * and judges its groups by what the reader holds now, such as a just-lowered live {@link track.Live.max} or
	 * replaced ranges, not its last ones. Mirrors the Rust `Reader::sync`.
	 */
	#follow(): void {
		const subscription = this.#shell.subscription.peek();
		if (subscription !== this.#mirrored) {
			this.#mirrored = subscription;
			// New preferences may ask what a backfill failed to get.
			this.#refused = undefined;
			for (const copy of [...this.#copies, ...this.#rerouted]) this.#update(copy, true);
			// A copy just resolved replaced ranges against its cache, before its failover cap raised
			// them, so the reader takes that resolution now, the newest copy's first.
			const ranges = this.#ranges();
			if (this.#resolution && !sameSpans(this.#resolution.from, ranges)) {
				// The serving copy's resume point may cut off groups the new ranges cover.
				this.#resumed = true;
				this.#resolution = this.#fresh(ranges);
				for (let index = this.#copies.length - 1; index >= 0; index--) {
					if (this.#resolution.window.settled) break;
					const copy = this.#copies[index];
					// As in #window, a failed copy leaves the placement to the copy continuing the track.
					if (!this.route.concluded && copyFailed(copy)) continue;
					if (copy.from && sameSpans(copy.from, ranges)) this.#resolve(copy.resolved ?? []);
				}
			}
		}
		const cursor = this.#shell.cursor.peek();
		if (cursor === this.#bounded) return;
		const passed = this.#bounded.start;
		this.#bounded = cursor;
		for (const copy of [...this.#copies, ...this.#rerouted]) this.#bound(copy);
		if (cursor.start < passed) this.#backfill(cursor.start, passed);
		if (this.#ended) this.#letGo(this.#delivered);
	}

	/**
	 * Apply the reader's group cursor to `copy`, never below the copy's own resume point: groups
	 * under it were handed out by an earlier route, or never owed. A backfill has none: the
	 * reader's window and what it handed out decide what it takes.
	 */
	#bound(copy: Copy): void {
		const cursor = this.#shell.cursor.peek();
		const start = copy.backfill ? cursor.start : max(cursor.start, copy.floor ?? 0n);
		const replaced = copyEnd(copy);
		const end = replaced === undefined ? cursor.cap : min(cursor.cap ?? replaced, replaced);
		copy.sub.withRange({
			start: { included: start },
			end: end === undefined ? undefined : { excluded: end },
		});
	}

	/**
	 * Ask the newest copy's route for the groups from `start` up to `passed` under that copy's
	 * resume point, which a lowered floor newly covers. The copies that cached them may be gone,
	 * and that copy never asked for them, so a bounded copy of the same route asks for just those.
	 * One asked from a `raised` time start also reads the group holding it, under `start`.
	 */
	#backfill(start: bigint, passed: bigint, raised = false): void {
		const newest = this.#copies.at(-1);
		const resumed = newest && resumePoint(newest);
		if (this.#closed || this.#ended || this.failure || !newest || resumed === undefined) return;
		const end = min(passed, resumed);
		// Raised starts already checked judged coverage. Their folded keys may still need placement.
		if (!raised && this.#delivered.covers(start, end)) return;
		// What a backfill of this route already failed to get, it would fail to get again.
		const refused = this.#refused;
		if (refused?.generation === newest.generation && refused.start <= start && end <= refused.end) return;
		// A floor lowered again asks once. A copy that dropped a group from `start` on no longer
		// offers it, so it asks for nothing there.
		const closed = newest.source.from.closed;
		const asks = (copy: Copy) => {
			const point = resumePoint(copy);
			return (
				copy.source.from.closed === closed && copy.floor !== undefined && point !== undefined && point <= start
			);
		};
		if (this.#copies.some((copy) => asks(copy) && (copyEnd(copy) ?? UNBOUNDED) >= end)) return;
		// A later resume point widens the route's backfill rather than asking again, so flaps over
		// a gap keep one per route, reading again one that ran out. Waited for as long as a new one
		// would be.
		const widened = this.#copies
			.slice(0, -1)
			.find((copy) => !(copy.done instanceof Error) && copy.until !== undefined && asks(copy));
		if (widened) {
			widened.until = end - 1n;
			widened.since = now();
			widened.done = undefined;
			widened.fills = true;
			if (raised) widened.backfill = true;
			// Its own resolution ends at its earlier cap; the reader's does not.
			widened.resolved = this.#window().resolved();
			this.#update(widened);
			this.#bound(widened);
			this.wake();
			return;
		}
		const backfill: Pick<Copy, "floor" | "backfill" | "until" | "from" | "resolved"> = {
			floor: start,
			backfill: raised ? true : undefined,
			until: end - 1n,
		};
		this.#add(
			{
				generation: newest.generation,
				source: newest.source,
				sub: subscribe(this.route.view(newest.source), this.route.name, this.#wire(backfill), this.#audience),
				...backfill,
				// Bounded from the start: everything it may deliver is older than what the reader
				// already read, so it is waited for no longer than the reader's budget.
				replaced: true,
				since: now(),
				lease: 0,
				fills: true,
			},
			this.#copies.length - 1,
		);
	}

	/**
	 * Ask the serving route for the groups below its copy's resume point that the reader still
	 * lacks: a late or reordered one, or one in flight on the route it replaced, as one cursor on
	 * the logical track would still get. From the lowest gap within the reader's cursor and window,
	 * which decide what it reads, so groups already handed out are not asked for again below it. A
	 * gap past the reader's budget was already forgotten as handed out. A lowered cursor asks
	 * through {@link #backfill} itself. A time start the resume point raised is asked from its time,
	 * so the backfill places it at the group holding it, as the route would for a plain reader.
	 * Mirrors the Rust `Reader::backfill_gaps`, except that it still asks for a gap declared skipped
	 * after a group already read.
	 */
	#backfillGaps(delivered: Delivered): void {
		if (!this.#resumed) return;
		const window = this.#window();
		const raisedAt = this.#raised();
		// Kept until a copy places the ranges, but those whose start the resume point raised, which
		// only the backfill places: only then can the gaps they cover be judged.
		let floor = window.floor();
		const serving = this.#copies.at(-1);
		const resumed = serving && resumePoint(serving);
		if (floor === undefined && raisedAt.size !== window.unsettled().size) {
			// The gaps wait for the other ranges to place, but an owed raised start is asked now: its
			// backfill places it whatever they wait on, and a later ask finds it.
			if (resumed === undefined) return;
			let start: bigint | undefined;
			for (const [key, time] of raisedAt) {
				if (this.#owesStart(key, time, resumed, delivered))
					start = start === undefined ? time : min(start, time);
			}
			if (start !== undefined) this.#backfill(start, resumed, true);
			return;
		}
		if (floor === undefined) {
			if (raisedAt.size === 0) return;
			floor = window.runs()[0]?.start ?? 0n;
		}
		// A raised start whose groups from its time the reader already holds or passed owes nothing
		// under the resume point: placed at its time, it hands out what the group holding it would,
		// as none under it goes out.
		const owed: bigint[] = [];
		const placed: (Resolved | undefined)[] = [];
		const ranges = this.#ranges();
		for (const [key, time] of raisedAt) {
			if (resumed !== undefined && this.#owesStart(key, time, resumed, delivered)) {
				owed.push(time);
				continue;
			}
			const end = ranges[Number(key)]?.end;
			placed[Number(key)] = { start: time, end: end === undefined ? undefined : end + 1n, floored: true };
		}
		if (placed.length > 0) {
			this.#resolve(placed);
			// What the starts placed hold of the history a fold took unjudged is owed before the walk
			// below judges the gaps.
			this.#reopenFolded(delivered);
		}
		this.#resumed = false;
		if (resumed === undefined) return;
		// A group a replaced copy drains (see #mayDrain) is that copy's: the serving route is asked
		// from the lowest one none drains.
		const cursor = this.#shell.cursor.peek().start;
		// Each replaced copy's staleness verdict, taken once for the whole walk.
		const taking = new Map(
			this.#copies.filter((copy) => copy.replaced).map((copy) => [copy, hooks.taking(copy.sub)]),
		);
		// The copy left to drain group `key`, if any.
		const drains = (key: bigint) =>
			this.#copies.find((copy) => this.#mayDrain(copy, key, cursor, taking.get(copy)));
		let start: bigint | undefined;
		// Copies an earlier walk left keys to, whose set this walk's keys may now leave unsorted.
		const merged = new Set<Copy>();
		const from = max(floor, cursor);
		const open =
			from < resumed
				? [...delivered.gaps(from, resumed)].flatMap((gap) => this.outsideSpans(gap.start, gap.end))
				: [];
		for (const gap of open) {
			let key = gap.start;
			for (; key < gap.end; key++) {
				const copy = drains(key);
				if (!copy) break;
				// Added to what earlier walks left.
				if (copy.drains?.size) merged.add(copy);
				copy.drains ??= new Set();
				copy.drains.add(key);
			}
			if (key < gap.end) {
				start = key;
				break;
			}
		}
		// Kept ascending, so an ordered read's rescan stops at the group it hands out.
		for (const copy of merged) {
			copy.drains = new Set([...(copy.drains ?? [])].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0)));
		}
		// A raised start is asked from its time whatever the local floor, so the backfill places it,
		// and the group holding it is read once the floor lets it.
		for (const time of owed) start = start === undefined ? time : min(start, time);
		if (start === undefined) return;
		// The group holding a time start at or past where it is asked from may lie under it.
		const asked = start;
		const raised = this.#ranges().some((range) => {
			const time = rangeTime(range);
			return time !== undefined && asked <= time && time < resumed;
		});
		this.#backfill(start, resumed, raised);
	}

	/** Wake parked reads, so they look again and let go of what nothing needs. */
	wake(): void {
		this.#changed.update((n) => n + 1);
	}

	/** The newest open copy this reader holds of `source`'s broadcast. */
	copyOn(source: Source): Copy | undefined {
		return this.#copies.findLast(
			(copy) => copy.source.from.closed === source.from.closed && copy.sub.closed.peek() === undefined,
		);
	}

	/** Whether the track ended, with maybe groups still read. */
	get ended(): boolean {
		return this.#ended !== undefined;
	}

	/**
	 * Whether the reader may still read a copy of `source`, one that ran out cleanly included, or
	 * reads on past the end that one gave the track.
	 */
	reads(source: Source): boolean {
		if (this.#ended) return this.out.size > 0;
		return this.#copies.some(
			(copy) => copy.source.from.closed === source.from.closed && !(copy.sub.closed.peek() instanceof Error),
		);
	}

	/**
	 * The reader's copy of the route at `generation`, if it subscribed one, rather than a backfill of
	 * it: once the track ended, the one rerouted for the groups still read.
	 */
	copy(generation: number): Copy | undefined {
		const matches = (copy: Copy) => copy.generation === generation;
		return this.#copies.findLast(matches) ?? this.#rerouted.findLast(matches);
	}

	/**
	 * The copies other than `except` whose track still holds group `key` unfailed, newest first: the
	 * rerouted ones too, which continue a group though they hand none out.
	 */
	holding(key: bigint, except: Copy): Copy[] {
		const copies = [...this.#copies, ...this.#rerouted];
		const holding: Copy[] = [];
		for (let index = copies.length - 1; index >= 0; index--) {
			const copy = copies[index];
			if (copy !== except && hooks.holdsGroup(copy.sub, key)) holding.push(copy);
		}
		return holding;
	}

	cachedGroup(key: bigint, from = 0): GroupConsumer | undefined {
		for (let index = this.#copies.length - 1; index >= 0; index--) {
			const copy = this.#copies[index];
			const group = hooks.cachedGroup(copy.sub, key, from);
			if (group) return this.#handOut(copy, group);
		}
		return undefined;
	}

	cachedKeys(start: bigint, end: bigint): bigint[] {
		const keys = this.#copies.flatMap((copy) => hooks.cachedKeys(copy.sub, start, end));
		keys.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
		return keys.filter((key, index) => index === 0 || key !== keys[index - 1]);
	}

	/**
	 * The newest copy other than `except` whose track holds group `key` reset short, with a fresh
	 * reader of it: it still delivers the frames that arrived before the reset, from `index`.
	 */
	reset(key: bigint, index: number, except?: Copy): { copy: Copy; group: GroupConsumer } | undefined {
		const copies = [...this.#copies, ...this.#rerouted];
		for (let at = copies.length - 1; at >= 0; at--) {
			const copy = copies[at];
			const group = copy === except ? undefined : hooks.resetGroup(copy.sub, key, index);
			if (group) return { copy, group };
		}
		return undefined;
	}

	shownPast(key: bigint, at: number, index: number): number | undefined {
		let most: number | undefined;
		for (const copy of [...this.#copies, ...this.#rerouted]) {
			const shown = hooks.shownPast(copy.sub, key, at, index);
			if (shown !== undefined) most = Math.max(most ?? 0, shown);
		}
		return most;
	}

	resetGroup(key: bigint, index: number): GroupConsumer | undefined {
		const reset = this.reset(key, index);
		return reset && this.#handOut(reset.copy, reset.group);
	}

	// A frame's moq-timestamp Object ID follows from the group's content alone, so any copy that
	// proves it gives the same answer: read from each copy's cached group, newest copy first,
	// never mirrored, since a mirror replays every frame the group holds.
	cachedTimedId(key: bigint, index: number, timescale: Timescale): bigint | undefined {
		for (let at = this.#copies.length - 1; at >= 0; at--) {
			const copy = this.#copies[at];
			const id = copy && hooks.cachedTimedId(copy.sub, key, index, timescale);
			if (id !== undefined) return id;
		}
		return undefined;
	}

	// A group a replaced copy delivered landed all the same, so every copy counts.
	landed(start: bigint, end: bigint): Instant | undefined {
		let landed: Instant | undefined;
		for (const copy of this.#copies) {
			const arrived = hooks.landed(copy.sub, start, end);
			if (arrived && (!landed || arrived.gt(landed))) landed = arrived;
		}
		return landed;
	}

	judgedGroup(key: bigint): GroupConsumer | undefined {
		for (let index = this.#copies.length - 1; index >= 0; index--) {
			const copy = this.#copies[index];
			const group = hooks.cachedGroup(copy.sub, key);
			if (!group) continue;
			// Judged by the copy it is read from: this reader's own timeline stays empty.
			hooks.expireGroup(group, hooks.staleAt(copy.sub, key));
			return this.#handOut(copy, group);
		}
		return undefined;
	}

	/**
	 * `copy` handed out `key`. The serving copy's first group bounds the incumbent copies a switch
	 * left uncapped, just below it, unless they go (see {@link #delivering}): one a reader joining
	 * mid-switch reads (see {@link #joinIncumbent}), and one a switch before any group kept. What
	 * they hold under it may be groups the new route never has, and what is at or above it the new
	 * route delivers. Never below a group already handed out. A group it replays, already handed
	 * out, bounds nothing: the incumbent may still hold the next. Nor does a backfill of the
	 * serving route.
	 */
	#observe(copy: Copy, key: bigint): void {
		this.deliver(copy);
		if (copy.replaced || copy.generation !== this.#generation) return;
		if (this.#delivering(copy)) return;
		const bound = max(this.#newest ?? -1n, key - 1n);
		for (const replaced of this.#copies) {
			if (replaced === copy || !replaced.replaced || replaced.until !== undefined) continue;
			replaced.until = bound < 0n ? null : bound;
			this.#update(replaced);
			this.#bound(replaced);
		}
	}

	/**
	 * Serving `copy` delivers, which is when the Rust front splices it in. With nothing held nor
	 * handed out, the replaced copies a switch left uncapped have nothing to drain, so they go, as
	 * the Rust `Reader::sync` drops them on a switch without a boundary. Whether they went.
	 */
	#delivering(copy: Copy): boolean {
		this.route.delivered(copy.source);
		if (this.#newest !== undefined) return false;
		if (this.#copies.some((other) => other !== copy && hooks.latestKey(other.sub) !== undefined)) return false;
		this.#dropCopies((other) => other.replaced && other.until === undefined);
		return true;
	}

	/** Let go of every copy `drops` picks, learning first any end one declared, which outlives it. */
	#dropCopies(drops: (copy: Copy) => boolean): void {
		this.#learnEnd();
		this.#copies = this.#copies.filter((copy) => {
			if (!drops(copy)) return true;
			this.#drop(copy);
			return false;
		});
	}

	#deliverable(copy: Copy, key: bigint, delivered: Delivered, ordered: boolean): boolean {
		const end = copyEnd(copy);
		if (end !== undefined && key >= end) return false;
		// A range a copy placed during this read may hold a group a fold counted handed out.
		if (delivered.unjudged(key) && this.#window().holds(key)) this.#reopenFolded(delivered);
		// Arrival reads already applied the verdict before hand-out, so a wider budget can undo it.
		return !delivered.has(key) && (!ordered || !this.#superseded(copy, key));
	}

	// Whether a copy's next group, `key`, waits for the reader's window to be placed, which decides
	// whether it goes out: a failed copy's, until a copy continuing the track places it, and a
	// backfill's that no range placed so far holds, since only a placed range bounds the groups under
	// the resume point. Mirrors the Rust `Reader::poll_first`.
	#waits(copy: Copy, key: bigint): boolean {
		if (!this.#mayWait(copy)) return false;
		const failed = !this.route.concluded && copyFailed(copy);
		const window = this.#window();
		return window.pending && (failed || !window.holds(key));
	}

	// Whether the hold in `#waits` can apply to a copy at all, so only those peek before taking.
	#mayWait(copy: Copy): boolean {
		return (!this.route.concluded && copyFailed(copy)) || copy.backfill === true;
	}

	tryGroup(ordered: boolean, delivered: Delivered, dispositions: boolean, admit?: bigint): Recv {
		this.#delivered = delivered;
		this.sync();
		this.#learnEnd();
		if (this.#closed) return { kind: "done" };
		this.#groupsRead = true;
		if (!ordered && this.#shell.reoffer(this.within.budget)) this.#resumed = true;
		this.#reopenFolded(delivered);
		this.#reopen();
		this.#backfillGaps(delivered);
		if (dispositions) {
			const [dropped] = this.#takeDrops(delivered);
			if (dropped) return dropped;
		}
		// The first group any copy holds next: the lowest for an ordered read, else the first in
		// the subscription's Group Order. A replaced copy's buffered group comes before a later one
		// the serving copy already has. An arrival read still delivers a lower group that truly
		// arrives later.
		// A copy no switch replaced refusing the ranges fails the read before any copy hands out a
		// group, as the Rust `Reader::poll_first` meets it in the same pass as the groups: the serving
		// copy, or the last one while the front parks between routes.
		for (const copy of this.#copies) {
			if (copy.replaced || !this.#feeds(copy)) continue;
			const refused = hooks.refused(copy.sub);
			if (refused) return { kind: "error", error: refused, refused: true };
		}
		let owing: Copy[];
		for (;;) {
			const first = this.#first(ordered, delivered, admit);
			owing = first.owing;
			const next = first.next;
			if (!next) break;
			// An ordered hand-out passes every key below it: a group a copy was left to drain there, or
			// the candidate itself, that it no longer drains is asked of the serving route first.
			let waitedOut = false;
			if (ordered && first.key !== undefined) {
				const resumed = this.#resumed;
				this.#rescanDrains(delivered, first.key);
				if (this.#resumed && !resumed && this.#window().floor() !== undefined) {
					return this.tryGroup(ordered, delivered, dispositions, admit);
				}
				const floor = delivered.runEnd(0n) ?? 0n;
				this.#waited = this.#waited.filter(({ end }) => end > floor);
				if (first.key > floor && this.#copies.some((copy) => copy.fills || copyFailed(copy)))
					this.#clockGaps(first.key);
				if (this.#diedOwingBelow(next, first.key, delivered)) {
					const generation = this.route.generation;
					this.#settleDead();
					// The dead copy's route asks itself again, or a copy it replaced serves again.
					if (this.route.generation !== generation) {
						return this.tryGroup(ordered, delivered, dispositions, admit);
					}
					if (!this.#unreplaced) return { kind: "idle" };
				}
				// The fill's answer, its track giving the group up, or the budget wakes the read.
				if (this.#fillOwesBelow(next, first.key, delivered, first.backup !== undefined))
					return { kind: "idle" };
				// The serving copy ends the wait for a hole in its own feed itself, which reports it.
				waitedOut =
					(next !== this.#serving() || copyFailed(next)) && this.#waitedOut(floor, first.key, delivered);
			}
			if (first.backup && first.key !== undefined) {
				const group = hooks.cachedGroup(first.backup.sub, first.key);
				if (!group) return { kind: "idle" };
				hooks.expireGroup(group, hooks.staleAt(next.sub, first.key, undefined, this.within));
				this.#observe(next, first.key);
				return { kind: "group", group: this.#handOut(first.backup, group) };
			}
			// #first already excluded keys at or above admit. A headless candidate
			// may be discarded during the take, but nothing above it was cleared.
			const limit = ordered && first.key !== undefined ? first.key + 1n : admit;
			// A fill owes the reader nothing below the group, whatever else it asked and still waits on, nor
			// does any copy once the reader waited its budget out for those keys on the routes before it.
			const settled = ordered && (next.fills || waitedOut) ? first.key : undefined;
			const recv = this.#take(next, ordered, delivered, dispositions, limit, settled);
			if (recv.kind === "drop") {
				const [dropped] = this.#takeDrops(delivered);
				if (dropped) return dropped;
				continue;
			}
			if (recv.kind === "group") {
				const key = recv.group.start;
				const deliverable = this.#deliverable(next, key, delivered, ordered);
				if (!deliverable || !this.#inWindow(key)) {
					if (deliverable) this.#skip(next, key);
					recv.group.close();
					continue;
				}
				this.#observe(next, key);
				return { kind: "group", group: this.#handOut(next, recv.group) };
			}
			// The lowest buffered group keeps its place while its copy waits on a hole.
			// A newer copy must not pass it and permanently discard it from sequence order.
			if (ordered) {
				// A capped take can discard its last headless group and then end or fail.
				// Reselect after progress before another copy can pass the gap.
				if (hooks.peekGroup(next.sub, true, this.#orderedFloor(true, delivered)) !== first.key) continue;
				if (recv.kind === "idle") return recv;
			}
			break;
		}
		// The failed copies holding a group back for a placement, which still report their failure.
		const held = new Set<Copy>();
		// Whether a replaced copy failed this pass, owing the serving route a backfill.
		let owed = false;
		// The serving copy first: it is the one that keeps delivering.
		for (let index = this.#copies.length - 1; index >= 0; index--) {
			const copy = this.#copies[index];
			if (!this.#feeds(copy) || owing.includes(copy)) continue;
			for (;;) {
				const newest = this.#orderedFloor(ordered, delivered);
				// Its group stays there until placed, but how it ran out is still judged below. It got
				// a group, so its route did not refuse the track.
				const peeked = this.#mayWait(copy) ? hooks.peekGroup(copy.sub, ordered, newest) : undefined;
				if (peeked !== undefined && this.#waits(copy, peeked)) {
					this.deliver(copy);
					held.add(copy);
					break;
				}
				const recv = this.#take(copy, ordered, delivered, dispositions, admit);
				if (recv.kind === "drop") {
					const [dropped] = this.#takeDrops(delivered);
					if (dropped) return dropped;
					continue;
				}
				if (recv.kind === "group") {
					const key = recv.group.start;
					const deliverable = this.#deliverable(copy, key, delivered, ordered);
					if (!deliverable || !this.#inWindow(key)) {
						if (deliverable) this.#skip(copy, key);
						recv.group.close();
						continue;
					}
					this.#observe(copy, key);
					return { kind: "group", group: this.#handOut(copy, recv.group) };
				}
				// Drained: the track ended as the copy did, which is not cleanly when its
				// session went away short of the declared end, unless every group from where this reader
				// starts settled first. Mirrors the Rust `Reader::poll_first`.
				if (recv.kind === "done") {
					const closed = hooks.drained(copy.sub) ? null : copy.sub.closed.peek();
					copy.done = closed instanceof Error ? closed : hooks.arrived(copy.sub);
					if (!(closed instanceof Error) && hooks.subscriberEnd(copy.sub)) this.#settled = true;
				} else if (recv.kind === "error") {
					// A copy still serving that refuses the reader's ranges fails the read until they
					// change, as the read that met it says, so it is not done; a copy it replaced refusing
					// leaves the rest to the one now serving. Mirrors the Rust `Reader::poll_first`.
					if (recv.refused && !copy.replaced) return recv;
					copy.done = recv.error;
				} else if (this.#drained(copy, delivered)) copy.done = hooks.arrived(copy.sub);
				// What a replaced copy that just failed still had to drain is asked of the serving route.
				if (copy.replaced && copy.done instanceof Error) {
					this.#resumed = true;
					owed = true;
					// A backfill of the serving route that failed is not asked of that route again.
					const end = copyEnd(copy);
					if (copy.generation === this.#generation && copy.floor !== undefined && end !== undefined) {
						this.#refused = { generation: copy.generation, start: copy.floor, end };
					}
				}
				break;
			}
		}
		// A copy placing a range this pass takes back what it offered before: read that first.
		if (this.#reopenFolded(delivered)) return this.tryGroup(ordered, delivered, dispositions, admit);
		const resumed = this.#resumed;
		// Nothing to hand out, so a group a copy was left to drain and no longer drains is asked of
		// the serving route now, as a cursor asks a fill only once it holds nothing to read: a
		// backlog draining meanwhile costs no rescan per group.
		this.#rescanDrains(delivered);
		this.#letGo(delivered);
		// A copy that stopped draining a group, or was let go with one, owes the serving route a
		// backfill: ask now.
		if (this.#resumed && !resumed) owed = true;
		// A replaced copy that failed or was let go with a group to drain this pass owes the
		// serving route a backfill once the window is placed: ask now, before any end, since its
		// close already fired and no later group is sure to wake the read. A backfill that failed
		// is not asked again (`#refused`), so this ends. Mirrors the Rust `Reader::poll_first`.
		if (owed && this.#resumed && this.#window().floor() !== undefined) {
			return this.tryGroup(ordered, delivered, dispositions, admit);
		}
		// A copy that ran out or was let go no longer holds back a drop.
		if (dispositions) {
			const [dropped] = this.#takeDrops(delivered);
			if (dropped) return dropped;
		}
		const generation = this.route.generation;
		const end = this.#end((copy) => {
			if (typeof copy.done === "number") return null;
			const failed = held.has(copy) ? copy.sub.closed.peek() : undefined;
			return copy.done ?? (failed instanceof Error ? failed : undefined);
		});
		// A revert serves the copy the failed replacement capped again, which may hold the next
		// group already.
		if (end.kind === "idle" && this.route.generation !== generation) {
			return this.tryGroup(ordered, delivered, dispositions, admit);
		}
		return end;
	}

	hasUnreadGroup(start: bigint, end: bigint | undefined, delivered: Delivered, afterExpiry?: boolean): boolean {
		return this.#copies.some((copy) => hooks.hasUnreadGroup(copy.sub, start, end, delivered, afterExpiry));
	}

	/**
	 * Whether the reader's bounded {@link #window} has nothing left to deliver, once no replaced
	 * copy may still deliver a group under its bound: every group of the whole window is handed out
	 * (in `delivered`) or accounted for, as {@link #accounts} judges. Mirrors the Rust
	 * `Reader::exhausted`.
	 */
	exhausted(delivered: Delivered, ordered: boolean): boolean {
		const serving = this.#judging(delivered);
		if (!serving) return false;
		// The reader's own window, as its copies placed it: the subscriber's leaves its anchors to them.
		const window = this.#window();
		this.#reopenFolded(delivered);
		const end = window.end();
		if (end === undefined || window.pending) return false;
		const gaps = window.runs(window.floor() ?? 0n, end).flatMap((run) => [...delivered.gaps(run.start, run.end)]);
		return this.#accounts(serving, delivered, gaps, ordered);
	}

	/**
	 * Whether every key of `gaps`, which `delivered` lacks, is accounted for, once no replaced copy
	 * may still deliver a group under its bound; see {@link #accounts}.
	 */
	accounts(delivered: Delivered, gaps: readonly Run[], ordered: boolean): boolean {
		const serving = this.#judging(delivered);
		return serving !== undefined && this.#accounts(serving, delivered, gaps, ordered);
	}

	/**
	 * The serving copy, once the reader may judge what is accounted for: a route between copies,
	 * a backfill still to ask, or a replaced copy that may still deliver leaves nothing to judge.
	 * Lets go of the copies nothing needs any more either way.
	 */
	#judging(delivered: Delivered): Copy | undefined {
		this.sync();
		if (this.#closed || this.#ended || this.#resumed) return undefined;
		const serving = this.#copies.at(-1);
		if (!serving || serving.replaced || serving.done !== undefined || serving.generation !== this.#generation) {
			return undefined;
		}
		return this.#letGo(delivered) ? undefined : serving;
	}

	/**
	 * Whether every key of `gaps`, which `delivered` lacks, is accounted for.
	 *
	 * Under the serving copy's resume point, a key the cursor admits was the copies' it replaced, each
	 * let go once it had nothing more. One it keeps out stays owed, as on one cursor, until a copy held
	 * now declares it skipped or the asked copy's fills give it up, and the serving route is asked for those no copy does (see
	 * {@link #ask}), so its answer settles them however many copies came and went. The serving copy
	 * judges the rest by where it placed the reader's ranges itself: a time a copy held no group for
	 * places the reader's window at the time itself, wider than any group the serving copy reads.
	 * Mirrors the Rust `Reader::accounts`.
	 */
	#accounts(serving: Copy, delivered: Delivered, gaps: readonly Run[], ordered: boolean): boolean {
		const window = this.#window();
		if (window.end() === undefined || window.pending) return false;
		const resumed = resumePoint(serving) ?? 0n;
		const open: Run[] = [];
		const above: Run[] = [];
		for (const gap of gaps) {
			for (const run of this.#keptOut(gap, resumed)) {
				for (const unknown of this.#unskipped(run)) insertRun(open, unknown.start, unknown.end);
			}
			const split = min(max(resumed, gap.start), gap.end);
			if (split < gap.end) above.push({ start: split, end: gap.end });
		}
		if (open.length > 0) {
			// What the asked copy's fills gave up is accounted for, as on one cursor.
			let owed: Run[] = open;
			for (const gone of this.#ask(open)) owed = removeRun(owed, gone.start, gone.end);
			if (owed.length > 0) return false;
		}
		return hooks.accountsFor(serving.sub, delivered, above, ordered);
	}

	/**
	 * The parts of `gap` under the serving copy's resume point `resumed` that the cursor keeps out:
	 * owed, as on one cursor, until a copy declares them skipped. Mirrors the Rust `Reader::kept_out`.
	 */
	#keptOut(gap: Run, resumed: bigint): Run[] {
		const cursor = this.#shell.cursor.peek();
		const split = min(max(resumed, gap.start), gap.end);
		return [
			{ start: gap.start, end: min(split, cursor.start) },
			{ start: cursor.end === undefined ? split : max(cursor.end, gap.start), end: split },
		].filter((run) => run.start < run.end);
	}

	/** The parts of `run` neither recorded nor declared skipped by a copy held now. */
	#unskipped(run: Run): Run[] {
		const held = new Delivered();
		for (const skip of this.skippedIn(run.start, run.end)) held.addRun(skip.start, skip.end);
		return [...held.gaps(run.start, run.end)];
	}

	/**
	 * Ask the serving route for the hull of `open`, the keys the cursor keeps out that are neither
	 * recorded nor declared skipped by a copy held now. Its answer settles each such key as it would on one
	 * cursor: a skip, or a fill that gives it up, accounts for it, while a group or a drop leaves it owed. A copy of that route
	 * already asked for them, kept by {@link #letGo} until {@link #skipped} records them, asks nothing
	 * more, so neither a reader waiting on the answer nor one a group holds open asks again. Its
	 * track may forget a skip it answered before the rest lands, so it asks its fills for those it
	 * cannot prove, returning the keys of `open` those fills gave up. Mirrors the Rust `Reader::ask`.
	 */
	#ask(open: Run[]): Run[] {
		const givenUp: Run[] = [];
		const first = open.at(0);
		const last = open.at(-1);
		if (!first || !last) return givenUp;
		const keys = { start: first.start, end: last.end };
		this.#backfill(keys.start, keys.end);
		const serving = this.#copies.at(-1);
		if (!serving) return givenUp;
		for (const copy of this.#copies.slice(0, -1)) {
			const end = copyEnd(copy);
			if (copyAskedFor(copy, serving, keys.start) && end !== undefined && end >= keys.end) {
				for (const gone of hooks.askUnproven(copy.sub, open)) insertRun(givenUp, gone.start, gone.end);
			}
		}
		return givenUp;
	}

	takeDrops(delivered: Delivered, drain?: { passing?: bigint }): (Recv & { kind: "drop" })[] {
		this.#delivered = delivered;
		this.sync();
		this.#learnEnd();
		return this.#takeDrops(delivered, drain);
	}

	/**
	 * The runs the serving copy gave up that `delivered` lacks and no other copy may still
	 * deliver. Only the serving copy's verdicts count; a copy it replaced may still deliver what
	 * is under its bound, so a run there waits until that copy no longer feeds. Mirrors the
	 * Rust `Reader::poll_drop`.
	 *
	 * With `drain.passing`, an ordered read is about to pass every key below it, so each one that a
	 * route change left owed comes back too: no copy delivers one afterwards; see {@link #lostBelow}.
	 * Mirrors the Rust `Reader::take_drops_below`.
	 */
	#takeDrops(delivered: Delivered, drain?: { passing?: bigint }): (Recv & { kind: "drop" })[] {
		if (this.#closed) return [];
		// Below what the reader handed out or passed, no copy's drop is reported, so each copy's
		// record folds there, even one that hands out nothing while the reader returns gaps.
		const at = delivered.runEnd(0n) ?? 0n;
		for (const copy of this.#copies) hooks.fold(copy.sub, at);
		const serving = this.#serving();
		if (serving) this.#collectDrops(serving);
		const passing = drain?.passing;
		const cursor = this.#shell.cursor.peek();
		const feeding = this.#feeding(serving);
		const taken: (Recv & { kind: "drop" })[] = [];
		// A publisher takes one run per poll. Recheck only what we visit, since a late
		// group or a new subscription can supersede a verdict between those polls.
		const cut: Run[] = [];
		runs: for (const run of this.#drops) {
			if (delivered.covers(run.start, run.end)) {
				cut.push(run);
				continue;
			}
			const { reason, maxAge } = run;
			const held = serving && run.received ? hooks.staleHeld(serving.sub, run.start, run.end) : [run];
			if (run.received) {
				for (const gap of runGaps(held, run.start, run.end)) cut.push(gap);
			}
			for (const span of held) {
				const end = min(span.end, cursor.end ?? span.end);
				for (const gap of delivered.gaps(max(span.start, cursor.start), end)) {
					let start = gap.start;
					if (passing !== undefined && start < passing) {
						const below = min(gap.end, passing);
						taken.push({ kind: "drop", start, end: below, reason, maxAge });
						start = below;
					}
					for (const open of runGaps(feeding, start, gap.end)) {
						taken.push({ kind: "drop", ...open, reason, maxAge });
						if (!drain) break runs;
					}
				}
			}
		}
		// Whole runs at the head leave in amortized constant time. Split or deferred
		// runs need one sweep over the queue. Neither case counts a drop as delivered.
		const removed = cut.length
			? [...cut, ...taken].sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0))
			: taken;
		for (let i = 0; i < removed.length; i++) {
			const head = this.#drops.first;
			if (head && head.start === removed[i].start && head.end === removed[i].end) this.#drops.shift();
			else {
				this.#drops = new Queue(subtractRuns([...this.#drops], removed.slice(i)));
				break;
			}
		}
		if (passing === undefined) return taken;
		const told: Run[] = [];
		for (const run of taken) insertRun(told, run.start, run.end);
		for (const lost of this.#lostBelow(passing, delivered)) {
			for (const run of runGaps(told, lost.start, lost.end)) {
				const last = this.#copies.at(-1);
				const stale =
					this.#waitedOut(run.end - 1n, run.end, delivered) ||
					(last && hooks.staleAt(last.sub, run.end - 1n, undefined, this.within).expired());
				taken.push({ kind: "drop", ...run, reason: stale ? "old" : "drop" });
			}
		}
		return taken;
	}

	/**
	 * The keys below `below` a route change left owed that `delivered` lacks: those up to the group the
	 * serving copy resumed at, which a backfill or a replaced copy delivers, and every one while no route
	 * replaced a dead copy. The serving copy judges the keys above, but a route that never held the group
	 * it resumed at takes it for history before the track's start. However the read stopped waiting for
	 * one, by its budget, a refusal, or a failure, passing it is a gap. So is a group any copy received
	 * once there were several: the one handed out may come from another copy than the serving one, which
	 * has yet to judge what lies below. A reader following one live route has none: its copy judges what
	 * it passes. Mirrors the Rust `Reader::lost_below`, whose serving copy judges those keys as it offers
	 * its next group.
	 */
	#lostBelow(below: bigint, delivered: Delivered): Run[] {
		const last = this.#copies.at(-1);
		if (!last) return [];
		const start = max(delivered.runEnd(0n) ?? 0n, this.#shell.cursor.peek().start);
		if (start >= below) return [];
		const lost = this.#copies.length > 1 || this.#received ? this.arrivedIn(start, below) : [];
		const end = copyFailed(last) ? below : last.floor === undefined ? 0n : min(last.floor + 1n, below);
		if (start < end) {
			// The track may just start above the keys below: none is lost under the first group the
			// reader knows of, one handed out, one that arrived, even if cut since, or where a live join
			// was placed.
			const first = this.#learnFirst();
			const joined = this.#joinPlaced();
			const from = first === undefined || joined === undefined ? (first ?? joined ?? end) : min(first, joined);
			if (from < end) insertRun(lost, max(start, from), end);
		}
		return lost.flatMap((run) => this.#openIn(run.start, run.end, delivered));
	}

	/** Fold what the copies received into {@link #lowest}, and return it. Mirrors the Rust `Reader::learn_first`. */
	#learnFirst(): bigint | undefined {
		for (const copy of this.#copies) {
			const arrived = hooks.firstArrived(copy.sub);
			if (arrived !== undefined) this.#lowest = min(this.#lowest ?? arrived, arrived);
		}
		return this.#lowest;
	}

	/** The lowest group a live join of the reader was placed at. Mirrors the Rust `Reader::joined`. */
	#joinPlaced(): bigint | undefined {
		const ranges = this.#ranges();
		let joined: bigint | undefined;
		for (const [index, at] of this.#window().resolved().entries()) {
			const range = ranges[index];
			if (at?.floored && range && isLive(range)) joined = min(joined ?? at.start, at.start);
		}
		return joined;
	}

	// The groups a copy other than `serving` may still deliver, whose drops wait on it.
	#feeding(serving: Copy | undefined): Run[] {
		const cursor = this.#shell.cursor.peek();
		const feeding: Run[] = [];
		for (const copy of this.#copies) {
			if (copy === serving || !this.#feeds(copy)) continue;
			// A backfill owes what the reader's window hands out below its floor too, as #bound reads it.
			const start = copy.backfill ? cursor.start : max(cursor.start, copy.floor ?? 0n);
			insertRun(feeding, start, copyEnd(copy) ?? UNBOUNDED);
		}
		return feeding;
	}

	/**
	 * The first run of `[start, end)` that settles the reader, that no copy may still deliver and
	 * the reader has not been handed, as `trySkip` and `#takeDrops` would report it: a skip this
	 * reader kept from a copy it let go, or the serving copy's drop. Mirrors the Rust
	 * `Reader::next_settled_drop`.
	 */
	nextSettledDrop(start: bigint, end: bigint): DropRun | undefined | "pending" {
		this.sync();
		const delivered = this.#delivered;
		// Judged after retention, as the drop poll is: a lowered start may need a replaced copy again, so
		// it feeds.
		this.#letGo(delivered);
		// No route serving yet gave no verdict yet, which is not the same as none; once the front
		// concluded without one, none comes.
		const serving = this.#serving();
		if (!serving) return this.route.concluded ? undefined : "pending";
		const cursor = this.#shell.cursor.peek();
		start = max(start, cursor.start);
		end = min(end, cursor.end ?? end);
		const feeding = this.#feeding(serving);
		const window = this.#window();
		// The retained skips and the serving copy's drops are walked each from its own cursor, and each
		// candidate is looked up once and kept until it is judged.
		let [skips, drops] = [start, start];
		let skip: Run | undefined;
		let drop: DropRun | undefined;
		for (;;) {
			if (!skip && skips < end) {
				skip = this.route.skips.held({ start: skips, end });
				skips = end;
			}
			// Only up to the next skip, which goes first, so a walk past many skips never scans the
			// copy's drops beyond each one again.
			const until = skip ? max(skip.start, drops) : end;
			if (!drop && drops < until) {
				const found = hooks.nextSettledDrop(serving.sub, drops, until);
				if (found === "pending") return "pending";
				drop = found;
				drops = until;
			}
			// The serving copy may never have learned a skip this reader kept, which goes first where
			// both start, as trySkip reports it first.
			let held: DropRun;
			const kept = skip !== undefined && !(drop && drop.start < skip.start);
			if (skip && kept) {
				[held, skip] = [{ ...skipHole(), ...skip }, undefined];
			} else if (drop) {
				// Judged only up to the next skip, so passing a drop that is no verdict never steps over
				// that skip. The rest is looked up again. A skip goes whole: whatever it returns settles
				// every key it covers, a drop there included.
				[held, drop] = [{ ...drop, end: skip ? min(drop.end, skip.start) : drop.end }, undefined];
			} else return undefined;
			let open: Run | undefined;
			// Within the reader's window, as trySkip clips it.
			if (held.reason === "skip") {
				for (const clipped of window.runs(held.start, held.end)) {
					open = delivered.reportGaps(clipped.start, clipped.end).next().value;
					if (open) break;
				}
			} else if (!(held.reason === "drop" && copyFailed(serving))) {
				// A drop from a copy whose route failed is no verdict, as #queueDrop judges it: another
				// route may deliver. Mirrors the Rust `route_failed` filter.
				for (const gap of delivered.reportGaps(held.start, held.end)) {
					open = runGaps(feeding, gap.start, gap.end)[0];
					if (open) break;
				}
			}
			if (open) return { ...held, start: open.start, end: open.end };
			if (kept) skips = held.end;
			else drops = held.end;
		}
	}

	// Queue every run the serving copy gave up since the last call. An ordered read calls it before
	// the copy hands out a group too: that hand-out folds the copy's record past the keys below it,
	// where it would no longer report a run it gave up there, as the Rust `take_drops_below` finds.
	#collectDrops(serving: Copy): void {
		// Folded in at once: a peer controls how many runs a drain returns. The copy reports each key
		// once, so they are disjoint.
		const runs: DropRun[] = [];
		for (let dropped = hooks.tryDrop(serving.sub, true); dropped; dropped = hooks.tryDrop(serving.sub, true)) {
			const run = this.#dropRun(serving, dropped);
			if (run) {
				this.#noteStaleDrop(run);
				runs.push(run);
			}
		}
		if (!runs.length) return;
		runs.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
		this.#drops = new Queue(insertDrops([...this.#drops], runs));
	}

	// Queue a run the serving copy gave up, to report once no other copy may still deliver it.
	#queueDrop(serving: Copy, dropped: Recv & { kind: "drop" }): void {
		const run = this.#dropRun(serving, dropped);
		if (!run) return;
		this.#noteStaleDrop(run);
		this.#drops = new Queue(insertDrops([...this.#drops], [run]));
	}

	#noteStaleDrop(run: DropRun): void {
		if (run.maxAge === undefined) return;
		this.#hasStaleDrops = true;
		const last = this.#lastGapBudget;
		if (!last) return;
		for (const [, within] of last.runs(run.start, run.end)) {
			if (within > run.maxAge) {
				this.#staleDropsRev++;
				return;
			}
		}
	}

	// The lowest key copies may still read or fill for an ordered read: never below the newest
	// group handed out nor below any prefix of returned gaps already settled in `delivered`.
	#orderedFloor(ordered: boolean, delivered: Delivered): bigint | undefined {
		const newest = this.#newest === undefined ? undefined : this.#newest + 1n;
		if (!ordered) return newest;
		const floor = delivered.runEnd(0n);
		if (floor === undefined) return newest;
		return newest === undefined ? floor : max(newest, floor);
	}

	// The run to queue for one the serving copy gave up, if it says anything of the track.
	#dropRun(serving: Copy, dropped: Recv & { kind: "drop" }): DropRun | undefined {
		// A copy failing is no verdict. Another route or a fill may still deliver the group.
		if (dropped.reason === "drop" && (dropped.failed || copyFailed(serving))) return undefined;
		if (dropped.start >= dropped.end) return undefined;
		// A stale run the copy holds came from its upstream, which a new subscription may supersede.
		const received =
			dropped.maxAge !== undefined && hooks.staleHeld(serving.sub, dropped.start, dropped.end).length > 0;
		const { start, end, reason, maxAge, cap, refusal } = dropped;
		return { start, end, reason, maxAge, cap, received, own: undefined, refusal };
	}

	// Take `copy`'s next group past the newest handed out. Under `dispositions`, the serving copy
	// returns first what its budget skips on the way, which is queued, so a publisher hears of it
	// before the group, as from a direct reader; only the serving copy's verdicts count.
	// With `settled`, the copy owes the reader nothing below that key.
	#take(
		copy: Copy,
		ordered: boolean,
		delivered: Delivered,
		dispositions: boolean,
		admit?: bigint,
		settled?: bigint,
	): Recv {
		const newest = settled ?? this.#orderedFloor(ordered, delivered);
		if (ordered && copy === this.#serving()) this.#collectDrops(copy);
		const serving = dispositions ? this.#serving() : undefined;
		const recv = take(copy, ordered, newest, copy === serving && "budget", admit);
		if (recv.kind === "drop" && serving) this.#queueDrop(serving, recv);
		return recv;
	}

	// Whether `copy`, bounded where it was replaced, ran out under that bound: its track ended, no
	// fill still owes it a group, and it holds nothing there unread. Its subscriber would park on a
	// group past the bound instead, as one past a local cap waits for it to rise, but the reader
	// moves this bound itself by asking again. Mirrors the Rust arrival cursor ending on a complete
	// track. Judged right after a read, which records whether it waits on a fill.
	#drained(copy: Copy, delivered: Delivered): boolean {
		const end = copyEnd(copy);
		if (end === undefined || hooks.awaitsFill(copy.sub)) return false;
		const start = max(this.#shell.cursor.peek().start, copy.floor ?? 0n);
		return hooks.spent(copy.sub, start, end, delivered);
	}

	// A copy that ran out cleanly still takes a group in flight below its end while the read stays
	// open, as a cursor still reading it would. One landing on the serving copy may lie under its
	// resume point, which is not that copy's to read, and a backfill that already ran out was let
	// go: ask its route again. Mirrors the Rust `Reader::poll_first`.
	#reopen(): void {
		const serving = this.#serving();
		for (const copy of this.#copies) {
			if (typeof copy.done !== "number" || hooks.arrived(copy.sub) <= copy.done) continue;
			copy.done = undefined;
			if (copy === serving && !copy.replaced && copy.floor !== undefined) this.#resumed = true;
		}
	}

	// Re-arm the walk once a group a walk left a copy to drain, which the reader still lacks, no
	// longer drains there: evicted, given up as stale, or its copy failed or spent its budget. The
	// serving route is then asked for it after all, as a cursor on the track would ask again. Costs
	// the groups left to drain, each one a copy holds. Mirrors the Rust `Reader::rescan_drains`.
	//
	// With `through`, only the groups up to that key, which an ordered read checks before it hands
	// it out and passes those below: the copy offering it may hold it without its head, so not
	// drain it. Each copy keeps its keys ascending, so this costs the groups handed out since.
	#rescanDrains(delivered: Delivered, through?: bigint): void {
		const cursor = this.#shell.cursor.peek().start;
		for (const copy of this.#copies) {
			if (copy.drains === undefined) continue;
			let taking: ((key: bigint) => boolean) | undefined;
			let drains = true;
			for (const key of copy.drains) {
				if (delivered.has(key)) {
					copy.drains.delete(key);
					continue;
				}
				if (through !== undefined && key > through) break;
				taking ??= hooks.taking(copy.sub);
				if (this.#mayDrain(copy, key, cursor, taking)) continue;
				drains = false;
				break;
			}
			if (drains) continue;
			copy.drains = undefined;
			this.#resumed = true;
		}
	}

	// Whether `copy` drains group `key` for a reader whose cursor starts at `cursor`: replaced and
	// still read, holding the group's head under its cap and inside its own ranges, and its read
	// `taking` still offers it. A copy that failed or spent its drain budget delivers nothing more,
	// even while a read still leases it, and one holding a group without its head may give that
	// group up, so neither drains. Mirrors the Rust `Copy::may_drain`.
	#mayDrain(copy: Copy, key: bigint, cursor: bigint, taking: ((key: bigint) => boolean) | undefined): boolean {
		return (
			copy.replaced &&
			copy.done === undefined &&
			(hooks.keeps(copy.sub, key) || !this.#lapsed(copy, this.#budget())) &&
			(copy.backfill ? cursor : max(cursor, copy.floor ?? 0n)) <= key &&
			key < (copyEnd(copy) ?? UNBOUNDED) &&
			taking?.(key) === true &&
			!copyFailed(copy) &&
			hooks.holdsGroup(copy.sub, key, true) &&
			!this.#superseded(copy, key, this.#budget())
		);
	}

	// Whether `copy` may still feed groups: its channel has not run out, nor a full budget passed
	// since a drain or a backfill's ask started it (see {@link Copy.since}). Each group a switch's
	// copy offers is judged on its own; see {@link #superseded}.
	#feeds(copy: Copy): boolean {
		return copy.done === undefined && !this.#isSpent(copy, this.#budget());
	}

	// Whether `copy` lapsed with nothing left the reader's budget never gives up: a group since its
	// live joins started, with something to read. Mirrors the Rust `Copy::is_spent`.
	#isSpent(copy: Copy, within: number): boolean {
		return this.#lapsed(copy, within) && this.#newestKept(copy) === undefined;
	}

	// The newest group below `cap` the reader still lacks on `copy` and its budget never gives up; see
	// `hooks.newestKept`.
	#newestKept(copy: Copy, cap?: bigint): bigint | undefined {
		const cursor = this.#shell.cursor.peek();
		const start = copy.backfill ? cursor.start : max(cursor.start, copy.floor ?? 0n);
		const end = copyEnd(copy);
		return hooks.newestKept(copy.sub, start, end === undefined ? cap : min(end, cap ?? end), this.#delivered);
	}

	// `copy` gave up `key`, a group outside the reader's window, for good: a widened window asks
	// its route again for it.
	#skip(copy: Copy, key: bigint): void {
		copy.dropped = max(copy.dropped ?? 0n, key + 1n);
	}

	// The copy whose next group is the first deliverable one in the reader's window, dropping any
	// it holds next that are not, and the copies whose ordered cursor is left on such a group
	// because the window still owes a lower one that may yet land there. First is the lowest for an
	// ordered read, else the first in the subscription's Group Order. Mirrors the Rust `poll_first`.
	// A group at or past `admit` (ordered reads only) stays next, unjudged.
	#first(
		ordered: boolean,
		delivered: Delivered,
		admit?: bigint,
	): { next?: Copy; key?: bigint; backup?: Copy; owing: Copy[] } {
		let first: { copy: Copy; key: bigint } | undefined;
		const owing: Copy[] = [];
		const floor = ordered ? (delivered.runEnd(0n) ?? 0n) : 0n;
		const nextFloor = this.#orderedFloor(ordered, delivered);
		const ascending = ordered || rangesPolicy(this.#shell.subscription.peek()?.ranges ?? []).order === "ascending";
		for (const copy of this.#copies) {
			if (!this.#feeds(copy)) continue;
			for (;;) {
				const key = hooks.peekGroup(copy.sub, ordered, nextFloor);
				// At or past `admit`, it stays next, unjudged.
				if (key === undefined || this.#waits(copy, key) || (admit !== undefined && key >= admit)) break;
				const deliverable = this.#deliverable(copy, key, delivered, ordered);
				if (deliverable && this.#inWindow(key)) {
					// A tie goes to the newer copy, so the serving one hands out its first group and
					// bounds the copies it replaced.
					if (!first || (ascending ? key <= first.key : key >= first.key)) first = { copy, key };
					break;
				}
				// Skipping an ordered cursor past a group the window still owes below would lose it.
				if (ordered && deliverable && this.#owesBelow(copy, floor, key, delivered)) {
					owing.push(copy);
					break;
				}
				const recv = take(copy, ordered, nextFloor, false, ordered ? key + 1n : undefined);
				if (recv.kind !== "group") break;
				if (deliverable) this.#skip(copy, recv.group.start);
				recv.group.close();
			}
		}
		// A switch caps the old subscription, but its cache may still hold a group past
		// that cap. A failed live slot on the serving route lets us read that key there.
		const serving = this.#serving();
		let backup: Copy | undefined;
		if (serving && this.#copies.length > 1 && this.#feeds(serving)) {
			const { start, end } = this.#shell.cursor.peek();
			for (const key of hooks.failedLive(serving.sub)) {
				if (
					key < max(start, serving.floor ?? 0n) ||
					key < floor ||
					(end !== undefined && key >= end) ||
					(admit !== undefined && key >= admit)
				)
					continue;
				if (first && (ascending ? key >= first.key : key <= first.key)) continue;
				if (
					delivered.has(key) ||
					!this.#inWindow(key) ||
					this.#waits(serving, key) ||
					this.skippedIn(key, key + 1n).length
				)
					continue;
				const held = this.#copies.findLast((copy) => copy !== serving && hooks.holdsGroup(copy.sub, key, true));
				if (!held || hooks.staleAt(serving.sub, key, undefined, this.within).expired()) continue;
				first = { copy: serving, key };
				backup = held;
			}
		}
		return { next: first?.copy, key: first?.key, backup, owing };
	}

	/**
	 * Whether the track ended, once the serving copy's channel (as `done` reads it) ran out:
	 * cleanly, or with a verdict a route failure does not excuse.
	 */
	#end(done: (copy: Copy) => Error | null | undefined): Recv & { kind: "idle" | "done" | "error" } {
		const failure = this.failure;
		if (failure) return { kind: "error", error: failure };
		const route = this.route;
		const last = this.#copies.at(-1);
		const serving = last?.generation === this.#generation ? last : undefined;
		const ended = serving ? done(serving) : undefined;
		const end = this.#learnEnd();
		const window = this.#window();
		const windowEnd = window.end();
		if (
			serving &&
			ended === null &&
			serving.sub.closed.peek() === undefined &&
			windowEnd !== undefined &&
			(end === undefined || windowEnd < finalKey(end) || (window.floor() ?? 0n) > 0n)
		) {
			// A group still to land on a replaced copy is waited for, as `#conclude` does.
			return this.#letGo(this.#delivered) ? { kind: "idle" } : { kind: "done" };
		}
		// The serving copy drained a complete track: that is its end, whichever route would
		// serve it next. Once the track ended, a copy let go held nothing more.
		if (serving ? ended === null : this.#ended) return this.#conclude() ? { kind: "done" } : { kind: "idle" };
		// Cut off with history still owed, which an ended read asks no later route for.
		if (this.#ended && ended instanceof Error) return this.#fail(ended);
		if (ended instanceof Error) {
			// A copy it replaced finished the track and the reader owes nothing below that end:
			// the track ended cleanly whoever serves it now. Mirrors the Rust front. The failing
			// copy's own end, or one whose copy failed short of it, never settled.
			const owed = max(this.#shell.cursor.peek().start, (this.#newest ?? -1n) + 1n);
			const settled =
				this.#settled ||
				this.#copies.some(
					(copy) =>
						copy !== serving &&
						hooks.subscriberEnd(copy.sub) !== undefined &&
						hooks.peekLargest(copy.sub).ended &&
						!(copy.sub.closed.peek() instanceof Error),
				);
			if (end && settled && finalKey(end) <= owed) return this.#conclude() ? { kind: "done" } : { kind: "idle" };
			if (serving && route.fallBack(serving.source)) return { kind: "idle" };
			if (serving && this.#revert(serving, ended)) return { kind: "idle" };
			// A refusal from a route that still serves is the track's answer, and a name its source
			// has no track of is that here too.
			if (!serving || !sourceFailed(ended, serving.source)) {
				if (serving && hooks.trackAbsent(serving.sub)) return this.#absent(ended);
				return this.#fail(ended);
			}
			if (route.refusal) return this.#fail(route.refusal);
			// The route that failed it still serves and is not going away, so no move replaces
			// the copy. As in the Rust front, a received route that lost the content judged the
			// route, not the track: the read waits for the next route, since asking the same one
			// again could only replace the withdrawal's cause with a refusal, and that route's
			// news follows on the same session. A local broadcast's word is the track's verdict.
			// Otherwise one that delivered nothing, or nothing past the copies that failed before it,
			// is the route refusing the track, and any other is subscribed afresh. A concluded route
			// has no front left to move it, so its loss ends the read.
			if (serving && route.source === serving.source && !closing(ended)) {
				if (this.#strands(serving, ended)) {
					route.strand(serving.source, serving.delivered ?? false);
					return { kind: "idle" };
				}
				if (!serving.delivered) {
					route.refuse(ended);
					return this.#fail(ended);
				}
				if (this.lost(serving, ended)) return this.#fail(ended);
				if (!route.progressed(hooks.written(serving.sub))) {
					route.refuse(ended);
					return this.#fail(ended);
				}
				route.resubscribe();
			}
		}
		// Refused before any copy fed it: nothing will.
		if (!last && route.refusal) return this.#fail(route.refusal);
		if (route.concluded) {
			// The serving copy gives the final verdict. Without one, the track is unroutable.
			if (!serving) return this.#fail(dropped());
			if (ended instanceof Error) return this.#fail(ended);
		}
		return { kind: "idle" };
	}

	/**
	 * Judge what the newest copy failing makes of the track while a group it held is held back, as the
	 * read that runs it out would: its route may be asked again, a copy it replaced may serve again,
	 * or the track may end.
	 */
	#settleDead(): void {
		const serving = this.#serving();
		if (!serving) return;
		// It got a group, so its route did not refuse the track.
		if (hooks.latestKey(serving.sub) !== undefined) this.deliver(serving);
		this.#end((copy) => copy.sub.closed.peek());
	}

	/**
	 * A replacement that failed before its copy held a group never ends the track while a copy it
	 * replaced still feeds it: that copy serves again, and the failure is the replacement refusing
	 * the track unless its route is going away. Judged by the copy, whatever this reader's window
	 * took from it, as the Rust front does.
	 */
	#revert(serving: Copy, failed: Error): boolean {
		if (hooks.latestKey(serving.sub) !== undefined) return false;
		// One that ran out under its cap still serves once the revert lifts the cap.
		const incumbent = this.#copies.findLast(
			(copy) =>
				copy.replaced &&
				copy.source !== serving.source &&
				!(copy.done instanceof Error) &&
				copy.sub.closed.peek() === undefined,
		);
		if (!incumbent || !this.route.revert(serving.source, incumbent.source)) return false;
		if (!closing(failed)) {
			// A replacement losing its route judged the route: the replaced copy keeps feeding the
			// read, which asks the replacement again once the table moves, as the Rust front does.
			if (strands(failed, serving.source) && !serving.source.claimLost())
				this.route.strand(serving.source, false);
			else this.route.refuse(failed);
		}
		return true;
	}

	// A claim that lost the path before delivery leaves its refusal standing. The requester
	// resolves the winner anew instead of waiting for another route on this identity.
	#strands(copy: Copy, failed: Error): boolean {
		return !this.route.concluded && strands(failed, copy.source) && (copy.delivered || !copy.source.claimLost());
	}

	/** A terminal verdict survives subsequent changes to the shared route. */
	get failure(): Error | undefined {
		const closed = this.#shell.closed.peek();
		return closed instanceof Error ? closed : undefined;
	}

	/** A buffered group can first deliver after its copy already failed. */
	deliver(copy: Copy): void {
		if (copy.delivered) return;
		copy.delivered = true;
		const closed = copy.sub.closed.peek();
		if (closed instanceof Error) this.#settleLoss(copy, closed);
	}

	/**
	 * Subscribe afresh once the serving `copy` failed while a read of one of its groups may be all
	 * that polls. Whether it did: a copy that made no progress is not asked again, and ending the
	 * track is left to the cursor, which may still hold groups to hand out.
	 */
	again(copy: Copy): boolean {
		const route = this.route;
		if (!copy.source.carried || this.#serving() !== copy || hooks.latestKey(copy.sub) === undefined) return false;
		if (route.fallBack(copy.source)) return true;
		if (!route.progressed(hooks.written(copy.sub))) return false;
		route.resubscribe();
		return true;
	}

	#settleLoss(copy: Copy, failed: Error): void {
		// Use the cursor's verdict, including a settled end or a prior refusal. A local producer's
		// Dropped is terminal even though `retry(Dropped)` returns `Retry.Same`.
		if (this.#serving() === copy && (localDropped(failed, copy.source) || this.lost(copy, failed))) {
			this.#end(() => failed);
		}
	}

	/**
	 * Whether `copy` failing with `failed` after it delivered ends the track while its route still
	 * serves it and is not going away: an unroutable loss no read strands on, or any loss under a
	 * minted identity, whose route could answer a new request with another stream. The cursor, a
	 * group's recovery, and a completion wait all judge by it. Mirrors the Rust front's abort.
	 */
	lost(copy: Copy, failed: Error): boolean {
		const route = this.route;
		if (!copy.delivered || route.source !== copy.source || copy.generation !== route.generation) return false;
		if (route.deferred) return false;
		if (!routeFailed(failed) || closing(failed)) return false;
		if (unroutable(failed)) return route.concluded || !strands(failed, copy.source);
		return !copy.source.carried;
	}

	#fail(error: Error): Recv & { kind: "error" } {
		this.#shell.close(error);
		return { kind: "error", error };
	}

	/** {@link #fail} with a copy's `error` saying its source has no track of the name. */
	#absent(error: Error): Recv & { kind: "error" } {
		this.#shell.absent(error);
		return { kind: "error", error };
	}

	/**
	 * End the logical track cleanly, once its serving copy did and nothing it replaced may still
	 * deliver a group below that end: settle `closed`, keeping each copy only while it holds
	 * something left to read. The other channel's backlog stays readable. The reader follows the
	 * route only for the groups still read, and {@link #unroute} leaves it once it reads and holds
	 * nothing. Whether the track ended.
	 */
	#conclude(): boolean {
		if (this.#closed) return false;
		if (this.#ended) return true;
		// Learned before any copy that knows it goes.
		this.#learnEnd();
		const serving = this.#serving();
		if (serving) this.#boundAtEnd(serving);
		// A group a copy no longer drains, which no read since has asked of the serving route, and
		// any walk an earlier pass queued: asked here, since a caller awaiting only the close may
		// never read, and the end then waits for it as for any copy that may still deliver.
		this.#rescanDrains(this.#delivered);
		if (this.#resumed && this.#window().floor() !== undefined) this.#backfillGaps(this.#delivered);
		if (this.#letGo(this.#delivered) || this.#closed) return false;
		// A copy let go with a group to drain: asked the same way, then judged again, since a
		// backfill a cache answers at once may leave nothing to wait for.
		if (this.#resumed && this.#window().floor() !== undefined) return this.#conclude();
		this.#ended = {
			...(serving && hooks.peekLargest(serving.sub)),
			object: serving && hooks.objectLargest(serving.sub),
			ended: true,
		};
		this.#shell.close();
		this.#letGo(this.#delivered);
		this.wake();
		return true;
	}

	/**
	 * Drop the copies nothing needs any more. A replaced one goes by {@link #retains}. One not yet
	 * replaced stays, even between routes: it is still the newest copy there is, until the track
	 * ended and it holds nothing left to read. Whether a group the reader lacks may still land on
	 * a replaced one, which a clean end waits for.
	 *
	 * So does the copy of the serving route asked furthest from where {@link #asking} starts: it is
	 * the ask {@link #accounts} makes, waiting on that route's answer, and letting it go would only
	 * ask again. Only that one, since every ask starts there: an ask from lower down covers what the
	 * copies asked before it did, so a range moved again and again keeps one.
	 */
	#letGo(delivered: Delivered): boolean {
		// An end a copy declared outlives the copy.
		this.#learnEnd();
		if (this.#closed) return false;
		const last = this.#copies.at(-1);
		const cursor = this.#shell.cursor.peek();
		const asking = this.#asking(delivered);
		let asked: Copy | undefined;
		if (asking !== undefined && last && !last.replaced) {
			for (const copy of this.#copies) {
				if (!copy.replaced || !copyAskedFor(copy, last, asking)) continue;
				if (!asked || (copyEnd(copy) ?? UNBOUNDED) >= (copyEnd(asked) ?? UNBOUNDED)) asked = copy;
			}
		}
		let waits = false;
		this.#copies = this.#copies.filter((copy) => {
			if (!copy.replaced) {
				if (!this.#ended || copy.lease > 0) return true;
				// Cut off past the clean end, which only a read that reaches the cut can tell.
				if (typeof copy.done !== "number" && hooks.cutOff(copy.sub)) return true;
				const start = max(cursor.start, copy.floor ?? 0n);
				if (!hooks.spent(copy.sub, start, undefined, delivered)) return true;
				// An ended copy may still fetch the history its feed never brought.
				if (copy.sub.closed.peek() === null && hooks.owes(copy.sub, start, UNBOUNDED)) return true;
				// A group read from a copy it replaced may still continue from it.
				if (this.#backs(copy, true, grace(Duration.millis(this.#budget())))) return true;
				// What its terminal read judged gone after the last take is reported all the same.
				this.#collectDrops(copy);
			} else {
				const retains = this.#retains(copy, delivered);
				if (retains === "wait") waits = true;
				if (retains || copy === asked) return true;
				// Let go with a group a walk left it to drain, which it gave up by its own verdict:
				// the serving route is asked for it after all, as when the copy's cache loses it.
				if ([...(copy.drains ?? [])].some((key) => !delivered.has(key))) this.#resumed = true;
			}
			this.#drop(copy);
			return false;
		});
		this.#unroute();
		return waits;
	}

	/**
	 * Where {@link #accounts} asks the serving route from: the first key of a bounded window under
	 * the serving copy's resume point that `delivered` lacks and the cursor keeps out, past the
	 * skipped run {@link #skipped} records from the start of each run of them. Records those runs
	 * first, from what every copy held now declares, so an answer is kept before the cache that holds
	 * it forgets it. A reader whose cursor keeps nothing out, or that follows one route, pays
	 * nothing. Mirrors the Rust `Reader::asking`.
	 */
	#asking(delivered: Delivered): bigint | undefined {
		const serving = this.#copies.at(-1);
		const cursor = this.#shell.cursor.peek();
		const window = this.#window();
		const resumed = serving && !serving.replaced ? resumePoint(serving) : undefined;
		if (resumed === undefined || window.end() === undefined || (cursor.start === 0n && cursor.end === undefined)) {
			this.#skipped = new Delivered();
			return undefined;
		}
		const kept = new Delivered();
		let asking: bigint | undefined;
		for (const run of window.runs(window.floor() ?? 0n, resumed)) {
			for (const gap of delivered.gaps(run.start, run.end)) {
				for (const out of this.#keptOut(gap, resumed)) {
					const first = this.skippedIn(out.start, out.end)[0];
					const start = first?.start === out.start ? first.end : out.start;
					if (start > out.start) kept.addRun(out.start, start);
					if (start < out.end) asking ??= start;
				}
			}
		}
		this.#skipped = kept;
		return asking;
	}

	/**
	 * How the reader still needs replaced `copy`: `"wait"` while a group the reader lacks may still
	 * land on it, `"keep"` while it holds one unread or backs a group handed out.
	 */
	#retains(copy: Copy, delivered: Delivered): "wait" | "keep" | undefined {
		// Until the first group read, no cached copy needs to be retained.
		if (!this.#groupsRead) return undefined;
		// An incumbent not yet bounded may still feed a group the new copy never has.
		if (copy.until === undefined && copy.done === undefined) return "wait";
		const end = copyEnd(copy);
		const budget = this.#budget();
		// One whose wire names every start waits for it to, however long that takes.
		const wait = hooks.provenTrack(copy.sub) ? undefined : grace(Duration.millis(budget));
		// A stale cap ends the wait for gaps. Late arrivals can still age one another.
		if (copy.done === undefined && end !== undefined && !this.#isSpent(copy, budget)) {
			const expired = this.#lapsed(copy, budget) || this.#expired(copy, end, budget);
			const cursor = this.#shell.cursor.peek();
			if (!expired) {
				// From where it was asked to start, or else from what it first got. A backfill owes what
				// the reader's window hands out below its floor too.
				const start = copy.backfill ? cursor.start : max(cursor.start, copy.floor ?? 0n);
				const floor = copy.floor !== undefined;
				// A group still to land in the reader's window is waited for, as a gap is, but not one a
				// copy declared skipped: its publisher never produced it, so no route will.
				const lands = (run: { start: bigint; end: bigint }) =>
					runGaps(this.skippedIn(run.start, run.end), run.start, run.end).some((open) =>
						hooks.mayLand(copy.sub, { ...open, floor, grace: wait, delivered }),
					);
				if (this.#window().runs(start, end).some(lands)) return "wait";
				const owes = copy.fills ? this.#fillOwes(copy, start, end, delivered) : undefined;
				if (owes === "wait") return "wait";
				if (owes === "keep") return "keep";
			}
			if (hooks.hasUnreadGroup(copy.sub, cursor.start, end, delivered, expired)) return "keep";
			// The last group under the cap has no successor here, so the serving copy judges it. One the
			// local cap keeps out ends the wait, as above.
			const last = expired ? this.#newestKept(copy, cursor.end) : undefined;
			if (last !== undefined && !this.#superseded(copy, last)) return "keep";
		}
		// Until the serving copy holds a group, a failure of it serves this one again; see #revert.
		// Only after a group still to land is waited for, so a clean end of the serving copy
		// waits for it too.
		const serving = this.#serving();
		if (
			serving &&
			serving.source !== copy.source &&
			hooks.latestKey(serving.sub) === undefined &&
			!(copy.done instanceof Error)
		) {
			return "keep";
		}
		if (copy.lease > 0) return "keep";
		const gracePeriod = wait?.asMillis() ?? Number.POSITIVE_INFINITY;
		const lands = !this.#lapsed(copy, gracePeriod) && (end === undefined || !this.#expired(copy, end, gracePeriod));
		return this.#backs(copy, lands, wait) ? "keep" : undefined;
	}

	/**
	 * How fill `copy` still owes what the reader lacks of `[start, end)` under the serving copy's
	 * resume point, no copy declared skipped, and its own subscription has not accounted for: those
	 * come as fills below where the route's feed starts, which `mayLand` never waits for, so letting
	 * it go would leave them unasked. `"wait"` while some of it no other replaced copy still feeds,
	 * else `"keep"`: a replaced copy that runs out without a group leaves it to this fill. Mirrors
	 * the Rust `Retain::owed`.
	 */
	#fillOwes(copy: Copy, start: bigint, end: bigint, delivered: Delivered): "wait" | "keep" | undefined {
		const serving = this.#copies.at(-1);
		const resumed = serving && !serving.replaced ? resumePoint(serving) : undefined;
		const until = min(end, resumed ?? 0n);
		// Placement is owed even when no group can land on the live feed, which may start above the
		// whole backfill, or be left of a range read or skipped whole. A closed copy places nothing
		// more.
		if (
			copy.backfill &&
			copy.floor !== undefined &&
			resumed !== undefined &&
			copy.sub.closed.peek() === undefined
		) {
			for (const [key, time] of this.#raised()) {
				if (copy.floor <= time && this.#owesStart(key, time, resumed, delivered)) return "wait";
			}
		}
		if (start >= until) return undefined;
		const lacking: Run[] = [];
		for (const run of this.#window().runs(start, until)) {
			for (const gap of delivered.gaps(run.start, run.end)) {
				for (const run of runGaps(this.skippedIn(gap.start, gap.end), gap.start, gap.end)) lacking.push(run);
			}
		}
		if (lacking.length === 0 || hooks.accountsFor(copy.sub, delivered, lacking, false)) return undefined;
		// A closed fill gets nothing more, so it owes nothing; the caller still keeps it while it holds
		// an unread group.
		if (copy.sub.closed.peek() !== undefined) return undefined;
		const cursor = this.#shell.cursor.peek();
		let unfed = lacking;
		for (const other of this.#copies) {
			if (other === copy || !other.replaced || other.fills || !this.#feeds(other) || copyFailed(other)) continue;
			const from = max(start, max(cursor.start, other.floor ?? 0n));
			const to = min(until, copyEnd(other) ?? until);
			if (from >= to) continue;
			const fed = hooks.fedIn(other.sub, from, to);
			unfed = unfed.flatMap((run) => runGaps(fed, run.start, run.end));
		}
		return unfed.length > 0 ? "wait" : "keep";
	}

	/**
	 * Whether `copy` holds a group still read, or may yet get it within `wait` when it `lands`: a
	 * failure of the copy that group is read from continues here.
	 */
	#backs(copy: Copy, lands: boolean, wait: Duration | undefined): boolean {
		for (const recover of this.out) {
			const key = recover.key;
			if (hooks.holdsGroup(copy.sub, key) || hooks.hasReset(copy.sub, key, recover.index)) return true;
			// A group at or past where it was asked to start may land even before its first
			// arrival; without a floor, only what follows its first arrival can.
			const asked = copy.floor !== undefined && (copy.backfill || copy.floor <= key);
			const land = { start: key, end: key + 1n, floor: asked, grace: wait };
			if (lands && hooks.mayLand(copy.sub, land)) return true;
		}
		return false;
	}

	/**
	 * `serving` ended cleanly, so nothing newer supersedes what the copies it replaced still carry
	 * under their caps: the budget for it runs from now. An incumbent not yet bounded is bounded at
	 * that end, so a group it still carries below the end is waited for and nothing past it.
	 */
	#boundAtEnd(serving: Copy): void {
		const declared = this.#declared;
		const until =
			declared !== undefined
				? finalKey(declared) - 1n
				: max(this.#newest ?? -1n, hooks.latestKey(serving.sub) ?? -1n);
		for (const copy of this.#copies) {
			if (!copy.replaced) continue;
			copy.since ??= now();
			if (copy.until !== undefined) continue;
			copy.until = until < 0n ? null : until;
			this.#update(copy);
			this.#bound(copy);
		}
	}

	/**
	 * The reader's widest budget in milliseconds, how far behind any group may fall before it is
	 * skipped, as its own ranges set it: a copy is let go as a whole, so it waits out the widest.
	 * Mirrors the Rust `Mirrored::widest`.
	 */
	#budget(): number {
		return widest(this.#ranges());
	}

	/**
	 * How long each group stays worth delivering, as the reader's own ranges set it, placed where its
	 * copies resolved them: the window places a live join as a time start, whose groups still go
	 * stale past its max. Mirrors the Rust `Reader::budget`.
	 */
	#readerBudget(): Budget {
		const window = this.#window();
		const ranges = new Map(this.#ranges().map((range, index) => [BigInt(index), range] as const));
		return window.budgetOf(ranges);
	}

	/**
	 * The groups the reader's ranges resolve to and the local cap it is judged below, undefined while a
	 * live join waits on a first group.
	 */
	coverage(): Coverage {
		const window = this.#window();
		if (window.pending) return undefined;
		return { runs: window.runs(), cap: this.#shell.cursor.peek().cap };
	}

	/**
	 * Whether group `key`, which `copy` offers, fell behind on the serving copy, once a switch
	 * replaced `copy` and it has no eligible successor under its bound: the reader's next group past
	 * it is then the serving copy's, which `copy` never gets, so nothing there ages it out. One past
	 * it on `copy` is its successor, which `copy`'s own reads judge it by, as one track's would.
	 * Judged below the reader's cap, under its budget for `key`, or `within`
	 * milliseconds when given. A backfill is judged by {@link #lapsed} alone: it fills groups under
	 * the serving copy's resume point, which that copy's groups would judge stale before they land.
	 * Mirrors the Rust `Copy::superseded`.
	 */
	#superseded(copy: Copy, key: bigint, within?: number): boolean {
		if (!copy.replaced || copy.fills) return false;
		if (hooks.hasSuccessor(copy.sub, key, copyEnd(copy) ?? UNBOUNDED)) return false;
		// One the budget never gives up falls behind the track's max age alone.
		return this.#staleOnServing(copy, key, hooks.keeps(copy.sub, key) ? NO_MAX_DELAY : within);
	}

	#staleOnServing(copy: Copy, key: bigint, within?: number): boolean {
		const serving = this.#copies.at(-1);
		if (!serving || serving === copy) return false;
		const stale = hooks.staleAt(serving.sub, key, undefined, this.within);
		return within === undefined ? stale.expired() : (stale.aged?.(within) ?? stale.expired());
	}

	/** Whether the serving copy aged out the last possible group under this cap. */
	#expired(copy: Copy, end: bigint, within: number): boolean {
		return copy.replaced && !copy.fills && end > 0n && this.#staleOnServing(copy, end - 1n, within);
	}

	/**
	 * Whether `within` passed since {@link Copy.since} started `copy`'s budget. Arms a wakeup for
	 * then, so a read waiting on the copy looks again.
	 */
	#lapsed(copy: Copy, within: number): boolean {
		return copy.since !== undefined && this.#passed(copy.since, within);
	}

	// Whether `within` milliseconds passed since `since`, arming a wakeup for when they will have.
	#passed(since: Instant, within: number): boolean {
		// Plain nanoseconds: an unenforced budget is infinite, which no Duration holds.
		const at = since.since(Instant.ZERO).asNanos() + within * 1_000_000;
		if (now().since(Instant.ZERO).asNanos() >= at) return true;
		this.#wakeAt(at);
		return false;
	}

	// Wake parked reads at `at`, unless a wakeup is already armed sooner.
	#wakeAt(at: number): void {
		if (this.#closed || !Number.isFinite(at) || (this.#wall && this.#wall.at <= at)) return;
		this.#wall?.timer.abort();
		const timer = new AbortController();
		this.#wall = { at, timer };
		// A wakeup is never a reason to hold a Node/Bun process open.
		void sleepUntil(Instant.ZERO.saturatingAdd(Duration.nanos(at)), { signal: timer.signal, ref: false }).then(
			() => {
				if (timer.signal.aborted) return;
				this.#wall = undefined;
				this.wake();
			},
			() => {},
		);
	}

	#drop(copy: Copy, abort?: Error): void {
		// Including what it learned since it was replaced, under its bound or not.
		this.route.keepSkips(copy);
		// What the reader knows of the track outlives the copy too.
		const arrived = hooks.firstArrived(copy.sub);
		if (arrived !== undefined) this.#lowest = min(this.#lowest ?? arrived, arrived);
		const floor = this.#delivered.runEnd(0n) ?? 0n;
		for (const run of hooks.arrivedIn(copy.sub, floor, UNBOUNDED)) {
			this.#received ??= new Ledger({ proven: true });
			for (const { start, end } of hooks.outsideSpans(copy.sub, run.start, run.end))
				this.#received.account(start, end, now());
		}
		const whole = hooks.wholeAround(copy.sub, floor);
		if (whole) this.#spanned = { start: floor, end: whole.end };
		copy.unplace?.();
		copy.sub.close(abort);
		copy.source.release();
	}

	/**
	 * The next run of the route's skips within the cursor and the window that `report` has yet to
	 * report, as it reports it. A skip is the content's own, so no copy holds it back, as one may
	 * hold back the serving copy's drops. Folds in only the runs added since the last call, or every
	 * one once the cursor or the window moved. Mirrors the Rust `Reader::poll_skip`.
	 */
	trySkip(
		report: (start: bigint, end: bigint) => (Recv & { kind: "drop" }) | undefined,
	): (Recv & { kind: "drop" }) | undefined {
		this.sync();
		if (this.#closed) return undefined;
		const serving = this.#serving();
		if (serving && !serving.replaced && !serving.fills && !serving.backfill && serving.floor) {
			this.route.keepSkips(serving, serving.floor);
		}
		const { start, end = UNBOUNDED } = this.#shell.cursor.peek();
		const window = this.#window();
		const view = `${start}:${end}:${window
			.runs(start, end)
			.map((run) => `${run.start}-${run.end}`)
			.join(",")}`;
		const skips = this.route.skips;
		const all = this.#skipsView !== view;
		const found = skips.since(this.#skipsSeen, all, start, end);
		// Highest first, so the lowest is popped and a remainder pushed back without moving the rest.
		if (all) {
			this.#skipsQueued = found.reverse();
		} else if (found.length > 0) {
			const queued = this.#skipsQueued.reverse();
			for (const run of found) insertRun(queued, run.start, run.end);
			this.#skipsQueued = queued.reverse();
		}
		this.#skipsSeen = skips.revision;
		this.#skipsView = view;
		for (let run = this.#skipsQueued.pop(); run; run = this.#skipsQueued.pop()) {
			// A run forgotten since is unknown again, not skipped.
			const held = skips.held(run);
			if (!held) continue;
			if (held.end < run.end) this.#skipsQueued.push({ start: held.end, end: run.end });
			const [clipped] = window.runs(held.start, held.end);
			if (!clipped) continue;
			if (clipped.end < held.end) this.#skipsQueued.push({ start: clipped.end, end: held.end });
			const reported = report(clipped.start, clipped.end);
			if (!reported) continue;
			if (reported.end < clipped.end) this.#skipsQueued.push({ start: reported.end, end: clipped.end });
			return reported;
		}
		return undefined;
	}

	trySkipRun(
		cursor: SkipRunCursor,
	): { kind: "skip"; start: bigint; end: bigint } | { kind: "idle" } | { kind: "done" } {
		this.sync();
		this.#learnEnd();
		const { start, end } = this.#shell.cursor.peek();
		const final = this.finalKey();
		const spanEnd = end === undefined ? (final ?? UNBOUNDED) : final === undefined ? end : min(end, final);
		const window = this.#window();
		const placed = start < spanEnd ? window.placed(start, spanEnd) : [];
		const view = `${start}:${spanEnd}:${placed.map((run) => `${run.start}-${run.end}`).join(",")}`;
		const rescan = cursor.frontView !== view;
		if (rescan) {
			cursor.queued = [];
			cursor.frontView = view;
			cursor.copies = new WeakMap();
		}
		const skips = this.route.skips;
		const harvested = skips.since(cursor.routeSeen, rescan, start, spanEnd);
		cursor.routeSeen = skips.revision;
		for (const run of harvested) cursor.queue(run.start, run.end, start, spanEnd, placed);
		let allCopiesClosed = true;
		for (const copy of this.#copies) {
			let seen = cursor.copies.get(copy.sub);
			if (!seen) {
				seen = { revision: 0 };
				cursor.copies.set(copy.sub, seen);
			}
			for (const run of hooks.skipsSince(copy.sub, seen, spanEnd)) {
				cursor.queue(run.start, run.end, start, spanEnd, placed);
			}
			if (copy.sub.closed.peek() === undefined) allCopiesClosed = false;
		}
		const next = cursor.pop();
		if (next) return { kind: "skip", start: next.start, end: next.end };
		const terminal =
			this.#closed ||
			this.#shell.closed.peek() !== undefined ||
			((this.route.concluded || this.route.refusal !== undefined) && allCopiesClosed);
		return terminal ? { kind: "done" } : { kind: "idle" };
	}

	// Match holeEnd(key, false): any copy or the route itself can prove a skip. A
	// replacement can remove a proof even when the new copy has the same revision.
	skipsRemoved(seen: SkipProofs, start: bigint, end: bigint): boolean {
		let removed = seen.revision !== this.route.skips.forgotten;
		seen.revision = this.route.skips.forgotten;
		let copies = seen.copies;
		if (copies?.count !== this.#copies.length || this.#copies.some(({ sub }) => !copies?.seen.has(sub))) {
			copies = { count: this.#copies.length, seen: new WeakMap() };
			seen.copies = copies;
			removed = true;
		}
		for (const { sub } of this.#copies) {
			let child = copies.seen.get(sub);
			if (!child) {
				child = { revision: 0 };
				copies.seen.set(sub, child);
			}
			if (hooks.skipsRemoved(sub, child, start, end)) removed = true;
		}
		return removed;
	}

	skipsSince(seen: SkipsSeenState, below: bigint): Run[] {
		this.sync();
		const out: Run[] = [];
		const skips = this.route.skips;
		const all = seen.revision === 0;
		for (const run of skips.since(seen.revision, all, 0n, below)) insertRun(out, run.start, run.end);
		seen.revision = skips.revision;
		seen.copies ??= new WeakMap();
		for (const copy of this.#copies) {
			const source = hooks.skipSource(copy.sub);
			let child = seen.copies.get(source);
			if (!child) {
				child = { revision: 0 };
				seen.copies.set(source, child);
			}
			for (const run of hooks.skipsSince(copy.sub, child, below)) insertRun(out, run.start, run.end);
		}
		return out;
	}

	#handOut(copy: Copy, group: GroupConsumer): GroupConsumer {
		hooks.settleIfDropping(copy.sub, group.start);
		this.#newest = max(this.#newest ?? 0n, group.start);
		this.#lowest = min(this.#lowest ?? group.start, group.start);
		// Another copy holding the group, now or once it lands there, is where a failure continues
		// it, so it stays while the group is read; see #backs. Recorded even with one copy, since a
		// later route's copy may come to hold it.
		const recover = new Recover(this, group, copy);
		hooks.recoverGroup(group, recover);
		recover.watch(group);
		// Closed with the reader, as a direct reader's close reaches the groups it handed out.
		this.#open.add(group);
		void hooks.groupClosed(group).then(() => this.#open.delete(group));
		return group;
	}

	/** A group handed out ended or moved copies: let go of what nothing needs any more. */
	freed(): void {
		// Once the track ended, no read may come to let go of a copy.
		if (this.#ended) this.#letGo(this.#delivered);
		// A parked read lets go of a replaced copy nothing needs any more.
		this.wake();
	}

	changed(fn: () => void): Dispose {
		let fired = false;
		const disposes: Dispose[] = [];
		const dispose = () => {
			fired = true;
			for (const close of disposes) close();
		};
		const once = () => {
			if (fired) return;
			dispose();
			fn();
		};
		disposes.push(
			this.route.changed.changed(once),
			this.#changed.changed(once),
			this.route.skips.changed.changed(once),
		);
		for (const copy of this.#copies) disposes.push(hooks.groupChanged(copy.sub, once));
		// What a replaced copy holds ages on the serving copy (see #superseded), which a let-go waits on.
		const serving = this.#copies.at(-1);
		// What a dead copy lost ages on every copy that may offer a group above it; see #diedOwingBelow.
		if (serving && copyFailed(serving)) {
			for (const copy of this.#copies) {
				for (const signal of hooks.staleAt(copy.sub, 0n, undefined, this.within).changed)
					disposes.push(signal.changed(once));
			}
			return dispose;
		}
		if (serving && this.#copies.some((copy) => copy !== serving && copy.replaced && !copy.fills)) {
			for (const signal of hooks.staleAt(serving.sub, 0n, undefined, this.within).changed)
				disposes.push(signal.changed(once));
		}
		if (this.#copies.some((copy) => copy.fills)) {
			for (const copy of this.#copies)
				for (const signal of hooks.staleAt(copy.sub, 0n, undefined, this.within).changed)
					disposes.push(signal.changed(once));
		}
		return dispose;
	}

	serves(): void {
		this.#session = true;
		for (const copy of this.#copies) hooks.serves(copy.sub);
	}

	joined(): bigint | undefined {
		const serving = this.#copies.at(-1);
		if (serving) this.#joined = hooks.joined(serving.sub) ?? this.#joined;
		return this.#joined;
	}

	joinAt(joined: bigint): void {
		this.#joined = joined;
		for (const copy of this.#copies) hooks.joinAt(copy.sub, joined);
	}

	newestKept(start: bigint, end: bigint | undefined, delivered: Delivered): bigint | undefined {
		let newest: bigint | undefined;
		for (const copy of this.#copies) {
			const key = hooks.newestKept(copy.sub, start, end, delivered);
			if (key !== undefined && (newest === undefined || key > newest)) newest = key;
		}
		return newest;
	}

	keeps(key: bigint): boolean {
		return this.#copies.some((copy) => hooks.keeps(copy.sub, key));
	}

	// Mark the reader a wire fetch or not, as `hooks.fetches` does, on every copy, rerouted ones too: each judges
	// whether it reads only history its source reached, as the serving copy does in Rust.
	fetches(fetches: boolean): void {
		const joined = this.#fetches !== undefined;
		this.#fetches = { fetches, joined };
		for (const copy of [...this.#copies, ...this.#rerouted]) hooks.fetches(copy.sub, fetches);
	}

	// Mark `copy`, newly read, as the reader is: a copy arriving after a change joined the reader
	// to the demand joins too.
	#markFetch(copy: Copy): void {
		const marked = this.#fetches;
		if (!marked) return;
		hooks.fetches(copy.sub, marked.fetches);
		if (marked.joined) hooks.fetches(copy.sub, marked.fetches);
	}

	wholeGroups(frameOf: (key: bigint) => number | undefined): void {
		this.#whole = frameOf;
		for (const copy of this.#copies) this.#readWhole(copy);
	}

	// Have `copy` read whole groups, except one the reader already handed out, as from a copy it
	// replaced: that group continues through its recovery, and no copy waits on its head.
	#readWhole(copy: Copy): void {
		const whole = this.#whole;
		if (whole) hooks.wholeGroups(copy.sub, (key) => (this.#delivered.has(key) ? undefined : whole(key)));
	}

	forgetPastBudget(delivered: Delivered): DropRun[] {
		return this.forgetPast(delivered, { budget: this.#readerBudget(), ranges: this.#placed() });
	}

	// The reader's window once nothing waits on a copy to place a live join.
	#placed(): Window | undefined {
		const window = this.#window();
		return window.pending ? undefined : window;
	}

	// Take back what a fold counted as handed out in `delivered` before any range held it, which the
	// reader's ranges, as its copies placed them so far, now owe. Each read does so before it judges
	// what the copies hold, since the copies place a range only once a group arrives for it.
	//
	// Each copy takes back what it settled there too. While the anchor was awaited the fold covered
	// these keys, so a group a copy offered or a verdict it reported was discarded here, and a copy
	// that kept them as settled would never offer or report them again: the reader would wait on
	// them until the track ends. Returns whether any key was taken back. Mirrors the Rust
	// `Reader::reopen_folded`.
	#reopenFolded(delivered: Delivered): boolean {
		const reopened = delivered.reopen(this.#window());
		if (reopened.length > 0) this.takeBack(reopened);
		return reopened.length > 0;
	}

	takeBack(runs: readonly Run[]): void {
		if (this.#drops.first) this.#drops = new Queue(subtractRuns([...this.#drops], runs));
		for (const copy of this.#copies) {
			hooks.takeBack(copy.sub, runs);
			// One that ran out holds what it took back.
			if (typeof copy.done === "number") copy.done = undefined;
		}
		this.rescanDrops();
	}

	untell(start: bigint, end: bigint): void {
		if (start < end && this.#drops.first) {
			this.#drops = new Queue(subtractRuns([...this.#drops], [{ start, end }]));
		}
		for (const copy of this.#copies) hooks.untell(copy.sub, start, end);
	}

	// Judged on the newest copy, but never past a group a replaced copy still feeding the reader,
	// or that would under a wider budget, holds unread: as one cursor keeps what it owes, since a
	// late group there may be fresh by its own successor on that copy. A widened budget reads an
	// expired copy again, so only a copy whose channel ran out is passed over, and only a group
	// stale even at the track's max age, which bounds every budget: a lease on the copy never
	// holds back the fold for good. Nor past `keep`, an outer reader's own such group.
	forgetPast(delivered: Delivered, terms: FoldTerms, keep?: bigint): DropRun[] {
		const newest = this.#copies.at(-1);
		if (!newest) return [];
		let kept = keep;
		for (const copy of this.#copies) {
			if (copy === newest || !copy.replaced || copy.done !== undefined) continue;
			const key = hooks.lowestBuffered(copy.sub, delivered, true);
			// A lease may keep an open boundary group with no successor on the old copy. The
			// serving publisher's max age still rules it out, so it must not pin the fold.
			if (
				key !== undefined &&
				(hooks.hasSuccessor(copy.sub, key, copyEnd(copy) ?? UNBOUNDED) ||
					!(hooks.staleAt(newest.sub, key).aged?.(NO_MAX_DELAY) ?? false))
			)
				kept = min(kept ?? key, key);
		}
		return hooks.forgetPastBudget(newest.sub, delivered, terms, kept);
	}

	// The same key is the same group on every copy, so it bounds group `key` whichever copy holds it.
	keyAfter(key: bigint): bigint | undefined {
		let after: bigint | undefined;
		for (const copy of this.#copies) {
			const next = hooks.keyAfter(copy.sub, key);
			if (next !== undefined) after = min(after ?? next, next);
		}
		return after;
	}

	// A copy it replaced refusing leaves the rest to the copy now serving. Mirrors the Rust
	// `resume::Subscriber::refused`.
	refused(): Error | undefined {
		for (const copy of this.#copies) {
			if (copy.replaced) continue;
			const refused = hooks.refused(copy.sub);
			if (refused) return refused;
		}
		return undefined;
	}

	lowestBuffered(delivered: Delivered, fresh?: boolean): bigint | undefined {
		let lowest: bigint | undefined;
		for (const copy of this.#copies) {
			const key = hooks.lowestBuffered(copy.sub, delivered, fresh);
			if (key !== undefined) lowest = min(lowest ?? key, key);
		}
		return lowest;
	}

	latest(): bigint | undefined {
		let latest: bigint | undefined;
		for (const copy of this.#copies) {
			const key = hooks.latestKey(copy.sub);
			if (key !== undefined && (latest === undefined || key > latest)) latest = key;
		}
		return latest;
	}

	#serving(): Copy | undefined {
		const last = this.#copies.at(-1);
		return last?.generation === this.#generation ? last : undefined;
	}

	// The logical track's end, learning it from any copy that declared one.
	#learnEnd(): track.Position | undefined {
		for (const copy of this.#copies) {
			const end = hooks.subscriberEnd(copy.sub);
			if (end) this.#declare(end);
		}
		return this.#declared;
	}

	// Record `end` as the logical track's end, unless a copy declared one first. A mid-group end
	// refines the group boundary it falls just before, as a wire end may.
	#declare(end: track.Position): void {
		if (this.#closed) return;
		const declared = this.#declared;
		if (!declared) {
			this.#declared = end;
			this.wake();
		} else if (declared.frame === 0 && end.frame !== 0 && finalKey(declared) === finalKey(end)) {
			this.#declared = end;
		}
	}

	start(): bigint | "pending" | undefined {
		this.sync();
		const serving = this.#serving();
		return serving && hooks.sourceStart(serving.sub);
	}

	readsSource(): boolean {
		const serving = this.serving();
		return serving !== undefined && hooks.readsSource(serving);
	}

	sourceRangeStart(range: Resolved, reach: bigint): SourceStart {
		const serving = this.serving();
		return serving ? hooks.sourceRangeStart(serving, range, reach) : { kind: "at", floor: range.start };
	}

	rescanDrops(): void {
		// The front also remembers skips learned from copies it no longer serves.
		this.#skipsView = undefined;
		for (const copy of this.#copies) hooks.rescanDrops(copy.sub);
	}

	/** Whether the copy serving now places ranges as its publisher would; see `hooks.placesAsUpstream`. */
	placesAsUpstream(): boolean {
		this.sync();
		const serving = this.#serving();
		return serving !== undefined && hooks.placesAsUpstream(serving.sub);
	}

	/** Whether the copy serving now knows where the live feed is; see `hooks.knowsEdge`. */
	knowsEdge(): boolean {
		this.sync();
		const serving = this.#serving();
		return serving !== undefined && hooks.knowsEdge(serving.sub);
	}

	/** Whether the largest of the copy serving now is the track's own; see `hooks.vouchesEdge`. */
	vouchesEdge(): boolean {
		this.sync();
		const serving = this.#serving();
		return serving !== undefined && hooks.vouchesEdge(serving.sub);
	}

	end(): track.Position | undefined {
		this.sync();
		return this.#learnEnd();
	}

	skippedBelow(key: bigint): bigint {
		this.sync();
		const copies = this.#copies.reduce((longest, copy) => max(longest, hooks.skippedBelow(copy.sub, key)), 0n);
		return max(copies, this.route.skips.skippedBelow(key));
	}

	/** The route's subscriber serving the reader now, if any. */
	serving(): track.Subscriber | undefined {
		this.sync();
		return this.#serving()?.sub;
	}

	/**
	 * Ask the serving copy's fills for `unproven`, kept-out keys a containing front's reader owes, as
	 * that reader asks a plain copy, returning what they gave up, so a key this front's route cannot
	 * fill ends the outer read too. Mirrors the Rust `Resume::ask_unproven`.
	 */
	askUnproven(unproven: Run[]): Run[] {
		const serving = this.#copies.at(-1);
		return serving ? hooks.askUnproven(serving.sub, unproven) : [];
	}

	// What the reader recorded or any copy held now declared skipped: a skip is final for the whole
	// track, so an outer front reading this one as a copy counts it, and asks for the rest as it would
	// of any route.
	skippedIn(start: bigint, end: bigint): Run[] {
		const skipped = new Delivered();
		for (const run of runsIn(this.#skipped, start, end)) skipped.addRun(run.start, run.end);
		for (const copy of this.#copies) {
			for (const run of copySkips(copy, start, end)) skipped.addRun(run.start, run.end);
		}
		for (const run of this.route.skips.skippedIn(start, end)) skipped.addRun(run.start, run.end);
		return runsIn(skipped, start, end);
	}

	/** The runs of `[start, end)` a copy received, held or let go; see `hooks.arrivedIn`. */
	arrivedIn(start: bigint, end: bigint): Run[] {
		const runs = this.#received?.accounted(start, end) ?? [];
		for (const copy of this.#copies)
			for (const run of hooks.arrivedIn(copy.sub, start, end)) insertRun(runs, run.start, run.end);
		return runs;
	}

	/** The lowest group this reader knows the track to have; see {@link #learnFirst}. */
	firstArrived(): bigint | undefined {
		return this.#learnFirst();
	}

	/** Whether the serving route's copy names every start on its wire. */
	proven(): boolean {
		const serving = this.#serving();
		return serving !== undefined && hooks.provenTrack(serving.sub);
	}

	owes(start: bigint, end: bigint): boolean {
		for (const copy of this.#copies) {
			const from = copy.backfill || copy.floor === undefined ? start : max(start, copy.floor);
			const bound = copyEnd(copy);
			const to = bound === undefined ? end : min(end, bound);
			if (from < to && hooks.owes(copy.sub, from, to)) return true;
		}
		return false;
	}

	// A copy this front replaced may still land a group its serving copy never will, so an outer
	// front reading this one as a copy waits on every copy still kept, each past where it starts
	// and under its bound. Mirrors the Rust `Subscriber::may_land`.
	mayLand(land: Land): boolean {
		for (const copy of this.#copies) {
			const start = copy.backfill || copy.floor === undefined ? land.start : max(land.start, copy.floor);
			const bound = copyEnd(copy);
			const end = bound === undefined ? land.end : min(land.end, bound);
			if (start < end && hooks.mayLand(copy.sub, { ...land, start, end })) return true;
		}
		return false;
	}

	// The serving route's copy holds what its publisher skipped or gave up; any other copy held or
	// the route kept, only what was skipped: a replaced copy's drops are that route's own verdict.
	// Mirrors the Rust `Reader::hole_end`.
	holeEnd(key: bigint, dropped: boolean): bigint | undefined {
		const serving = this.#serving();
		let end = serving && hooks.holeEnd(serving.sub, key, dropped);
		for (const copy of this.#copies) {
			if (copy === serving) continue;
			const past = hooks.holeEnd(copy.sub, key, false);
			if (past !== undefined) end = max(end ?? past, past);
		}
		const kept = this.route.skips.holeEnd(key);
		return kept === undefined ? end : max(end ?? kept, kept);
	}

	wholeEnd(key: bigint): bigint | undefined {
		const serving = this.#serving();
		return serving && hooks.wholeEnd(serving.sub, key);
	}

	wholeAround(key: bigint): Run | undefined {
		const serving = this.#serving();
		return serving && hooks.wholeAround(serving.sub, key);
	}

	openAround(key: bigint): Getter<unknown> | undefined {
		const serving = this.#serving();
		return serving && hooks.openAround(serving.sub, key);
	}

	// A failed serving copy's own resolution is no placement while the front may still replace it:
	// the reader's ranges stay as placed, pending until a copy continuing the track places them.
	// Mirrors the Rust reader answering from its window.
	#placesNothing(serving: Copy): boolean {
		return !this.route.concluded && copyFailed(serving);
	}

	// Each copy asks for the reader's ranges in turn, clamped to its floor and replacement.
	starts(from: bigint): (bigint | undefined)[] | undefined {
		this.sync();
		const serving = this.#serving();
		if (!serving) return undefined;
		if (!this.#placesNothing(serving)) return hooks.servingStarts(serving.sub, from);
		return this.#window().starts(from);
	}

	// Where a live join this reader placed at `placed` starts under `budget` milliseconds, on the
	// serving copy, from what its feed vouches for when `vouch`. Mirrors the Rust
	// `Subscriber::join_start` on a reader following route copies.
	joinStart(placed: bigint, budget: number, vouch = false): bigint {
		this.sync();
		const serving = this.#serving();
		return serving ? hooks.joinStart(serving.sub, placed, budget, vouch) : placed;
	}

	// The first group the serving copy holds from `placed` up that `budget` milliseconds leave
	// fresh. Mirrors the Rust `Subscriber::fresh_start` on a reader following route copies.
	freshStart(placed: bigint, budget: number, cap: bigint | undefined): bigint {
		this.sync();
		const serving = this.#serving();
		return serving ? hooks.freshStart(serving.sub, placed, budget, cap) : placed;
	}

	// The reader's ranges as its window resolved them, whichever copy serves.
	resolved(): (Resolved | undefined)[] {
		this.sync();
		return this.#window().resolved();
	}

	// The reader's own window, which spans every copy: the serving one starts at the switch's
	// boundary, so it leaves out what a replaced copy still delivers below it. Mirrors the Rust
	// `Resume::runs`.
	runs(start: bigint, end: bigint): Run[] {
		this.sync();
		return this.#window().runs(start, end);
	}

	// The reader's own window, synced, as `runs` reads it. Mirrors the Rust `Resume::with_window`.
	window(): Window {
		this.sync();
		return this.#window();
	}

	// The reader's ranges covering group `key`, by index, each stale past its own budget: the window
	// places a live join as a time start, whose groups still go stale past its max. Mirrors the Rust
	// `Reader::covering`.
	covering(key: bigint): [bigint, number][] {
		this.sync();
		const ranges = this.#ranges();
		return this.#window().covering(key, (index) => ranges[Number(index)]);
	}

	// The serving copy's runs leave out the keys below a time start it still waits to place, so its
	// barrier holds a gap the group containing that start may lie below.
	gapHeld(at: bigint, end: bigint): boolean {
		this.sync();
		const serving = this.#serving();
		return serving !== undefined && hooks.gapHeld(serving.sub, at, end);
	}

	servingEnd(): bigint | undefined {
		this.sync();
		const serving = this.#serving();
		return serving && hooks.servingEnd(serving.sub);
	}

	/** The first group the logical track's declared end excludes whole, undefined while it is open ended. */
	finalKey(): bigint | undefined {
		this.sync();
		const end = this.#learnEnd();
		return end && finalKey(end);
	}

	async finished(): Promise<track.Position> {
		for (;;) {
			this.sync();
			const end = this.#learnEnd();
			if (end) return end;
			if (this.#settleServing() === "reverted") continue;
			const closed = this.#shell.closed.peek();
			if (closed instanceof Error) throw closed;
			if (closed !== undefined) throw new Error("track closed before its end was known");
			await this.#moved();
		}
	}

	async answered(): Promise<track.Position | undefined> {
		for (;;) {
			this.sync();
			if (this.#ended) return this.#ended.largest;
			if (this.#settleServing() === "reverted") continue;
			const serving = this.#serving();
			// A failed copy answers nothing while another may replace it.
			if (serving && !(serving.sub.closed.peek() instanceof Error) && hooks.knowsEdge(serving.sub))
				return hooks.peekLargest(serving.sub).largest;
			const closed = this.#shell.closed.peek();
			if (closed instanceof Error) throw closed;
			if (closed !== undefined) throw new Error("track closed before it was answered");
			await this.#moved();
		}
	}

	// Throw what the serving copy failed with once no front replaces it, or what left none serving.
	// "reverted" once an earlier copy serves in its place, and "open" otherwise.
	#settleServing(): "reverted" | "open" {
		const serving = this.#serving();
		const failed = serving?.sub.closed.peek();
		// A copy that failed is only the end of the track if no front replaces it, and a
		// refused replacement leaves the refusal as the answer.
		if (serving && failed instanceof Error) {
			if (this.route.fallBack(serving.source) || this.#revert(serving, failed)) return "reverted";
			if (!sourceFailed(failed, serving.source)) throw failed;
			if (this.route.refusal) throw this.route.refusal;
			if (this.route.concluded || this.lost(serving, failed)) throw failed;
			// An unread group can still turn a carried copy's failure into a resubscription.
			if (
				!serving.delivered &&
				this.route.source === serving.source &&
				!closing(failed) &&
				!this.#strands(serving, failed)
			) {
				if (unroutable(failed) || !serving.source.carried || hooks.peekGroup(serving.sub, false) === undefined)
					throw failed;
			}
		}
		if (!serving && this.route.concluded) throw dropped();
		return "open";
	}

	// Resolves once a copy or the route changed.
	#moved(): Promise<void> {
		return new Promise<void>((resolve) => {
			const dispose = this.changed(() => {
				dispose();
				resolve();
			});
		});
	}

	watchError(fn: (error: Error) => void): Dispose {
		let stop: Dispose = () => {};
		const check = () => {
			stop();
			stop = () => {};
			this.sync();
			const copy = this.#serving();
			if (copy) stop = hooks.watchSubscriberError(copy.sub, fn);
			const changed = this.route.changed.changed(check);
			const previous = stop;
			stop = () => {
				previous();
				changed();
			};
		};
		check();
		return () => stop();
	}

	bufferedLargest(): track.Position | undefined {
		this.sync();
		const serving = this.#serving();
		return serving && hooks.bufferedLargest(serving.sub);
	}

	/**
	 * The group a {@link tryGroup} with nothing to drop would hand out next, without taking it: the
	 * first any copy offers. A front reading this one as its copy picks across copies by it.
	 */
	peek(ordered: boolean, delivered: Delivered): bigint | undefined {
		this.#delivered = delivered;
		this.sync();
		if (this.#closed) return undefined;
		// As the take does, so a late group on a copy that ran out is offered here too. A serving
		// copy it reopens owes a backfill, which the next take asks.
		this.#reopen();
		if (!ordered && this.#shell.reoffer(this.within.budget)) this.#resumed = true;
		this.#reopenFolded(delivered);
		return this.#first(ordered, delivered).key;
	}

	// Of the copies holding the lowest group, servable if any can serve it, so which copy holds a
	// group never decides whether it can be served.
	lowestHeld(from: bigint, below: bigint, servable: boolean): Held | undefined {
		let lowest: Held | undefined;
		for (const copy of this.#copies) {
			const held = hooks.lowestHeld(copy.sub, from, lowest ? lowest.key + 1n : below, servable);
			if (!held) continue;
			if (held.key === lowest?.key) lowest.servable ||= held.servable;
			else lowest = held;
		}
		return lowest;
	}

	objectLargest(): track.Position | undefined {
		this.sync();
		const serving = this.#serving();
		return serving ? hooks.objectLargest(serving.sub) : this.#ended?.object;
	}

	written(): track.Position | undefined {
		this.sync();
		const serving = this.#serving();
		return serving && hooks.written(serving.sub);
	}

	largestFinished(position: track.Position): boolean {
		this.sync();
		const serving = this.#serving();
		return serving !== undefined && hooks.largestFinished(serving.sub, position);
	}

	peekLargest(): ReturnType<typeof hooks.peekLargest> {
		this.sync();
		const serving = this.#serving();
		return serving ? hooks.peekLargest(serving.sub) : (this.#ended ?? { ended: false });
	}

	async largest(seen: track.Position | undefined): Promise<track.Position | undefined> {
		for (;;) {
			this.sync();
			const serving = this.#serving();
			const view = serving ? hooks.peekLargest(serving.sub) : this.#ended;
			const largest = view?.largest;
			const { start, end } = this.#shell.cursor.peek();
			// A replacement copy can start below what an earlier one reported.
			if (
				largest &&
				largest.group >= start &&
				(end === undefined || largest.group < end) &&
				(!seen || largest.group > seen.group || (largest.group === seen.group && largest.frame > seen.frame))
			)
				return largest;
			// A copy failing is its route failing: the logical track's stream ends only with the
			// route, or once the serving copy reaches its end cleanly.
			if (this.#shell.closed.peek() !== undefined) return undefined;
			if (view?.ended && !(serving?.sub.closed.peek() instanceof Error)) return undefined;
			if ((this.route.concluded || this.route.refusal) && (!serving || view?.ended)) return undefined;
			await new Promise<void>((resolve) => {
				const disposes: Dispose[] = [];
				const wake = () => {
					for (const dispose of disposes) dispose();
					resolve();
				};
				disposes.push(this.changed(wake), this.#shell.closed.changed(wake), this.#shell.cursor.changed(wake));
				if (serving) disposes.push(hooks.largestChanged(serving.sub, wake));
			});
		}
	}

	ask(ask: Ask): void {
		this.sync();
		const serving = this.#serving();
		if (serving) hooks.askSubscriber(serving.sub, ask);
	}

	// A request outlives the copy it asked: once that copy closes while the logical track is open,
	// it asks the copy the route serves next, so only the logical track closing rejects it.
	// Mirrors the Rust `Failover`.
	async refresh(signal?: AbortSignal): Promise<void> {
		// How the copy last asked closed: the track's end once no route serves another.
		let failed: unknown;
		for (let asked: number | undefined; ; ) {
			this.sync();
			const closed = this.#shell.closed.peek();
			if (closed !== undefined) throw closed ?? closedBeforeSent(this.route.name);
			signal?.throwIfAborted();
			const generation = this.route.generation;
			if (generation !== asked) {
				asked = generation;
				const serving = this.#serving();
				if (serving) {
					try {
						return await this.#request(serving, signal);
					} catch (err) {
						if (signal?.aborted) throw err;
						failed = err;
						continue;
					}
				}
				// Nothing served when it was called: the next copy's join asks.
				if (failed === undefined) return;
			} else if (this.route.concluded || this.route.refusal) {
				throw failed;
			}
			await new Promise<void>((resolve) => {
				const disposes: Dispose[] = [];
				const wake = () => {
					for (const dispose of disposes) dispose();
					signal?.removeEventListener("abort", wake);
					resolve();
				};
				disposes.push(this.route.changed.changed(wake), this.#shell.closed.changed(wake));
				signal?.addEventListener("abort", wake, { once: true });
			});
		}
	}

	// Ask `serving` for a refresh, withdrawing it once the logical track closes.
	async #request(serving: Copy, signal?: AbortSignal): Promise<void> {
		const asked = new AbortController();
		const abort = () => asked.abort(signal?.reason);
		signal?.addEventListener("abort", abort, { once: true });
		let dispose: Dispose | undefined;
		const ended = new Promise<never>((_, reject) => {
			dispose = this.#shell.closed.changed((closed) => {
				if (closed === undefined) return;
				reject(closed ?? closedBeforeSent(this.route.name));
				asked.abort();
			});
		});
		try {
			return await Promise.race([serving.sub.refresh({ signal: asked.signal }), ended]);
		} finally {
			signal?.removeEventListener("abort", abort);
			dispose?.();
		}
	}

	fork(options?: track.Subscription): track.Subscriber {
		this.sync();
		const newest = this.#copies.at(-1);
		return hooks.resumeSubscriber(
			this.route.name,
			options,
			(shell) => new Reader(this.route, shell, this.#record, newest),
		);
	}

	close(abort?: Error): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#wall?.timer.abort();
		this.#wall = undefined;
		for (const dispose of this.#dispose) dispose();
		this.#dispose = [];
		// A recovery in flight settles with the group rather than adopting a replacement.
		for (const group of this.#open) hooks.releaseGroupReader(group, abort);
		this.#open.clear();
		for (const copy of [...this.#copies, ...this.#rerouted]) this.#drop(copy, abort);
		this.#copies = [];
		this.#rerouted = [];
		this.route.leave(this);
		// A read still waiting on the reader looks again and finds it closed.
		this.wake();
	}
}

/** A fetch of a group's rest from one route generation. */
interface Fetch {
	generation: number;
	/** Set once the fetch settles. */
	outcome?: { group: GroupConsumer } | { error: Error };
	/** Fires once it settles. */
	settled: Signal<boolean>;
	/** Abandon it, closing a group it returns, unless the caller kept that group. */
	cancel(): void;
}

function startFetch(
	fetchGroup: NonNullable<BroadcastWire["fetchGroup"]>,
	name: string,
	key: bigint,
	generation: number,
	signal: AbortSignal,
	options: FetchOptions,
	refused: (error: Error) => void,
): Fetch {
	// Its own controller, so a fetch a later route supersedes stops without ending the recovery.
	const controller = new AbortController();
	const onAbort = () => controller.abort(signal.reason);
	signal.addEventListener("abort", onAbort, { once: true });
	const fetch: Fetch = {
		generation,
		settled: new Signal(false),
		cancel: () => {
			signal.removeEventListener("abort", onAbort);
			controller.abort();
			if (fetch.outcome && "group" in fetch.outcome) fetch.outcome.group.close();
		},
	};
	const refuse = (error: Error) => {
		fetch.outcome = { error };
		refused(error);
	};
	fetchGroup(name, key, { ...options, signal: controller.signal })
		.then(
			(group) => {
				// A copy that already failed continues nothing: that is the route failing again.
				const failed = group.closed.peek();
				if (failed instanceof Error && !deliveryLoss(failed)) {
					group.close();
					refuse(failed);
					return;
				}
				fetch.outcome = { group };
				// Abandoned while it was out: nobody reads it.
				if (controller.signal.aborted) group.close();
			},
			(err: unknown) => refuse(err instanceof Error ? err : new Error(String(err))),
		)
		.finally(() => {
			signal.removeEventListener("abort", onAbort);
			fetch.settled.set(true);
		});
	return fetch;
}

/** Wait for `change`, or throw once `signal` aborts, leaving no listener behind either way. */
async function until(change: PromiseLike<unknown>, signal?: AbortSignal): Promise<void> {
	signal?.throwIfAborted();
	if (!signal) {
		await race([change]);
		return;
	}
	let onAbort = () => {};
	const abort = new Promise<void>((resolve) => {
		onAbort = resolve;
		signal.addEventListener("abort", onAbort, { once: true });
	});
	try {
		await race([change, abort]);
	} finally {
		signal.removeEventListener("abort", onAbort);
	}
	signal.throwIfAborted();
}

function closedBeforeSent(name: string): Error {
	return new StreamError(StreamCode.Cancel, { message: `track ${name} closed before the refresh was sent` });
}

/** Why a group a copy closed short ends there: no route holds more of it. */
function standing(): Error {
	return new StreamError(StreamCode.NotFound, { message: "no route holds more of the group" });
}

function dropped(): Error {
	return new StreamError(StreamCode.Unroutable, { message: "no route serves the track" });
}

/** Carries a group across route changes; see the module docs. */
class Recover implements GroupRecover {
	#reader: Reader;
	readonly key: bigint;
	/** The copy being read, whose subscription this group keeps alive while it is read. */
	#copy?: Copy;
	/** The generation acquired by this read. A switch-back can update `copy.generation` in place. */
	#generation: number;
	/** The failed generation whose group this older cache is continuing. */
	#failedGeneration?: number;
	/**
	 * The budget of the fill that delivers the copy being read, false for its route's live feed; see
	 * `hooks.groupFilled`. Its too-old verdict stands for a reader no wider, so for every reader once
	 * it asked under none. It says nothing of another copy's: not the next route's, nor the live
	 * feed's own on the same route. Mirrors the Rust `Recover::filled`.
	 */
	get #filled(): number | false {
		return hooks.groupFilled(this.#group) ?? (this.#fetched && Number.POSITIVE_INFINITY);
	}
	/** The group handed out, which reads each copy it moves to. */
	readonly #group: GroupConsumer;
	/** The reader's own fetch delivers the copy being read, for one no track took. */
	#fetched = false;
	#attempts = new Attempts();
	/**
	 * The route's {@link Route.news} when it was last asked: a refusal that may pass asks the same
	 * route again once there is news since. Mirrors the Rust `Recover::news`.
	 */
	#news: number;

	/**
	 * Puts the group on the reader's list of those still read, so the other copies that hold it,
	 * or may yet get it, stay for a failure to continue from.
	 */
	constructor(reader: Reader, group: GroupConsumer, copy: Copy) {
		this.#reader = reader;
		this.#group = group;
		this.key = group.start;
		this.#copy = copy;
		this.#generation = copy.generation;
		this.#news = reader.route.asked;
		copy.lease++;
		reader.out.add(this);
	}

	/**
	 * Release the copy once the group ends. Called only after the group carries this recovery:
	 * reading `closed` before then would settle it on a failure recovery could still continue.
	 */
	watch(group: GroupConsumer): void {
		void hooks.groupClosed(group).then(() => this.close());
	}

	close(): void {
		this.#release(this.#reader.out.delete(this));
	}

	// Release the copy being read. `wake` says a parked read may let go of a copy anyway.
	#release(wake = false): void {
		const copy = this.#copy;
		this.#copy = undefined;
		const freed = copy !== undefined && --copy.lease === 0;
		if (wake || freed) this.#reader.freed();
	}

	/** The frame the group reads next. */
	get index(): number {
		return hooks.groupIndex(this.#group);
	}

	get changed(): Getter<unknown> {
		return this.#reader.route.changed;
	}

	/** Mirrors the Rust `Recover::shown_past`. */
	shownPast(at: number, index: number): number | undefined {
		return this.#reader.shownPast(this.key, at, index);
	}

	servesCopy(): boolean {
		const route = this.#reader.route;
		return (
			!!this.#copy &&
			!copyFailed(this.#copy) &&
			!route.refusal &&
			(route.generation === this.#generation || route.concluded)
		);
	}

	wants(cause: RecoverCause): boolean {
		const copy = this.#copy;
		if (!copy) return false;
		const route = this.#reader.route;
		if (cause.kind === "failed" && this.#undelivered(cause.error, copy)) return true;
		// A refusal is terminal: no route continues a short close, which stands.
		if (cause.kind === "closed" && route.refusal) return false;
		// A stall or a short close on a copy whose route failed, or a short close while the front
		// stages the copy to replace it, looks to the route replacing it. Mirrors the Rust
		// `Recover::wants`.
		if (cause.kind === "stalled" && copyFailed(copy)) return true;
		if (cause.kind === "closed" && (routeLost(copy) || (route.replacing && !copyFinished(copy)))) return true;
		if (route.concluded) return true;
		if (route.generation !== this.#generation) {
			// A route that returned serves the copy being read again, which a stalled group reuses.
			// A group that closed short (e.g. bare FIN at a Position End cap) will not resume on
			// the same subscription, so recover by fetching the remaining frames.
			if (cause.kind === "closed" || this.#reader.copy(route.generation) !== copy) {
				return true;
			}
			this.#generation = route.generation;
		}
		return false;
	}

	/**
	 * Whether `copy` failed delivering the group rather than judging it, so its own route may be
	 * asked again. Any other failure would repeat on every copy from that route, so only another
	 * route is asked, which bounds a hostile route to one bad answer per route change.
	 */
	#undelivered(failed: Error, copy: Copy): boolean {
		return (
			deliveryLoss(failed) ||
			sourceFailed(failed, copy.source) ||
			copyFailed(copy) ||
			this.#outlasts(failed, copy)
		);
	}

	/** Whether `failed` judged the copy being read, `copy`'s, too old under less than this reader's budget. */
	#outlasts(failed: Error, copy: Copy): boolean {
		const filled = this.#filled;
		if (filled === false) return this.#excusesOld(failed, copy);
		if (!(failed instanceof StreamError) || failed.code !== StreamCode.Old) return false;
		return filled !== Number.POSITIVE_INFINITY && this.#outgrows(filled);
	}

	/** Whether an OLD verdict of `copy`'s live feed is too narrow for this reader. Drops carry their
	 * own max age, while resets have no carried budget and use the copy's narrowest judging instead. */
	#excusesOld(err: Error, copy: Copy): boolean {
		if (!(err instanceof StreamError) || err.code !== StreamCode.Old) return false;
		const maxAge = hooks.staleDrop(copy.sub, this.key);
		return maxAge === undefined ? this.#outgrowsJudging(copy) : this.#outgrows(maxAge);
	}

	/**
	 * Whether the reader is wider than the narrowest budget `copy`'s upstream asked, which a group
	 * it reset or dropped as too old may have been judged under: that verdict settles a reader only as a stale
	 * drop does (see {@link settles}), and the route still delivers the group to a request under the
	 * reader's own terms: caching never breaks stream correctness. Mirrors the Rust
	 * `Recover::outgrows_judging`.
	 */
	#outgrowsJudging(copy: Copy): boolean {
		const judged = hooks.judgedUnder(copy.sub);
		if (judged === undefined) return false;
		return this.#outgrows(judged);
	}

	#outgrows(judged: number): boolean {
		const run = { start: this.key, end: this.key + 1n, ...staleHole(judged) };
		return !settles(run, this.#reader.within.budget(), this.#reader.coverage());
	}

	/**
	 * Whether the table moved since `serving`'s route was last asked while it still wins, and that
	 * copy still serves: a failed one waits for the copy replacing it. A claim whose identity lost
	 * the path has no news. Mirrors the Rust `Recover::renewed`.
	 */
	#renewed(serving: Copy): boolean {
		return this.#news !== this.#reader.route.news.peek() && !copyFailed(serving) && !serving.source.claimLost();
	}

	/**
	 * Whether `serving` may answer now what it refused with `err`: its route has news, or only the
	 * request's stream failed. Past the route's request limit, such a refusal is its verdict
	 * instead. Mirrors the Rust `Recover::again`.
	 */
	#again(serving: Copy, err: Error): boolean {
		return (
			(streamFailed(err) && !routeLost(serving)) || (sourceFailed(err, serving.source) && this.#renewed(serving))
		);
	}

	async replace(index: number, cause: RecoverCause, signal: AbortSignal): Promise<Replacement> {
		let fetch: Fetch | undefined;
		let kept: GroupConsumer | undefined;
		try {
			const replacement = await this.#replace({ index, cause, signal }, (next) => {
				fetch?.cancel();
				fetch = next;
			});
			kept = replacement.group;
			return replacement;
		} finally {
			// A fetch nothing continues from is abandoned, along with whatever it returns.
			if (fetch?.outcome === undefined || !("group" in fetch.outcome) || fetch.outcome.group !== kept)
				fetch?.cancel();
		}
	}

	async #replace(
		{ index, cause, signal }: { index: number; cause: RecoverCause; signal: AbortSignal },
		started: (fetch: Fetch) => void,
	): Promise<Replacement> {
		const reader = this.#reader;
		const route = reader.route;
		const failed = cause.kind === "failed" ? cause.error : undefined;
		const closed = cause.kind === "closed";
		// The copy being read delivers no more of the group.
		const settled = cause.kind !== "stalled";
		let fetch: Fetch | undefined;
		for (;;) {
			signal.throwIfAborted();
			// The serving subscription may still deliver a group its route refused to fetch.
			let landing: PromiseLike<unknown> | undefined;
			let unwatch: Dispose | undefined;
			// Subscribe the reader to a new route from its newest group, which is this one or
			// later, so that route's subscription may deliver the rest of it.
			reader.sync();
			const current = this.#copy;
			if (!current) throw new Error("group closed");
			// The front refused the route that would continue it: nothing will.
			if (settled && route.refusal) throw route.refusal;
			const generation = route.generation;
			// It serves on once withdrawn, until another route does.
			const finished = !route.concluded && generation === this.#generation && copyFinished(current);
			const serving = route.source || finished ? reader.copy(generation) : undefined;
			const waits: Getter<unknown>[] = [route.changed];
			// Its subscription may yet finish the track, or fail.
			if (settled && current.sub.closed.peek() === undefined) waits.push(current.sub.closed);
			// A failed group continues from any copy still holding it, newest first: its name fixes
			// its content. A stall only moves to the serving copy, so two stalled copies never trade
			// the group back and forth.
			if (failed) {
				const held = reader.holding(this.key, current)[0];
				const cached = held && hooks.cachedGroup(held.sub, this.key, index);
				if (cached) return this.#replacement(cached, held);
			}
			// A copy reset short still delivers the frames that arrived before it, as over one session.
			// It holds the very next one whole, so every such move makes progress: no two trade the
			// group back and forth. Once read, the group fails as that copy did.
			const reset = reader.reset(this.key, index, current);
			if (reset) return this.#replacement(reset.group, reset.copy);
			if (failed) {
				// A verdict would repeat from the route that gave it.
				if (generation === this.#generation && !this.#undelivered(failed, current)) throw failed;
			}
			// The copy's route failed it for good, which ends the track: no route continues the group.
			const terminal = reader.failure;
			if (terminal) throw terminal;
			const lost = current.sub.closed.peek();
			if (lost instanceof Error && (localDropped(lost, current.source) || reader.lost(current, lost))) throw lost;
			// An unroutable copy waits for another route, or for news of its own.
			const withdrawn = failed !== undefined && generation === this.#generation && unroutable(failed);
			// A read of the group's frames may be all that polls: once the serving subscription fails
			// unroutable too, which may land after the group's reset, strand the route here, so a
			// table that already moved asks it again, as the track's read would.
			if (withdrawn && !route.concluded && route.source === current.source) {
				const closed = current.sub.closed.peek();
				if (closed instanceof Error && unroutable(closed)) route.strand(current.source, true);
			}
			// Nor does a read that is all that polls leave a route that failed otherwise unasked.
			if (serving === current && failed && lost instanceof Error && sourceFailed(lost, current.source)) {
				if (!unroutable(lost) && !closing(lost) && !route.concluded) {
					if (reader.again(current)) continue;
					// Nor does it wait for good once its route refused the rest of the group too.
					const answer = fetch?.generation === generation ? fetch.outcome : undefined;
					if (answer && "error" in answer) throw lost;
				}
			}
			if (!serving) {
				// Nothing replaced a copy that closed the group, as when its track parks, so its
				// close stands, unless its route failed: then it waits for a route as a failed
				// copy does, unless none will come.
				if (closed && (!routeLost(current) || route.concluded)) throw standing();
				// Nothing serves: a failed copy waits for a route, unless none will come.
				if (failed && route.concluded) throw failed;
			} else if (
				closed &&
				(generation === this.#generation || (generation === this.#failedGeneration && copyFailed(serving)))
			) {
				// A reset can precede the subscription failure. Judge it at FIN, and again
				// if the subscription fails while this read waits for a continuation.
				// It serves on with no front to replace it, so its close stands, unless its route
				// failed or the front stages the copy to replace it: then that one may hold more.
				// One that finished the track holds as much as any will.
				if ((!routeLost(current) && !route.replacing) || route.concluded || finished) throw standing();
			} else if (generation !== this.#generation || failed) {
				// The serving route gave the group up, which ends it with that route's error however
				// a fetch of the rest would answer. A copy that failed dropped its open groups with
				// it, and a group the route failed is no verdict either.
				const recovering = serving === current && failed !== undefined && deliveryLoss(failed);
				const given = hooks.givenUp(serving.sub, this.key, recovering);
				if (
					given.error &&
					!deliveryLoss(given.error) &&
					!sourceFailed(given.error, serving.source) &&
					!copyFailed(serving)
				) {
					if (!this.#excusesOld(given.error, serving)) throw given.error;
				}
				waits.push(...given.changed);
				// A newer copy's track caches it: continue from there. On switch-back to the same
				// copy (whose group closed short under a Position End cap), skip its cached copy
				// and fetch the remaining frames from `index`.
				if (!failed && generation !== this.#generation && serving !== current) {
					const cached = hooks.cachedGroup(serving.sub, this.key, index);
					if (cached) return this.#replacement(cached, serving);
				}
				// Finished history may still continue the group above, and so may a fetch already
				// answered below. Otherwise a terminal track verdict ends this wait even while a
				// fetch is still unanswered, and asks for nothing more.
				const closed = serving.sub.closed.peek();
				const verdict = closed instanceof Error && !sourceFailed(closed, serving.source) ? closed : undefined;
				waits.push(serving.sub.closed);
				// Otherwise ask for it, if the route's version can fetch. The subscription may still
				// deliver it first. Without FETCH only a copy continues a failed or closed group, and
				// none holds it, so it ends as the copy left it.
				const fetchGroup = route.view(serving.source).fetchGroup;
				if (!fetchGroup && settled) throw verdict ?? failed ?? standing();
				// A fetch from an earlier route answers for that route, not this one.
				let asked = fetch?.generation === generation ? fetch : undefined;
				const refusal = asked?.outcome && "error" in asked.outcome ? asked.outcome.error : undefined;
				const ask = refusal
					? !this.#attempts.spent(generation) && this.#again(serving, refusal)
					: !asked && (!withdrawn || this.#renewed(serving));
				if (fetchGroup && !verdict && ask) {
					this.#attempts.take(generation, failed ?? standing());
					// Before the request goes out, so news that comes while it is in flight counts.
					this.#news = route.news.peek();
					asked = startFetch(
						fetchGroup,
						route.name,
						this.key,
						generation,
						signal,
						{ ...reader.recovery(index), recovering },
						(error) => this.#attempts.refused(generation, error),
					);
					fetch = asked;
					started(asked);
				}
				const outcome = asked?.outcome;
				if (!asked || outcome) waits.push(route.news);
				// An answer carries its own expiry; the verdict and the budget only end the wait.
				if (outcome && "group" in outcome) return this.#replacement(outcome.group, serving, true);
				if (verdict) throw verdict;
				// Judged below the reader's cap, as a moved group is: the serving copy's subscription
				// starts at the boundary, past groups in the window that supersede this one.
				const stale = hooks.staleAt(serving.sub, this.key, undefined, reader.within);
				if (stale.expired()) throw new StreamError(StreamCode.Old, { message: "group is past the budget" });
				waits.push(...stale.changed, ...(asked && !asked.outcome ? [asked.settled] : []));
				// A withdrawn route refuses every fetch, so a group that closed ends as it closed, and
				// one that failed does once the track ended, unless it is still in flight.
				if (outcome && serving.source.withdrawn && (cause.kind === "closed" || (failed && reader.ended))) {
					const land = { start: this.key, end: this.key + 1n, floor: true, grace: Duration.ZERO };
					// Its session going is no refusal.
					if (!unroutable(outcome.error)) {
						if (route.fallBack(serving.source)) continue;
					} else if (this.key < (serving.floor ?? 0n) || !hooks.mayLand(serving.sub, land)) {
						throw failed ?? standing();
					}
				}
				// Refusing the rest of a track it finished, it leaves none to wait for.
				if (outcome && failed && finished && !withdrawn && !closing(outcome.error)) throw failed;
				// That route failing too waits for the next one or for news, up to its request limit.
				// Any other refusal is a verdict only for a copy that delivers no more, once the
				// serving subscription will not deliver the group either.
				if (
					outcome &&
					settled &&
					!copyFailed(serving) &&
					(!sourceFailed(outcome.error, serving.source) || this.#again(serving, outcome.error))
				) {
					const subscription = serving.sub.subscription.peek();
					const maxDelay = Duration.millis(widest(subscription?.ranges ?? []));
					const land = { start: this.key, end: this.key + 1n, floor: true, grace: grace(maxDelay) };
					if (generation === this.#generation || !hooks.mayLand(serving.sub, land)) throw outcome.error;
					landing = new Promise<void>((resolve) => {
						unwatch = hooks.groupChanged(serving.sub, resolve);
					});
				}
			}
			try {
				const changed = Signal.race(...waits);
				await until(landing === undefined ? changed : race([changed, landing]), signal);
			} finally {
				unwatch?.();
			}
		}
	}

	#replacement(group: GroupConsumer, copy: Copy, fetched = false): Replacement {
		// Capture the route generation at selection time: `Reader.sync` may rewrite
		// `copy.generation` in place on a switch-back before `adopt` runs.
		const generation = copy.generation;
		const selected = this.#reader.route.generation;
		return {
			superseded: () => this.#reader.route.generation !== selected,
			group,
			expiry: hooks.staleAt(copy.sub, this.key, undefined, this.#reader.within),
			adopt: () => {
				// A later switch must keep this copy subscribed while the recovered group still
				// reads it, just like a group handed out from that copy directly. Leased first, so
				// letting go of the copies it leaves never drops it.
				copy.lease++;
				// A group its subscription holds is its route delivering, which a later failure of it
				// judges as one mid-serve.
				if (!fetched) {
					this.#reader.deliver(copy);
					this.#news = this.#reader.route.asked;
				}
				this.#release();
				this.#copy = copy;
				// Only a failure moves the read backwards onto a replaced copy's cache.
				this.#failedGeneration = generation < this.#generation ? this.#generation : undefined;
				this.#generation = generation;
				this.#fetched = fetched;
			},
			discard: () => group.close(),
		};
	}
}

/**
 * A fetched group judged by the publisher's max age alone against a reader's copy of its track on
 * the route it came from, as the Rust relay judges a fetch landed in that copy's cache. It opens
 * no subscription, so a fetch-only relay never pulls the track: with no copy, nothing newer is
 * known here, and the group is never stale.
 */
class FetchExpiry implements Expiry {
	readonly changed: readonly Getter<unknown>[];
	#find: () => Copy | undefined;
	#key: bigint;
	// The copy judging the group. One that closed still judges by what it held, until another opens.
	#judging?: { sub: track.Subscriber; expiry: Expiry; unwatch: Dispose[] };
	// Bumped whenever the judging copy's verdict may change.
	#relay = new Signal(0);
	#closed = false;

	constructor(find: () => Copy | undefined, copied: Getter<unknown>, key: bigint) {
		this.#find = find;
		this.#key = key;
		this.changed = [copied, this.#relay];
	}

	expired(): boolean {
		this.#pick();
		return this.#judging?.expiry.expired() ?? false;
	}

	budget(): number {
		return this.#judging?.expiry.budget?.() ?? NO_MAX_DELAY;
	}

	aged(budget: number): boolean {
		this.#pick();
		return this.#judging?.expiry.aged?.(budget) ?? false;
	}

	/** Judge afresh once the group moves to another route: the old route's copy says nothing about it. */
	moved(): void {
		this.#unwatch();
		this.#judging = undefined;
		this.#relay.update((n) => n + 1);
	}

	/** Stop watching the copy, once nobody reads the group. */
	close(): void {
		this.#closed = true;
		this.#unwatch();
	}

	#pick(): void {
		const found = this.#find();
		if (!found || found.sub === this.#judging?.sub) return;
		this.#unwatch();
		const expiry = hooks.staleAt(found.sub, this.#key, true);
		const bump = () => this.#relay.update((n) => n + 1);
		const unwatch = this.#closed ? [] : expiry.changed.map((changed) => changed.subscribe(bump));
		this.#judging = { sub: found.sub, expiry, unwatch };
	}

	#unwatch(): void {
		for (const dispose of this.#judging?.unwatch ?? []) dispose();
		if (this.#judging) this.#judging.unwatch = [];
	}
}

/**
 * What a front with standbys on asks of its origin: the routes of the broadcast's identity, each
 * named by an object the origin keeps for as long as the route stands, and a way to ask one for the
 * front's broadcast.
 */
export interface Alternates {
	/** The routes of the front's identity, best first, among them the one it serves. */
	readonly routes: Getter<readonly object[]>;
	/**
	 * Ask `route` for the front's broadcast, keeping the request open until `signal` aborts.
	 * Undefined once the route refuses or leaves, or `signal` aborts first.
	 */
	request(route: object, signal: AbortSignal): Promise<broadcast.Consumer | undefined>;
}

/** A source the front holds on an alternate route, for the standbys and detours that use it. */
interface HeldAlternate {
	uses: number;
	abort: AbortController;
	/** Its source, once the route answered; undefined if it refused. */
	answer: Promise<Source | undefined>;
	source?: Source;
}

/** One read payload track's standby. Mirrors the standby fields of the Rust front's `Track`. */
interface Watch {
	/** The alternate route a standby moved the track to, and the source it reads there. */
	detour?: { route: object; source: Source };
	/** The routes the track moved off: watched last, so the route it reads keeps it while it delivers. */
	demoted: Set<object>;
	/** The routes that refused the track or failed it: never watched again while they stand. */
	shunned: Set<object>;
	/** How many times its standby moved on, which picks the route it watches. */
	turn: number;
	/** How many times its standby moved on because neither route showed progress, which doubles its patience. */
	explore: number;
	/** The route its standby watches, and when it was sent there: a sweep allows its setup there `setup(budget)`. */
	sent?: { route: object; at: Instant };
	/** What its standby examined of the identity's other routes for the judge's sweep. */
	examined?: Examined<object>;
	/** Wakes the sweep to look again at what the judge asks. */
	sweepWake?: () => void;
	/** The standby judging now, once its route answered: a frame it reported and the copy owes is progress. */
	standby?: Standby;
	/** Wakes the watch to look again at what it should watch. */
	wake?: () => void;
}

/** A logical track: its name, and whether it is the metadata copy. Mirrors the Rust `track::Key`. */
type TrackKey = { name: string; meta: boolean };

/**
 * One broadcast served through one route at a time; see the module docs.
 *
 * Its {@link consumer} is the broadcast handed out: every track read through it follows the
 * front's route. The origin calls {@link serve} as routes of the same identity take over, and
 * {@link conclude} once none will: readers then follow the last copy to its end.
 */
export class Front {
	/** The logical broadcast; closing its last handle concludes the front. */
	readonly consumer: broadcast.Consumer;
	#source?: Source;
	#routes = new Map<string, Route>();
	/** The metadata copies' routes, kept apart so no payload reader is ever handed one. */
	#metaRoutes = new Map<string, Route>();
	/**
	 * Each track's properties as first committed, and the {@link Source.id} of the source that said
	 * so: every later copy must match. Kept for the front's lifetime, so it holds no route.
	 */
	#info = new Map<string, { info: track.Info; source: number }>();
	/** Bumped whenever the source changes, so an answer from a replaced one is dropped. */
	#changed = new Signal(0);
	/** The datagram tracks read through it, which hold no cached copies to splice. */
	readonly #datagrams = new DatagramFront();
	/** Bumped each time the table moves while the same route still wins; see {@link moved}. */
	#moves = new Signal(0);
	/** Bumped whenever a reader subscribes a copy, which may judge a fetched group; see {@link FetchExpiry}. */
	#copied = new Signal(0);
	/** Aborted once the current source is replaced, retiring what was asked of it. */
	#retire = new AbortController();
	#concluded = false;
	/** Settles once the front concludes. */
	#concludedOnce = Promise.withResolvers<void>();
	/** The tracks each source was checked against the recorded properties for; see #verify. */
	#verified = new WeakMap<Source, Set<string>>();
	/** Whether another identity than the one this front serves wins its path. */
	#superseded: () => boolean;
	/** The other routes of its identity, when standbys are on. */
	#alternates?: Alternates;
	/** The route serving it, as {@link Alternates.routes} names it. */
	#servingRoute?: object;
	/** The sources held on alternate routes, by route. */
	#held = new Map<object, HeldAlternate>();
	/** The alternate routes that refused the path or whose source closed: not asked again while they stand. */
	#spent = new Set<object>();
	/** Each read payload track's standby. */
	#watches = new Map<Route, Watch>();
	/** The judge of its identity at its path, when standbys are on; see `rival.ts`. */
	#rivals?: Judge;
	/** Each read payload track's probe for the judge, until disposed. */
	#probes = new Map<Route, () => void>();
	/** The sweep the judge asks of each probe's standby, by generation. */
	readonly #sweeps = new Map<Route, number>();

	/**
	 * `superseded` says whether another identity than the one the front serves wins its path,
	 * judged over every route the origin holds: a claim's refusal is then final. With `alternates`,
	 * standbys are on: each read payload track watches another route of the identity and moves to
	 * it alone once its own copy lags; see `standby.ts`. With `judge`, each read payload track is
	 * also a probe of the judge every front serving the identity at the path shares, which demotes
	 * the identity once it falls silent while another advances; see `rival.ts`.
	 */
	constructor(superseded: () => boolean = () => false, alternates?: Alternates, judge?: Judge) {
		this.#superseded = superseded;
		this.#alternates = alternates;
		this.#rivals = judge;
		// A route gone from the identity's is let go: the tracks a standby moved there return to the
		// serving source.
		const unsubscribe = alternates?.routes.subscribe((routes) => {
			for (const [route, watch] of [...this.#watches]) {
				if (watch.detour && !routes.includes(watch.detour.route)) this.#endDetour(route, watch, true);
			}
		});
		if (unsubscribe) void this.#concludedOnce.promise.then(unsubscribe);
		this.consumer = makeFrontConsumer(this);
		void this.consumer.closed.then(() => this.conclude());
		void this.#list(wireOf(this.consumer).lister());
	}

	/**
	 * Answer listings of the front's broadcast with its serving source's listing, while anyone
	 * lists it. A source of the same identity lists the same tracks, so a takeover shows readers
	 * only what differs, once the new source's listing synced.
	 */
	async #list(lister: Lister): Promise<void> {
		const closed = this.consumer.closed;
		// What the front lists, by kind and name, the source being read, and its pending next event.
		type Named = { name: string; type: Kind };
		type Reader =
			| {
					kind: "reading";
					tracks: Tracks;
					asked: number;
					partial?: { names: Map<string, Named>; retried: boolean };
					next?: Promise<{ event?: TracksUpdate; err?: Error }>;
			  }
			| { kind: "failed"; asked: number }
			| { kind: "ended" };
		type Listing = { listed: Map<string, Named>; source?: Source; reader: Reader };
		let listing: Listing | undefined;
		const wait = () => race([Signal.race(lister.wanted, this.#changed), closed]);
		const stop = () => {
			if (listing?.reader.kind === "reading") listing.reader.tracks.close();
			listing = undefined;
		};
		// A failed answer releases its upstream slots. Withdraw only its unconfirmed
		// additions so repeated failures cannot accumulate an inventory per attempt.
		const abandon = (state: Listing) => {
			lister.unsync();
			const reader = state.reader;
			state.reader = { kind: "ended" };
			if (reader.kind !== "reading") return;
			reader.tracks.close();
			if (reader.partial) {
				for (const [key, { name, type }] of reader.partial.names) {
					if (!state.listed.has(key)) lister.remove(name, type);
				}
			}
		};
		const open = (state: Listing, retried: boolean) => {
			abandon(state);
			state.source = this.#source;
			if (!state.source) return;
			try {
				state.reader = {
					kind: "reading",
					tracks: state.source.wire.tracks(),
					asked: this.#moves.peek(),
					partial: { names: new Map(), retried },
				};
			} catch (err) {
				// A closing source lists nothing more. A live one can refuse a covering prefix.
				if (state.source.from.closed.peek() === undefined) {
					stop();
					lister.abort(err instanceof Error ? err : new Error(String(err)));
				}
			}
		};
		const read = (reader: Tracks): Promise<{ event?: TracksUpdate; err?: Error }> =>
			hooks.nextTracksUpdate(reader).then(
				(event) => ({ event }),
				(err: unknown) => ({ err: err instanceof Error ? err : new Error(String(err)) }),
			);
		// Forwarded as the source reported it, finished or not.
		const unlist = (state: Listing, event: { kind: "removed" | "finished"; name: string; type: Kind }) => {
			const key = keyOf(event.name, event.type);
			const partial = state.reader.kind === "reading" && state.reader.partial?.names.delete(key);
			if (!state.listed.delete(key) && !partial) return;
			if (event.kind === "finished") lister.finish(event.name, event.type);
			else lister.remove(event.name, event.type);
		};
		try {
			for (;;) {
				if (closed.peek() !== undefined) return;
				if (!lister.wanted.peek()) {
					if (listing) {
						stop();
						lister.clear();
					}
					await wait();
					continue;
				}
				if (this.#concluded) {
					// No route will serve it again, so nothing more will be listed. A source that
					// closed ended its listing after the tracks it finished last: those go first.
					while (listing?.reader.kind === "reading" && listing.source?.from.closed.peek() !== undefined) {
						const { event } = await (listing.reader.next ?? read(listing.reader.tracks));
						listing.reader.next = undefined;
						if (!event) break;
						if (event.kind === "removed" || event.kind === "finished") unlist(listing, event);
					}
					stop();
					lister.end();
					continue;
				}
				listing ??= { listed: new Map(), reader: { kind: "ended" } };
				const reader = listing.reader;
				if (
					listing.source !== this.#source ||
					(reader.kind === "failed" && reader.asked !== this.#moves.peek())
				) {
					open(listing, false);
					continue;
				}
				if (reader.kind !== "reading") {
					await race([Signal.race(lister.wanted, this.#changed, this.#moves), closed]);
					continue;
				}
				reader.next ??= read(reader.tracks);
				// One flat race: nested, the wait's registrations stay pending whenever the event wins.
				// What a change or the close settles with is no event, so the loop looks again.
				const result = await race([reader.next, Signal.race(lister.wanted, this.#changed), closed]);
				if (typeof result !== "object" || result === null) continue;
				reader.next = undefined;
				// The source was replaced as its answer arrived: the new source's listing supersedes it.
				if (listing.source !== this.#source) continue;
				const { event, err } = result;
				if (err && (unroutable(err) || closing(err))) {
					// A route failure can beat its withdrawal. Wait for a takeover or route news.
					abandon(listing);
					listing.reader = { kind: "failed", asked: reader.asked };
				} else if (
					err &&
					retry(err) === Retry.Same &&
					!(listing.source && localDropped(err, listing.source)) &&
					!reader.partial?.retried
				) {
					// A stream reset need not move the route. Retry once per setup, even before sync.
					open(listing, true);
				} else if (err) {
					// Its readers fail, and a later reader asks again.
					stop();
					lister.abort(err);
				} else if (!event) {
					// A closing source ended its listing: the front moves to another source, or ends
					// with it. A live one's handler ended it, as a session does once the peer's
					// broadcast ended, so the front's listing ends too.
					if (listing.source?.from.closed.peek() !== undefined) {
						abandon(listing);
					} else {
						stop();
						lister.end();
					}
				} else if (event.kind === "added") {
					const key = keyOf(event.name, event.type);
					const named = { name: event.name, type: event.type };
					reader.partial?.names.set(key, named);
					if (!listing.listed.has(key)) {
						if (!reader.partial) listing.listed.set(key, named);
						lister.add(event.name, event);
					}
				} else if (event.kind === "removed" || event.kind === "finished") {
					unlist(listing, event);
				} else if (event.kind === "incomplete") {
					// The same stream keeps sending deltas for the names already listed.
					lister.unsync();
				} else {
					if (reader.partial) {
						for (const [key, { name, type }] of listing.listed) {
							if (!reader.partial.names.has(key)) lister.remove(name, type);
						}
						listing.listed = reader.partial.names;
						reader.partial = undefined;
					}
					lister.synced();
				}
			}
		} finally {
			stop();
			lister.close();
		}
	}

	/**
	 * Serve every track from `from` from now on, once each copy proves compatible. `claim` marks a
	 * lite-07 peer's claim, whose refusal is final once its identity loses the path. `carried`
	 * marks a non-minted identity that may resubscribe mid-serve on non-unroutable route failures.
	 */
	serve(from: broadcast.Consumer, local = false, claim = false, route?: object, carried = true): void {
		if (this.#concluded) return;
		const moved = this.#servingRoute !== route;
		this.#servingRoute = route;
		if (this.#source?.from === from) {
			this.#source.withdrawn = false;
			if (moved) this.#wakeWatches();
			return;
		}
		const source = new Source(from, local, claim ? this.#superseded : undefined, carried);
		source.retain();
		const previous = this.#source;
		this.#source = source;
		this.#retired();
		for (const logical of this.#everyRoute()) {
			// A track a standby moved stays on its detour while the new route is one it moved off or
			// the one it moved to. Any other beat them both, so it joins the rest.
			const watch = this.#watches.get(logical);
			const detour = watch?.detour;
			if (watch && detour && route !== undefined && (route === detour.route || watch.demoted.has(route)))
				continue;
			if (watch) this.#endDetour(logical, watch, false);
			this.#splice(logical, source);
		}
		this.#datagrams.serve(source);
		this.#wakeWatches();
		previous?.release();
	}

	/**
	 * The table moved for the path while the same route still wins, with no takeover pending: a
	 * read stranded on a lost route asks the serving source again, the evidence it waited for.
	 * Unless the serving source is a claim whose identity lost the path: a read it refused before
	 * any copy delivered ends with that refusal, as nothing else of its identity answers for it,
	 * while one that delivered is asked once more and ends on that answer. Mirrors the Rust front's
	 * `unstrand` and `refuse_stranded`.
	 */
	moved(): void {
		this.#moves.update((n) => n + 1);
		for (const route of this.#everyRoute()) this.#unstrand(route);
		this.#datagrams.moved();
	}

	// Ask the serving source again for the read stranded on `route`, if any; see `moved`.
	#unstrand(route: Route): void {
		const current = this.#source;
		if (this.#concluded || !current) return;
		const stranded = route.unstrand();
		if (!stranded) return;
		if (current.claimLost() && stranded.source === current && !stranded.delivered) {
			route.refuse(new StreamError(StreamCode.Unroutable, { message: "unroutable" }));
			return;
		}
		// Read from the serving source: subscribe afresh. Otherwise the read is on a copy the
		// serving source replaced, which takes over again as any handover does.
		if (route.source === current) route.resubscribe();
		else this.#splice(route, current);
	}

	/** The serving route was withdrawn, before the front serves another or parks. */
	withdrew(): void {
		if (this.#source) this.#source.withdrawn = true;
	}

	/** Between routes: readers keep what they have and wait for the next one. */
	park(): void {
		if (this.#concluded || !this.#source) return;
		const previous = this.#source;
		this.#source = undefined;
		this.#retired();
		// A track a standby moved keeps reading its alternate.
		for (const route of this.#everyRoute()) if (!this.#watches.get(route)?.detour) route.park();
		this.#datagrams.serve(undefined);
		this.#wakeWatches();
		previous.release();
	}

	/** No route will replace the serving one: readers follow it to its end. Idempotent. */
	conclude(): void {
		if (this.#concluded) return;
		this.#concluded = true;
		this.#concludedOnce.resolve();
		for (const route of this.#everyRoute()) route.conclude();
		this.#datagrams.conclude();
		// A concluded route serves nothing new: its readers follow the copy they read to its end.
		for (const [route, watch] of [...this.#watches]) this.#endDetour(route, watch, false);
		for (const dispose of this.#probes.values()) dispose();
		this.#probes.clear();
		this.#wakeWatches();
		this.#source?.release();
		this.#source = undefined;
		this.#retired();
	}

	// The source changed: wake what waits on it, and retire what was asked of the old one.
	#retired(): void {
		this.#changed.update((n) => n + 1);
		this.#retire.abort();
		this.#retire = new AbortController();
	}

	// Splice `source`'s copy of a track in, once it claims the same content as the copies before.
	#splice(route: Route, source: Source): void {
		const recorded = this.#info.get(route.name);
		const previous = route.served;
		// The first copy of a track has nothing to match, and the source that said what it is
		// matches itself.
		if ((!recorded && !previous) || recorded?.source === source.id) {
			this.#handOver(route, source);
			return;
		}
		// The replaced copy keeps feeding the track while the new one answers. One that has not
		// answered yet is asked too, so a swap racing its first answer is still checked.
		source.retain();
		previous?.retain();
		route.stage(source);
		// Abandoned once another route supersedes this one, releasing both.
		const retired = this.#retire.signal;
		const expected = recorded
			? Promise.resolve(recorded.info)
			: ask(previous as Source, route.name, retired).then(
					(info) => {
						this.#record(route.name, info, previous as Source);
						return info;
					},
					// Its route failing is no answer; a refusal is the track's.
					(err: unknown) => {
						if (sourceFailed(err instanceof Error ? err : new Error(String(err)), previous as Source)) {
							return undefined;
						}
						throw err;
					},
				);
		Promise.all([expected, ask(source, route.name, retired)])
			.then(
				([expected, info]) => {
					route.unstage(source);
					if (this.#source !== source) return;
					// The copy it replaces never answered, so this one says what the track is.
					if (!expected) this.#record(route.name, info, source);
					// A copy claiming the same content with different metadata is refused rather
					// than reinterpreted.
					if (!expected || compatible(expected, info)) this.#handOver(route, source);
					else route.refuse(new Incompatible(route.name));
				},
				(err: unknown) => {
					route.unstage(source);
					if (this.#source !== source) return;
					const error = err instanceof Error ? err : new Error(String(err));
					// A route that lost the content leaves the replaced copy feeding the read, which asks
					// again once the table moves, as the Rust front's refusal does. A route on its way
					// out is no verdict: the next one is asked.
					if (strands(error, source)) {
						// A claim whose identity lost the path refuses for good.
						if (source.claimLost()) route.refuse(error);
						else route.strand(source, false);
					} else if (!sourceFailed(error, source)) route.refuse(error);
				},
			)
			.finally(() => {
				source.release();
				previous?.release();
			});
	}

	/**
	 * Serve `route` from `source`, once the source it replaces is done with it. A withdrawn source
	 * leaves the copies it accepted to their end, with groups maybe still in flight, and one asked
	 * again that holds nothing past them may be of a session gone silent: it takes over once its
	 * copy grows or ends, or they fail. Mirrors the Rust front's `TrackIo::leaving`.
	 */
	#handOver(route: Route, source: Source): void {
		const leaving = route.source;
		const reading = leaving && [...route.readers].filter((reader) => reader.reads(leaving));
		if (!leaving?.withdrawn || leaving.from.closed === source.from.closed || !reading?.length) {
			route.serve(source);
			return;
		}
		// Also what asks the source for newer groups: the copies its readers kept are capped.
		const probe = subscribe(route.view(source), route.name, track.Subscription.default(), undefined);
		const held = hooks.written(probe);
		if (held && reading.some((reader) => (reader.newest ?? -1n) < held.group)) {
			route.serve(source);
			probe.close();
			return;
		}
		let waiting = true;
		route.defer(source, () => {
			waiting = false;
			probe.close();
		});
		const grew = () => {
			const written = hooks.written(probe);
			return written !== undefined && (!held || after(written, held));
		};
		const settle = () => {
			if (waiting) route.fallBack(leaving);
		};
		// The group it holds may be all that grows, so its frames are read too.
		const follow = async (group: GroupConsumer) => {
			try {
				while (waiting && !grew()) if (!(await group.readFrame())) return;
				settle();
			} finally {
				group.close();
			}
		};
		void (async () => {
			for (let group = await probe.recvGroup(); group; group = await probe.recvGroup()) {
				follow(group).catch(() => {});
			}
			// It holds all there is.
			settle();
			// Failing, it says nothing of the copies being read.
		})().catch(() => {});
	}

	/** The copy of `name` the source a reader of it reads now holds; see {@link BroadcastWire.cached}. */
	cached(name: string): track.Producer | undefined {
		const source = this.#routes.get(name)?.source ?? this.#source;
		return source?.wire.cached?.(name);
	}

	/** Wake every standby, and the judge, to look again at what they should watch. */
	#wakeWatches(): void {
		for (const watch of this.#watches.values()) watch.wake?.();
		this.#rivals?.wake();
	}

	/**
	 * Keep a standby for `route`, a read payload track, while standbys are on and it is read, and
	 * weigh it with the judge.
	 */
	#watch(route: Route): void {
		this.#probe(route);
		if (!this.#alternates || this.#concluded || this.#watches.has(route)) return;
		const watch: Watch = { demoted: new Set(), shunned: new Set(), turn: 0, explore: 0 };
		this.#watches.set(route, watch);
		void this.#runWatch(route, watch).finally(() => {
			if (this.#watches.get(route) !== watch) return;
			this.#watches.delete(route);
			const detour = watch.detour;
			watch.detour = undefined;
			if (detour) this.#release(detour.route);
		});
	}

	/** Whether `route` still wants a standby: it is read, and the front still serves it. */
	#watching(route: Route): boolean {
		return !this.#concluded && route.readers.size > 0 && this.#routes.get(route.name) === route && !route.concluded;
	}

	/**
	 * Watch the route the track's standby picks with a metadata subscription, and move the track
	 * there once its own copy lags; move the standby on once neither shows progress. Mirrors the
	 * Rust front's `sync_standbys`, `lagged`, and the driver's `Watching`.
	 */
	async #runWatch(route: Route, watch: Watch): Promise<void> {
		while (this.#watching(route)) {
			// The track left its detour some other way, as a read stranded there re-spliced.
			if (watch.detour && route.source !== watch.detour.source && route.staged === undefined) {
				const detour = watch.detour;
				watch.detour = undefined;
				watch.demoted.clear();
				this.#release(detour.route);
			}
			const reading = route.source;
			const target = this.#standbyRoute(watch);
			// Only a copy that says what it holds can be compared: a source without one gets no standby.
			if (!target || !reading?.wire.cached) {
				await this.#changes(route, watch);
				continue;
			}
			if (watch.sent?.route !== target) watch.sent = { route: target, at: now() };
			const held = this.#hold(target);
			try {
				const stale = () =>
					!this.#watching(route) || route.source !== reading || this.#standbyRoute(watch) !== target;
				const widest = () => this.#budget(route);
				const copy = () => (route.source === reading ? reading.wire.cached?.(route.name) : undefined);
				// Until the route answers, the standby has no feed: it reports quiet after its
				// patience, so a route that never answers gives way to the next.
				let standby = new Standby(undefined, widest(), watch.explore);
				const source =
					held.source ?? (await this.#asking(held, standby, copy, widest, route, watch, target, stale));
				standby.close();
				if (stale()) continue;
				if (!source) {
					// Refused, so the next alternate takes the standby, or quiet: the next one, with
					// doubled patience.
					if (!this.#spent.has(target)) this.#moveOn(watch, true);
					continue;
				}
				let feed: Meta.Subscriber | undefined;
				try {
					feed = source.from.meta(route.name).subscribe(live(widest()));
				} catch {
					// A closing source has no feed: the standby reports quiet.
				}
				standby = new Standby(feed, widest(), watch.explore);
				watch.standby = standby;
				const verdict = await this.#judge(standby, copy, widest, route, watch, target, stale).finally(() => {
					if (watch.standby === standby) watch.standby = undefined;
				});
				if (verdict === "lagged") await this.#detour(route, watch, target, source, stale);
				else if (verdict === "quiet") this.#moveOn(watch, true);
				standby.close();
			} finally {
				this.#release(target);
			}
		}
	}

	/** The staleness budget of `route`'s readers: the widest max age they ask, or the default. */
	#budget(route: Route): Duration {
		let widest = 0;
		for (const reader of route.readers) widest = Math.max(widest, reader.widest());
		return budget(widest);
	}

	/**
	 * Weigh `route`, a read payload track, with the judge until it goes idle or the front concludes:
	 * the judge looks again as its readers edit their budget.
	 */
	#probe(route: Route): void {
		const judge = this.#rivals;
		if (!judge || this.#concluded || this.#probes.has(route)) {
			judge?.wake();
			return;
		}
		const dispose = judge.probe({
			name: route.name,
			active: () => this.#watching(route),
			copy: () => route.source?.wire.cached?.(route.name),
			owes: () => this.#watches.get(route)?.standby?.owes() ?? false,
			budget: () => this.#budget(route),
			sweep: (generation) => {
				if (generation === 0) this.#sweeps.delete(route);
				else this.#sweeps.set(route, generation);
				this.#watches.get(route)?.sweepWake?.();
			},
			swept: () => {
				const asked = this.#sweeps.get(route) ?? 0;
				const watch = this.#watches.get(route);
				// A track whose standby has no route to take turns on has nothing to examine.
				if (!watch || this.#standbyRoutes(watch).length === 0) return asked;
				return watch.examined?.generation === asked && watch.examined.done ? asked : 0;
			},
		});
		const unsubscribe = route.preferences.subscribe(() => judge.wake());
		this.#probes.set(route, () => {
			unsubscribe();
			dispose();
			this.#sweeps.delete(route);
		});
	}

	/** Move `watch`'s standby on to its next route, doubling its patience when `quiet`. */
	#moveOn(watch: Watch, quiet: boolean): void {
		watch.turn++;
		if (quiet) watch.explore++;
		watch.sent = undefined;
	}

	/** Wait for `held` to answer, or `standby`, which has no feed, to report quiet. */
	async #asking(
		held: HeldAlternate,
		standby: Standby,
		copy: () => track.Producer | undefined,
		widest: () => Duration,
		route: Route,
		watch: Watch,
		target: object,
		stale: () => boolean,
	): Promise<Source | undefined> {
		const quiet = this.#judge(standby, copy, widest, route, watch, target, stale);
		const answered = await race([held.answer, quiet.then(() => undefined)]);
		standby.close();
		await quiet;
		return answered ?? held.source;
	}

	/**
	 * Run `standby`, on `target`, to a verdict, closing it once `stale` says it watches what it should
	 * not, or once the judge's sweep examined `target` and moves it on.
	 */
	async #judge(
		standby: Standby,
		copy: () => track.Producer | undefined,
		widest: () => Duration,
		route: Route,
		watch: Watch,
		target: object,
		stale: () => boolean,
	): Promise<"lagged" | "quiet" | undefined> {
		// While a sweep waits for the route to answer, the standby stays there that long.
		const settle = () => {
			const sweeping = watch.examined !== undefined && !watch.examined.done;
			if (!sweeping || standby.since !== undefined || watch.sent?.route !== target) return undefined;
			return watch.sent.at.saturatingAdd(setup(widest()));
		};
		const verdict = standby.verdict(copy, widest, settle);
		void this.#sweep(route, watch, target, standby, verdict);
		const disposes: Dispose[] = [];
		const check = () => {
			if (stale()) standby.close();
		};
		watch.wake = check;
		disposes.push(route.changed.subscribe(check));
		// The readers' budget, judged as it stands, moves with their edits, as does the sweep's deadline.
		disposes.push(
			route.preferences.subscribe(() => {
				standby.wake();
				watch.sweepWake?.();
			}),
		);
		if (this.#alternates) disposes.push(this.#alternates.routes.subscribe(check));
		try {
			return await verdict;
		} finally {
			for (const dispose of disposes) dispose();
			if (watch.wake === check) watch.wake = undefined;
		}
	}

	/** Wait until something `route`'s standby depends on changes. */
	async #changes(route: Route, watch: Watch): Promise<void> {
		const { promise, resolve } = Promise.withResolvers<void>();
		const disposes: Dispose[] = [route.changed.changed(() => resolve())];
		if (this.#alternates) disposes.push(this.#alternates.routes.changed(() => resolve()));
		disposes.push(this.#changed.changed(() => resolve()));
		watch.wake = resolve;
		try {
			await promise;
		} finally {
			for (const dispose of disposes) dispose();
			if (watch.wake === resolve) watch.wake = undefined;
		}
	}

	/**
	 * The route a track's standby watches: the best route of the identity other than the one it
	 * reads, past those that refused it, moved on once per quiet verdict. A route it moved off comes
	 * last, never excluded: comparison alone keeps the track where it is while the route it reads
	 * delivers, and a track whose new route stalls too can still move back. Mirrors the Rust
	 * `standby_route`.
	 */
	#standbyRoute(watch: Watch): object | undefined {
		const ranked = this.#standbyRoutes(watch);
		return ranked.length === 0 ? undefined : ranked[watch.turn % ranked.length];
	}

	/**
	 * Sweep `target`, the route `standby` watches, for the judge while the standby runs to `verdict`:
	 * count it once watched a full budget from its feed's acceptance without a frame the copy owes,
	 * and move the standby on once another route is left. Mirrors the Rust driver's `Sweeping`.
	 */
	async #sweep(
		route: Route,
		watch: Watch,
		target: object,
		standby: Standby,
		verdict: Promise<unknown>,
	): Promise<void> {
		const settled = verdict.then(
			() => true,
			() => true,
		);
		// A feed not yet accepted wakes the sweep once it is, to start the route's budget.
		const accepted = standby.accepted.then(() => false);
		let over = false;
		for (;;) {
			const asked = this.#sweeps.get(route) ?? 0;
			let next: Instant | "done" | "move" | "wait" | undefined;
			if (asked === 0) {
				watch.examined = undefined;
			} else {
				if (watch.examined?.generation !== asked) watch.examined = new Examined(asked);
				const sent = watch.sent?.route === target ? watch.sent.at : now();
				const watching = { route: target, sent, accepted: standby.since };
				next = watch.examined.step(
					this.#standbyRoutes(watch),
					watching,
					standby.owes(),
					this.#budget(route),
					now(),
				);
				if (next === "done") this.#rivals?.wake();
			}
			// Once the standby reached its verdict, this last look credited what it watched to the end.
			if (over) return;
			if (next === "move") {
				this.#moveOn(watch, false);
				standby.close();
				return;
			}
			const { promise, resolve } = Promise.withResolvers<boolean>();
			const wake = () => resolve(false);
			watch.sweepWake = wake;
			const timer = new AbortController();
			const until =
				next instanceof Instant
					? [
							sleepUntil(next, { signal: timer.signal }).then(
								() => false,
								() => false,
							),
						]
					: [];
			over = await race([promise, settled, ...until, ...(standby.since === undefined ? [accepted] : [])]);
			timer.abort();
			if (watch.sweepWake === wake) watch.sweepWake = undefined;
		}
	}

	/** The routes a track's standby takes turns on, in turn; see {@link #standbyRoute}. */
	#standbyRoutes(watch: Watch): object[] {
		const serving = this.#servingRoute;
		// The local broadcast is the publisher itself: no route of it is ahead of it.
		if (!this.#alternates || !serving || !this.#source || this.#source.local || this.#concluded) return [];
		const standing = this.#alternates.routes.peek();
		// A route no longer standing is neither spent, demoted, nor shunned should it return.
		for (const set of [this.#spent, watch.demoted, watch.shunned]) {
			for (const route of set) if (route !== serving && !standing.includes(route)) set.delete(route);
		}
		const reading = watch.detour?.route ?? serving;
		const candidates = [serving, ...standing.filter((route) => route !== serving)].filter(
			(route) => route !== reading && !watch.shunned.has(route) && !this.#spent.has(route),
		);
		return [
			...candidates.filter((route) => !watch.demoted.has(route)),
			...candidates.filter((route) => watch.demoted.has(route)),
		];
	}

	/** Hold a use of the alternate `route`, asking it for the broadcast on the first. */
	#hold(route: object): HeldAlternate {
		let held = this.#held.get(route);
		if (!held) {
			const abort = new AbortController();
			const alternates = this.#alternates as Alternates;
			const created: HeldAlternate = { uses: 0, abort, answer: Promise.resolve(undefined) };
			created.answer = alternates.request(route, abort.signal).then(
				(from) => {
					if (abort.signal.aborted || !from) {
						if (!abort.signal.aborted) this.#spent.add(route);
						return undefined;
					}
					const source = new Source(from);
					source.retain();
					created.source = source;
					void from.closed.then(() => this.#alternateClosed(route, created));
					return source;
				},
				() => {
					if (!abort.signal.aborted) this.#spent.add(route);
					return undefined;
				},
			);
			held = created;
			this.#held.set(route, held);
		}
		held.uses++;
		return held;
	}

	/** Let go of a use of the alternate `route`, dropping its source once nothing uses it. */
	#release(route: object): void {
		const held = this.#held.get(route);
		if (!held) return;
		if (--held.uses > 0) return;
		this.#held.delete(route);
		held.abort.abort();
		held.source?.release();
	}

	/**
	 * The source held on the alternate `route` closed: it is not asked again while it stands, and the
	 * tracks a standby moved there return to the serving source.
	 */
	#alternateClosed(route: object, held: HeldAlternate): void {
		if (this.#held.get(route) !== held) return;
		this.#spent.add(route);
		for (const [logical, watch] of [...this.#watches]) {
			if (watch.detour?.source === held.source) this.#endDetour(logical, watch, true);
		}
		this.#wakeWatches();
	}

	/**
	 * `route`'s copy lags what its standby on the alternate `target` reported: move the track alone
	 * to `source`, that alternate's, once its copy claims the same properties. The copy it read keeps
	 * serving until the alternate's answers, and the route it left serves it again only once the
	 * alternate stops. Mirrors the Rust front's `lagged` and `alternate_info`.
	 */
	async #detour(route: Route, watch: Watch, target: object, source: Source, stale: () => boolean): Promise<void> {
		const recorded = this.#info.get(route.name);
		let info: track.Info;
		try {
			info = await ask(source, route.name, this.#retire.signal);
		} catch {
			watch.shunned.add(target);
			return;
		}
		if (recorded && !compatible(recorded.info, info)) {
			watch.shunned.add(target);
			return;
		}
		// The standby's pick moved while its copy answered, as its route left: it no longer stands.
		if (stale() || route.refusal || this.#held.get(target)?.source !== source) return;
		this.#record(route.name, info, source);
		const from = watch.detour?.route ?? this.#servingRoute;
		const previous = watch.detour;
		// A route it moves back to, on the same evidence, is demoted no longer.
		watch.demoted.delete(target);
		if (from) watch.demoted.add(from);
		this.#hold(target);
		watch.detour = { route: target, source };
		watch.turn = 0;
		watch.explore = 0;
		route.serve(source);
		if (previous) this.#release(previous.route);
	}

	/**
	 * The track `route` leaves its detour, returning to the serving source when `back`; otherwise
	 * the caller re-sources it.
	 */
	#endDetour(route: Route, watch: Watch, back: boolean): void {
		const detour = watch.detour;
		if (!detour) return;
		watch.detour = undefined;
		watch.demoted.clear();
		// A parked front's tracks wait for its next route, this one with them.
		if (back && route.source === detour.source) {
			if (this.#source) this.#splice(route, this.#source);
			else route.park();
		}
		this.#release(detour.route);
	}

	// Every logical track's route, payload and metadata copies alike.
	*#everyRoute(): Iterable<Route> {
		yield* this.#routes.values();
		yield* this.#metaRoutes.values();
	}

	#route(name: string, meta: boolean): Route {
		const routes = meta ? this.#metaRoutes : this.#routes;
		let route = routes.get(name);
		if (route) return route;
		route = new Route(name, meta, this.#moves);
		const created = route;
		created.idle = () => {
			if (routes.get(name) === created) routes.delete(name);
			this.#watches.get(created)?.wake?.();
			this.#probes.get(created)?.();
			this.#probes.delete(created);
		};
		created.copied = () => this.#copied.update((n) => n + 1);
		created.again = () => this.#unstrand(created);
		routes.set(name, created);
		// A track whose properties another source already gave is checked like any replacement.
		if (this.#concluded) created.conclude();
		else if (this.#source) this.#splice(created, this.#source);
		return created;
	}

	// Check `source` claims the same properties for `name` as recorded, once per source: a fetch
	// never reads a copy a subscription would refuse.
	async #verify(name: string, source: Source): Promise<void> {
		const recorded = this.#info.get(name);
		if (recorded?.source === source.id) return;
		let verified = this.#verified.get(source);
		if (verified?.has(name)) return;
		const retired = this.#retire.signal;
		await this.#askServed(name, source, retired);
		const info = await ask(source, name, retired);
		// The first answer says what the track is; later sources have to match it.
		const expected = this.#info.get(name);
		if (!expected) this.#record(name, info, source);
		else if (!compatible(expected.info, info)) throw new Incompatible(name);
		verified ??= new Set();
		verified.add(name);
		this.#verified.set(source, verified);
	}

	// A copy a reader still reads says what the track is before `source` does: one logical track
	// has one set of properties. Its route failing is no answer; a refusal is the track's.
	async #askServed(name: string, source: Source, retired: AbortSignal): Promise<void> {
		const served = this.#routes.get(name)?.served;
		if (this.#info.has(name) || !served || served === source) return;
		let info: track.Info;
		try {
			info = await ask(served, name, retired);
		} catch (err) {
			if (sourceFailed(err instanceof Error ? err : new Error(String(err)), served)) return;
			throw err;
		}
		this.#record(name, info, served);
	}

	async #lookupServed(name: string, source: Source, retired: AbortSignal): Promise<void> {
		const served = this.#routes.get(name)?.served;
		if (this.#info.has(name) || !served || served === source) return;
		let info: track.Info | undefined;
		try {
			info = await lookup(served, name, retired);
		} catch (err) {
			if (sourceFailed(err instanceof Error ? err : new Error(String(err)), served)) return;
			throw err;
		}
		if (info !== undefined) this.#record(name, info, served);
	}

	#record(name: string, info: track.Info, source: Source): void {
		if (!this.#info.has(name)) this.#info.set(name, { info, source: source.id });
	}

	/** Subscribe the logical track `name`, or its metadata copy when `meta`. */
	subscribe(name: string, options?: track.Subscription, meta = false, audience?: Audience): track.Subscriber {
		if (this.consumer.closed.peek() !== undefined)
			throw new StreamError(StreamCode.Unroutable, { message: "broadcast is closed" });
		const route = this.#route(name, meta);
		const subscriber = hooks.resumeSubscriber(
			name,
			options,
			(shell) =>
				new Reader(route, shell, (info, source) => this.#record(name, info, source), undefined, audience),
		);
		// Only a payload subscription opens a standby: a fetch or a metadata reader, such as a
		// downstream standby, holds the track without one.
		if (!meta) this.#watch(route);
		return subscriber;
	}

	/** Whether the serving source's datagram metadata comes from an application. */
	get localDatagrams(): boolean {
		return this.#source?.wire.localDatagrams ?? false;
	}

	/** Whether the serving source keeps a name's stream track and datagram track apart. */
	get distinguishesKinds(): boolean {
		return this.#source?.wire.distinguishesKinds ?? false;
	}

	/** Whether the serving source already publishes a stream track of this name. */
	publishesTrack(name: string): boolean {
		return this.#source?.wire.publishesTrack(name) ?? false;
	}

	/** Read a datagram track live from each source in turn. */
	datagrams(name: string): datagram.Consumer {
		return this.#datagrams.join(name);
	}

	/** Join an already present datagram track without opening a request. */
	liveDatagrams(name: string, follow = false): datagram.Consumer | undefined {
		return this.#datagrams.observe(name, follow);
	}

	// Wait for the source to change, or `signal` to abort.
	#next(signal?: AbortSignal): Promise<void> {
		return until(Signal.race(this.#changed), signal);
	}

	// `source`'s route failed a request asked at move `asked`: wait for another source or move,
	// unless one came since the ask, which is that news already.
	#retry(source: Source, asked: number, signal?: AbortSignal): Promise<void> {
		if (this.#source !== source || this.#moves.peek() !== asked) return Promise.resolve();
		return until(Signal.race(this.#changed, this.#moves), signal);
	}

	async resolveTrackInfo(name: string, hold?: AbortSignal, read?: KeptRead): Promise<track.Info | undefined> {
		for (;;) {
			const source = this.#source;
			if (!source) {
				if (this.#concluded) throw dropped();
				await this.#next(hold);
				continue;
			}
			source.retain();
			const retired = this.#retire.signal;
			const asked = this.#moves.peek();
			let info: track.Info | undefined;
			try {
				await this.#lookupServed(name, source, retired);
				info = await lookup(source, name, retired, hold, read);
			} catch (err) {
				// Another route took over before this one answered: ask it instead.
				if (retired.aborted && !hold?.aborted && !this.#concluded) continue;
				const error = err instanceof Error ? err : new Error(String(err));
				// The route failed: ask the next one, unless none will come. A minted source
				// retries only on Unroutable or a closing route rather than parking on Cancel,
				// and a claim whose identity lost the path propagates Unroutable at once.
				if (
					!sourceFailed(error, source) ||
					(!source.carried && !unroutable(error) && !closing(error)) ||
					(unroutable(error) && source.claimLost()) ||
					this.#concluded ||
					hold?.aborted
				)
					throw error;
				await this.#retry(source, asked, hold);
				continue;
			} finally {
				source.release();
			}
			// The serving source has no track of the name, which is the track's answer as a refusal is,
			// unless another route took over before the answer arrived: ask it instead.
			if (info === undefined) {
				if (retired.aborted && !hold?.aborted && !this.#concluded) continue;
				return undefined;
			}
			const recorded = this.#info.get(name);
			// One logical track has one set of properties, whichever route answers.
			if (recorded && !compatible(recorded.info, info)) throw new Incompatible(name);
			this.#record(name, info, source);
			return recorded?.info ?? info;
		}
	}

	largest(name: string, meta = false, timescale?: Timescale) {
		const source = this.#source;
		return source && (meta ? source.meta : source.wire).largest(name, timescale);
	}

	async fetchGroup(
		name: string,
		key: bigint,
		options?: track.FetchGroupOptions,
		meta = false,
	): Promise<GroupConsumer> {
		const target = { name, meta };
		const fetched = await this.#fetch(target, key, options);
		let current = fetched.source;
		let asked = fetched.asked;
		// A group fetched over a wire carries no expiry of its own, unlike one a local track
		// answers: the publisher's max age judges it against a copy of the route it came from.
		const judge = new FetchExpiry(() => this.#copyOn(target, current), this.#copied, key);
		const expiry = (group: GroupConsumer) => hooks.groupExpiry(group) ?? judge;
		if (!hooks.groupExpiry(fetched.group)) hooks.expireGroup(fetched.group, judge);
		// Too old and evicted judge a subscription's delivery, not whether the group exists, so
		// neither is a verdict on a fetch: one answered from a group still arriving over a
		// subscription asks the route again for the rest when that delivery gives up on it. The too old
		// of a fill under no budget is the publisher's, which stands, as does a fetch's no track took.
		const attempts = new Attempts();
		const undelivered = (failed: Error) =>
			sourceFailed(failed, current) ||
			deliveryLoss(failed) ||
			(failed instanceof StreamError &&
				failed.code === StreamCode.Old &&
				(hooks.groupFilled(fetched.group) ?? Number.POSITIVE_INFINITY) !== Number.POSITIVE_INFINITY);
		// Carried across route changes like a subscribed group, but by fetching again: a fetch has
		// no copy of its own to find the rest in.
		hooks.recoverGroup(fetched.group, {
			changed: this.#changed,
			wants: (cause) => {
				if (cause.kind === "failed" && undelivered(cause.error)) return true;
				return this.#source !== undefined && this.#source !== current;
			},
			replace: async (index, cause, signal) => {
				// A fetch that failed delivering may ask its own route again; a stalled or closed one,
				// one a verdict ended only moves to another. One whose route withdrew asks it again once
				// the table moves, or at once if it moved since the ask, as a stranded read does, unless
				// its claim lost the path. A withdrawal keeps its cause once none will come.
				const failed = cause.kind === "failed" ? cause.error : undefined;
				const withdrawn = failed && unroutable(failed) ? failed : undefined;
				if (withdrawn) {
					if (this.#source === current && current.claimLost()) throw withdrawn;
					await this.#retry(current, asked, signal);
				}
				const avoid = failed && undelivered(failed) ? undefined : current;
				const frameStart = this.#info.get(name)?.info.compression === "none" ? index : 0;
				const next = await this.#fetch(target, key, { ...options, signal, frameStart }, avoid, withdrawn, {
					attempts,
					failed: failed ?? new NotFound(`group ${key}`),
					recovering: (source) => source === current && failed !== undefined && deliveryLoss(failed),
				});
				// The fetch's hold on its route passes to the group on adoption, or goes with the discard.
				return {
					group: next.group,
					superseded: () => this.#source !== next.source,
					expiry: expiry(next.group),
					adopt: () => {
						current.release();
						current = next.source;
						asked = next.asked;
						judge.moved();
						// Its fetch may hold its subscription until its reader lets go, and the
						// reader is now `fetched.group`.
						void hooks.groupReleased(fetched.group).then(() => next.group.close());
					},
					discard: () => {
						next.group.close();
						next.source.release();
					},
				};
			},
		});
		// Only once the group carries its recovery: reading `closed` or `done` before then would
		// settle it on a failure recovery could still continue, releasing the route, or ending
		// the budget's watch, while it is read.
		void hooks.groupClosed(fetched.group).then(() => current.release());
		// The budget is watched for as long as the group is read, as the fetch's own subscription is.
		void hooks.groupDone(fetched.group).then(() => judge.close());
		return fetched.group;
	}

	// The newest open copy of `target` a reader holds of `source`'s broadcast, if any.
	#copyOn(target: TrackKey, source: Source): Copy | undefined {
		const routes = target.meta ? this.#metaRoutes : this.#routes;
		for (const reader of routes.get(target.name)?.readers ?? []) {
			const copy = reader.copyOn(source);
			if (copy) return copy;
		}
		return undefined;
	}

	// Fetch a group from whichever route serves the track, asking the next one when a route
	// fails, and never `avoid`. The source comes back retained for as long as the group is read,
	// with the move it was asked at. Once no route will come, it ends with `ended`, or as not found.
	// A `recovery` of a group whose copy failed is bounded by its `attempts`, like a subscribed one's.
	async #fetch(
		target: TrackKey,
		key: bigint,
		options: FetchOptions | undefined,
		avoid?: Source,
		ended?: Error,
		recovery?: { attempts: Attempts; failed: Error; recovering: (source: Source) => boolean },
	): Promise<{ group: GroupConsumer; source: Source; asked: number }> {
		const { name, meta } = target;
		for (;;) {
			const source = this.#source;
			if (!source || source === avoid) {
				if (this.#concluded) throw ended ?? new NotFound(`group ${key}`);
				await this.#next(options?.signal);
				continue;
			}
			recovery?.attempts.take(source.id, recovery.failed);
			const recovering = recovery?.recovering(source);
			source.retain();
			// Abandoned once another route takes over, and asked of that one instead.
			const retired = this.#retire.signal;
			const asked = this.#moves.peek();
			const signal = options?.signal ? AbortSignal.any([options.signal, retired]) : retired;
			let refusal: Error | undefined;
			try {
				// Asked alongside the check that the source claims the track's recorded properties,
				// rather than a round trip after it: only handing the group out waits for the check.
				const fetchGroup = (meta ? source.meta : source.wire).fetchGroup;
				const ahead = new AbortController();
				let reported: Error | undefined;
				const request: FetchOptions & broadcast.FetchFrom = {
					...options,
					recovering,
					signal: AbortSignal.any([signal, ahead.signal]),
					refused: (error) => {
						reported = error;
					},
				};
				const fetching = fetchGroup?.(name, key, request);
				fetching?.catch(() => {});
				try {
					await until(this.#verify(name, source), signal);
				} catch (err) {
					ahead.abort(err);
					void fetching?.then(
						(group) => group.close(),
						() => {},
					);
					throw err;
				}
				if (!fetching) throw new Error("fetch group is not supported by this session's version");
				const group = await fetching.catch((error) => {
					// An independent failure while verifying the track may arrive first.
					refusal = reported;
					throw error;
				});
				// A copy that already failed continues nothing: that is the route failing again.
				const failed = group.closed.peek();
				if (failed instanceof Error && !(recovery && deliveryLoss(failed))) {
					group.close();
					throw failed;
				}
				return { group, source, asked };
			} catch (err) {
				source.release();
				if (retired.aborted && !options?.signal?.aborted && !this.#concluded) continue;
				if (refusal) {
					(options as broadcast.FetchFrom | undefined)?.refused?.(refusal);
					throw refusal;
				}
				const error = err instanceof Error ? err : new Error(String(err));
				// The route failed: ask the next one, unless none will come. A minted source
				// retries only on Unroutable or a closing route rather than parking on Cancel,
				// and a claim whose identity lost the path propagates Unroutable at once.
				if (
					!sourceFailed(error, source) ||
					(!source.carried && !unroutable(error) && !closing(error)) ||
					(unroutable(error) && source.claimLost()) ||
					this.#concluded ||
					options?.signal?.aborted
				)
					throw error;
				recovery?.attempts.refused(source.id, error);
				// No news follows a stream failing on a route that serves on: ask once more at once.
				if (recovery && streamFailed(error) && source.from.closed.peek() === undefined) {
					if (recovery.attempts.spent(source.id)) throw error;
					continue;
				}
				await this.#retry(source, asked, options?.signal);
			}
		}
	}
}

let makeFrontConsumer: (front: Front) => FrontConsumer;

/** A front's logical broadcast: a consumer handle whose tracks follow the front's route. */
class FrontConsumer extends broadcast.Consumer {
	#front: Front;

	private constructor(front: Front, state?: never) {
		super(state);
		this.#front = front;
		const view = wireOf(this);
		const routed: BroadcastWire = {
			...view,
			datagrams: (name) => front.datagrams(name),
			liveDatagrams: (name, follow) => front.liveDatagrams(name, follow),
			publishesTrack: (name) => front.publishesTrack(name),
			tracks: view.tracks,
			lister: view.lister,
			subscribe: (name, options, audience) => front.subscribe(name, options, false, audience),
			resolveTrackInfo: (name, hold, read) => front.resolveTrackInfo(name, hold, read),
			largest: (name, timescale) => front.largest(name, false, timescale),
			cached: (name) => front.cached(name),
			fetchGroup: (name, key, options) => front.fetchGroup(name, key, options),
		};
		// Each route's source decides which copy a metadata reader gets; the front keeps the two
		// apart either way. Both copies claim the same properties, so info is asked once.
		const meta: BroadcastWire = {
			...routed,
			subscribe: (name, options, audience) => front.subscribe(name, options, true, audience),
			largest: (name) => front.largest(name, true),
			fetchGroup: (name, key, options) => front.fetchGroup(name, key, options, true),
		};
		// Read from the serving source when asked, since the route may change and none serves yet.
		const serving = (wire: BroadcastWire): BroadcastWire =>
			Object.defineProperties(wire, {
				localDatagrams: { get: () => front.localDatagrams, enumerable: true },
				distinguishesKinds: { get: () => front.distinguishesKinds, enumerable: true },
			});
		serving(meta);
		registerWire(this, serving({ ...routed, meta: () => meta }));
	}

	static {
		makeFrontConsumer = (front) => new FrontConsumer(front);
	}

	// Preserve the subclass, and the front behind it, when a handle is shared.
	override clone(): FrontConsumer {
		return new FrontConsumer(this.#front, this.shareState());
	}
}

/** The runs of `held` inside `[start, end)`. */
function runsIn(held: Delivered, start: bigint, end: bigint): Run[] {
	const runs: Run[] = [];
	let at = start;
	for (const gap of held.gaps(start, end)) {
		if (gap.start > at) runs.push({ start: at, end: gap.start });
		at = gap.end;
	}
	if (at < end) runs.push({ start: at, end });
	return runs;
}

/**
 * Whether `copy` is of `serving`'s route, did not fail, and was asked for group `key`. Mirrors the
 * Rust `Copy::asked_for`.
 */
function copyAskedFor(copy: Copy, serving: Copy, key: bigint): boolean {
	return (
		!(copy.done instanceof Error) &&
		copy.source.from.closed === serving.source.from.closed &&
		(copy.floor ?? 0n) <= key &&
		key < (copyEnd(copy) ?? UNBOUNDED)
	);
}

/** The parts of `[start, end)` under `copy`'s bound that its publisher skipped. */
function copySkips(copy: Copy, start: bigint, end: bigint): Run[] {
	const bound = copyEnd(copy);
	const to = bound === undefined ? end : min(end, bound);
	return start < to ? hooks.skippedIn(copy.sub, start, to) : [];
}
