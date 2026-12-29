import { Duration, type Instant, now, sleep, yieldNow } from "@moq/clock";
import { type Dispose, type Getter, Once, race, Signal } from "@moq/signals";
import { affected, RouteCursor } from "../advertisements.ts";
import type { Grant } from "../auth.ts";
import { Gate } from "../auth_gate.ts";
import type { AuthSession } from "../auth_session.ts";
import { enforceGrant } from "../auth_session.ts";
import { changes, members } from "../auth_tally.ts";
import type { Audience } from "../bandwidth.ts";
import type * as broadcast from "../broadcast.ts";
import { statsOf } from "../connection/stats.ts";
import type { WebTransportLike } from "../connection/transport.ts";
import { Withdrawal } from "../connection/withdrawal.ts";
import { Counts } from "../cover.ts";
import type * as datagram from "../datagram.ts";
import * as DatagramStream from "../datagram_stream.ts";
import { Runs } from "../drops.ts";
import type { Carried } from "../egress.ts";
import {
	beyondGroup,
	error,
	NotFound,
	ProtocolViolation,
	peerEnded,
	reason,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	servedError,
	sessionClosed,
	TimestampMismatch,
	TooFarBehind,
	unauthorized,
} from "../error.ts";
import type * as group from "../group.ts";
import { Cost, type Hop, routesEqual, type WireRoute } from "../hop.ts";
import type * as Identity from "../identity.ts";
import {
	type DropRun,
	datagramTrackInfo,
	dropHole,
	finalKey,
	type Hole,
	hiddenBelow,
	holeOf,
	hooks,
	insertRun,
	NO_MAX_DELAY,
	presented,
	type Run,
	runGaps,
	sameHole,
	skipHole,
	staleHole,
} from "../internal.ts";
import type { Consumer as OriginConsumer } from "../origin.ts";
import * as Path from "../path.ts";
import { readSize, sendPayload } from "../payload.ts";
import { Priority, type Ranking, sendOrder } from "../priority.ts";
import { concat, encodeVarint, type Reader, type Stream, type StreamVersion, Writer } from "../stream.ts";
import { floorAt, type Timescale, type Timestamp } from "../time.ts";
import type * as track from "../track.ts";
import { untilAborted } from "../util/abort.ts";
import { nextChange } from "../util/change.ts";
import type { Count } from "../util/count.ts";
import { GivenUp } from "../util/given_up.ts";
import { max, min } from "../util/key.ts";
import { Budget } from "../util/yield.ts";
import { isEmpty, liveStart, type Resolved, rangeKey } from "../window.ts";
import { type Advertised, type Advertisements, type FetchOptions, sameIdentity, trackMetaOf, wireOf } from "../wire.ts";
import { type Add, AnnounceInit, AnnounceOk, type AnnounceRequest, encodeAnnounceBroadcast } from "./announce.ts";
import { AnnounceStream } from "./announce_stream.ts";
import { Answer } from "./answer.ts";
import { Datagram as DatagramMessage, type Datagrams, DatagramsInfo, DatagramsUpdate } from "./datagram.ts";
import { DatagramEnd } from "./datagram-end.ts";
import { closeViolation, unsupported } from "./error.ts";
import type { Fetch } from "./fetch.ts";
import { Group as GroupMessage } from "./group.ts";
import { Probe, probeBitrate } from "./probe.ts";
import { ProbeLevel, type Setup, trackResync } from "./setup.ts";
import {
	type Applied,
	type Edge,
	ExactRanges,
	encodeSubscribeResponse,
	givenUp,
	groupPolicy,
	keepsLater,
	LiveRanges,
	legacyStart,
	placedAt,
	policyOf,
	positionFrames,
	positionStops,
	rangeBounds,
	rangesOf,
	requestedPlaced,
	requestedRange,
	requestedRanges,
	type Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	SubscribeOk,
	type SubscribeResponse,
	SubscribeStart,
	SubscribeUpdate,
	spanBetween,
	subscriptionPolicy,
	type WireRange,
} from "./subscribe.ts";
import { TrackInfo as TrackInfoMessage, type Track as TrackMessage } from "./track.ts";
import { encodeTracksEvent, type Tracks as TracksMessage, type TracksEvent as TracksMessageEvent } from "./tracks.ts";
import {
	hasAnnounceId,
	hasAnnounceOk,
	hasCompression,
	hasDatagrams,
	hasDatagramTracks,
	hasGroupEnd,
	hasLargest,
	hasLengthFirst,
	hasProbeRtt,
	hasRanges,
	hasReliableReset,
	hasRouteCost,
	hasRoutes,
	hasSkip,
	hasTrackStream,
	keepsSubscribeOpen,
	resolvesStart,
	Version,
	waitsForSubscriberFin,
	wireTimescale,
} from "./version.ts";

const PROBE_INTERVAL = 100; // ms
const PROBE_MAX_AGE = 10_000; // ms
const PROBE_MAX_DELTA = 0.25;
const PROBE_RTT_DELTA = 0.25;
const datagramBudget = new Budget();
// Shared by every subscription's decoding of its updates.
const updateBudget = new Budget();
// Shared by every subscription's walk of what a lowered start owes before lite-07.
const replayBudget = new Budget();

/** Map a signed delta to an unsigned zigzag varint value (mirrors Rust `varint::zigzag`). */
function zigzag(delta: bigint): bigint {
	return delta >= 0n ? delta << 1n : (-delta << 1n) - 1n;
}

// The track a SUBSCRIBE reads: a metadata subscription reads the copy kept apart for it where the
// broadcast keeps one, so no payload crosses a hop for it.
function subscribed(front: broadcast.Consumer, msg: Subscribe): track.Consumer {
	return msg.meta ? trackMetaOf(msg.track, front) : front.track(msg.track);
}

/**
 * A frame's fields ahead of its payload, built in memory for one write: a stream write is far
 * costlier than a varint, and a backlog pays it for every frame. The timestamp `delta` is present
 * when the track is stamped, and `inflated` when the frame was decompressed. Lite-07 leads with the
 * size plus one, leaving 0 for GROUP_END, and carries each delta unsigned, since a group's
 * timestamps never decrease, omitting frame 0's (`implicit`): a group starts at its first frame.
 * Before lite-07 every delta is zigzagged and the header ends with the size.
 */
export function frameHeader(
	version: StreamVersion,
	delta: bigint | undefined,
	inflated: number | undefined,
	size: number,
	lengthFirst: boolean,
	implicit: boolean,
) {
	const parts: Uint8Array[] = [];
	if (lengthFirst) parts.push(encodeVarint(size + 1, version));
	if (delta !== undefined) {
		// Lite-07 carries unsigned deltas and places frame 0 at the group's start.
		if (lengthFirst && (delta < 0n || (implicit && delta !== 0n))) throw new TimestampMismatch();
		if (!(lengthFirst && implicit)) parts.push(encodeVarint(lengthFirst ? delta : zigzag(delta), version));
	}
	if (inflated !== undefined) parts.push(encodeVarint(inflated, version));
	if (!lengthFirst) parts.push(encodeVarint(size, version));
	return concat(parts);
}

/**
 * Lite-07 GROUP_END, after a finished group's last frame: a zero `Payload Length`, where a frame
 * would start, then the group's exclusive `end` as a delta from `base`: the last timestamp the
 * stream carried, or the group's start when it carried none. A finished group's end is at or
 * above both, so an `end` below `base` throws {@link TimestampMismatch}.
 */
function groupEnd(version: StreamVersion, end: bigint, base: bigint): Uint8Array {
	if (end < base) throw new TimestampMismatch();
	return concat([encodeVarint(0, version), encodeVarint(end - base, version)]);
}

/** How a lite hop stamps a track's frames and datagrams. */
interface Stamp {
	/**
	 * The wire timescale TRACK_INFO declared (see `wireTimescale`), or undefined for a datagram on a
	 * scale-less lite-07 track, whose timestamp goes out as a bare number.
	 */
	timescale?: Timescale;
}

/**
 * How `version` stamps a track with `info`, or undefined when its frames carry no timestamps:
 * before lite-05, and on a scale-less lite-07 track, whose frame's time is its group's start (its
 * datagrams go out bare). Lite-05/06 declare milliseconds for a scale-less track, whose frames
 * carry 0.
 */
function stamping(version: Version, info: { timescale?: Timescale | null }): Stamp | undefined {
	const wire = wireTimescale(version, info.timescale);
	if (wire === undefined) return undefined;
	return { timescale: wire };
}

/**
 * A frame or datagram's `timestamp` as its raw wire value. A scale-less track's carries no time: on
 * lite-05/06, which declare it milliseconds, it goes out as 0, since a wide key would overflow a
 * zigzag delta and receivers drop it; a lite-07 datagram's goes out bare. Mirrors the Rust
 * `Stamp::wire`.
 */
function wireTime(timestamp: Timestamp, stamp: Stamp): bigint {
	if (timestamp.scale === undefined) return stamp.timescale === undefined ? BigInt(timestamp.value) : 0n;
	// A timed timestamp on a track declared scale-less: the model never writes one.
	if (stamp.timescale === undefined) throw new TimestampMismatch();
	return BigInt(floorAt(timestamp, stamp.timescale));
}

/**
 * Settles once the peer acknowledged everything written before the FIN, or the stream failed.
 * Closing the session sooner would discard bytes still in flight.
 */
function acknowledged(writer: Writer): Promise<void> {
	return writer.closed.catch(() => {});
}

/**
 * Lite-07: whether a Group Stream this side just reset still accounts for its group, `held` once
 * a reset delivers its whole header. A reset of this side's delivers the held header, which does.
 * A STOP_SENDING owes a drop only when it evicted the stream before the peer acknowledged the
 * header, since the subscriber may never have read which group it carried; any other the
 * subscriber sent knowing the group, or wanting none of it. Mirrors the Rust `accounts`.
 */
async function accounts(stream: Writer, held: boolean): Promise<boolean> {
	const stop = stream.stopped;
	if (stop === undefined) return held;
	return stop !== StreamCode.Evicted || (await stream.heldAcknowledged());
}

// The TRACK_INFO a TRACK stream, or a listing's TRACKS_ADD, answers for a track.
/** A listing event as TRACKS carries it: an added track's info as its kind's request would answer. */
function tracksEvent(event: import("../listing.ts").TracksUpdate, version: Version): TracksMessageEvent {
	if (event.kind !== "added") return event;
	if (event.type === "datagrams")
		return { kind: "added", name: event.name, type: "datagrams", info: new DatagramsInfo(event.info) };
	return { kind: "added", name: event.name, type: "track", info: trackInfoMessage(event.info, version) };
}

function trackInfoMessage(info: track.Info, version: Version): TrackInfoMessage {
	return new TrackInfoMessage({
		priority: info.priority,
		refresh: info.refresh.ratio ?? undefined,
		refreshInterval: info.refresh.interval?.asMillis(),
		// Publisher Max Age: the publisher's staleness bound, advertised so relays re-serve
		// with the same bound.
		maxAge: info.maxAge?.asMillis(),
		// `#serveGroup` emits each frame converted to it.
		timescale: info.timescale ?? undefined,
		// An older peer is served the frames inflated.
		compress: hasCompression(version) && info.compression === "deflate",
	});
}

/** A track's cached TRACK_INFO, and the request behind it while requesters hold it. */
interface TrackInfoEntry {
	/** `undefined` when the broadcast has no track of the name. */
	info: Promise<TrackInfoMessage | undefined>;
	/** The requesters holding the request: open TRACK streams. */
	holders: number;
	/** Lets the request go once its last holder leaves, abandoning it if still unanswered. */
	release: AbortController;
}

/** What {@link Publisher.openGroup} and {@link Publisher.serveGroup} need to serve one group. */
interface RunGroup {
	/** The subscription ID. */
	sub: bigint;

	/** The group to serve. */
	group: group.Consumer;
	/** Why to stop writing {@link group}, watched while it is served. */
	givenUp: GivenUp;

	/** How every frame is stamped, or undefined to send no timestamps. */
	stamp: Stamp | undefined;
	/** Whether to serve stored slices with their declared plain sizes. */
	compress: boolean;
	/**
	 * Whether the subscriber asked for each frame's header alone (lite-07 `Meta`): its FRAME names
	 * the plain size, and no payload follows it, so a compressed frame is never inflated to send it.
	 */
	meta: boolean;

	/** The subscription's ranking, which this stream joins for as long as it runs. */
	priority: Pick<Priority, "reserve" | "add" | "remove">;
	/** The track the group is of, unless only its frames' headers are sent, which carry no media to fall behind. */
	carried?: Carried;
	/** Lite-07: the group's own ranking within {@link priority}, by the ranges still wanting it. */
	ranking?: Ranking;

	/** Settles when the subscriber leaves, dropping a group still queued for a stream slot. */
	unsubscribed: Promise<void>;

	/** First frame to send; anything below it was excluded by the subscription. */
	start: number;

	/** Last frame to send (inclusive), or undefined for the rest of the group. */
	end?: number;

	/**
	 * Lite-07: where each group a range ends partway through stops, by group (see
	 * {@link FrameBounds.stops}). The stream parks there with the stream open, and sends the rest
	 * on it once an update moves the end. `ended` settles once the subscription's run ends, which
	 * resets a parked stream: no update will move its stop any more.
	 */
	stops?: { at: Getter<ReadonlyMap<bigint, number>>; ended: Promise<void> };

	/**
	 * Lite-07: called as the stream buffers GROUP_END with the group's end, so the starts inside
	 * the group's span are accounted for.
	 */
	ended?: (end: bigint) => void;

	/**
	 * Lite-07: called when a reset after GROUP_END was buffered accounts for the group, with the
	 * starts inside its span: the reset may cut the GROUP_END, so they are named again.
	 */
	cut?: (start: bigint, end: bigint) => void;

	/**
	 * Lite-07: called when a reset before any GROUP_END accounts for the group, once the group
	 * finishes whole, with the starts inside its span: no stream told them, so the ones nothing
	 * named yet are skipped.
	 */
	unended?: (start: bigint, end: bigint) => void;

	/**
	 * Lite-07: called as the stream resets, before waiting on whether the reset accounts for the
	 * group, so a failure names the budget it had then rather than one an update widened meanwhile.
	 */
	resetting?: () => void;
}

/**
 * The frame bounds a subscription placed on its start and end group, as they stand
 * after any SUBSCRIBE_UPDATE.
 *
 * Only the two named groups are qualified; the group range itself lives on the
 * subscriber's read cursor (see {@link frameRange}).
 */
type FrameBounds = {
	/** The group {@link startFrame} qualifies, if the subscription named one. */
	startGroup?: bigint;
	/** First frame to send within {@link startGroup}; every other group starts at 0. */
	startFrame: number;
	/** The group {@link endFrame} qualifies, if the subscription named one. */
	endGroup?: bigint;
	/** Last frame (inclusive) to send within {@link endGroup}; every other group runs to its end. */
	endFrame?: number;
	/**
	 * Lite-07: the first frame of each group a range starts partway through (see
	 * {@link positionFrames}), in place of {@link startFrame}. Undefined on older wires.
	 */
	starts?: ReadonlyMap<bigint, number>;
	/**
	 * Lite-07: the frame each group a range ends partway through stops before (see
	 * {@link positionStops}), which a group already streaming follows as an update or a range
	 * placed since moves it.
	 */
	stops: Signal<ReadonlyMap<bigint, number>>;
};

/** Whether two frame-end tables hold the same stops. */
function sameStops(a: ReadonlyMap<bigint, number>, b: ReadonlyMap<bigint, number>): boolean {
	if (a.size !== b.size) return false;
	for (const [group, frame] of a) if (b.get(group) !== frame) return false;
	return true;
}

/**
 * The frames of `key` a subscription asked for, as a start index and an inclusive end.
 *
 * The frame bounds qualify the start and end group only; every other group is served whole.
 * Which groups are served at all is the serving subscriber's ranges and floor,
 * applied when a group is popped rather than re-checked here.
 *
 * The serving loop calls this synchronously after the pop, before any SUBSCRIBE_UPDATE can
 * change `bounds`. Nothing downstream trims the frame range: it is a wire request,
 * deliberately decoupled from the receiver's local read cursor.
 */
function frameRange(bounds: FrameBounds, key: bigint): { start: number; end?: number } {
	return {
		start: (bounds.starts ? bounds.starts.get(key) : bounds.startGroup === key ? bounds.startFrame : 0) ?? 0,
		end: bounds.endGroup === key ? bounds.endFrame : undefined,
	};
}

/**
 * The group and the frames of it a lite-07 `msg` asks for, exclusive of `limit`, if it asks for
 * nothing else. One continuing another subscription leaves the groups both cover to whichever sends
 * them first, which only a subscription tracks. Mirrors the Rust `slice`.
 */
function sliceOf(version: Version, msg: Subscribe): { key: bigint; start: number; limit: number } | undefined {
	if (!hasRanges(version) || msg.continues !== undefined || msg.ranges?.length !== 1) return undefined;
	const { start, end } = msg.ranges[0];
	if (start?.absolute === undefined || end?.absolute !== start.absolute) return undefined;
	const [from, limit] = [start.frame ?? 0, end.frame ?? 0];
	return from < limit ? { key: start.absolute, start: from, limit } : undefined;
}

/** What the serving loop takes from the subscribe stream instead of serving a group. */
type Control =
	/**
	 * The peer re-stated the subscription: priority, ordering, latency, and its ranges, with the
	 * Range IDs it retired and added on lite-07.
	 */
	| { kind: "update"; update: SubscribeUpdate; applied: Applied }
	/**
	 * Lite-07: the peer cleanly FIN'd its send half (no further updates; deliver every requested
	 * range and close cleanly once accounted for).
	 */
	| { kind: "fin" }
	/** The peer FIN'd (pre-lite-07), or our own half went away. Either way there is nobody left to serve. */
	| { kind: "done" }
	/** The stream failed; the subscription goes down with it. */
	| { kind: "error"; error: Error };

type SubscriptionControlOptions = {
	quic: WebTransportLike;
	reader: Reader;
	writer: Writer;
	version: Version;
	/** The SUBSCRIBE's ranges, which each lite-07 update edits. */
	live: LiveRanges;
	/** A read of `reader` still out, which decoding waits for. */
	reading?: Promise<unknown>;
	/** Apply an update, with the ranges it retired and added by Range ID on lite-07. */
	apply: (update: SubscribeUpdate, applied: Applied) => void;
};

/**
 * The subscribe stream's control half, decoded ahead of the serving loop.
 *
 * Decoding runs on its own and publishes each full subscription update immediately, so a
 * blocked response write cannot delay re-ranking streams already in flight. It separately
 * stores only the latest range state for the serving loop, which owns the local track cursor
 * and frame bounds. That keeps a group pop and its frame-range snapshot one indivisible step.
 *
 * Reading ahead makes control-first ordering hold for a burst. Coalescing bounds memory while
 * preserving the newest state decoded before the next group pop. The Rust publisher gets the
 * same ordering from `poll_decode_maybe`, which decodes straight out of the reader's buffer;
 * nothing here can decode synchronously, so it reads ahead instead.
 */
class SubscriptionControls {
	#writer: Writer;
	#live: LiveRanges;
	// The latest update the loop has yet to take, with every edit since the last one it took: a
	// range added then retired before then was never live, so it is in neither.
	#update?: {
		update: SubscribeUpdate;
		retired: bigint[];
		added: Map<bigint, WireRange>;
		retuned: Map<bigint, WireRange>;
	};
	// Sticky, first one wins: null once the stream is over, an Error once it failed.
	#end?: Error | null;
	// Lite-07: the subscriber cleanly FIN'd its send half (no further updates).
	#peerFin = false;
	#finTaken = false;
	#ended: Promise<Error | null>;
	#resolveEnd!: (end: Error | null) => void;
	#changed = new Signal(0);

	/** Settles once decoding stops, so teardown can wait for it rather than leaving it running. */
	readonly decoding: Promise<void>;

	constructor(options: SubscriptionControlOptions) {
		const { writer, live } = options;
		this.#writer = writer;
		this.#live = live;
		this.#ended = new Promise((resolve) => {
			this.#resolveEnd = resolve;
		});
		this.decoding = this.#decode(options);
		// Our own half going away ends the loop too, and has to reach it the same way: the
		// loop looks at nothing else.
		void writer.closed.then(
			() => this.#finish(null),
			(err: unknown) => this.#finish(error(err)),
		);
	}

	/** The next control to apply, or undefined while the peer is quiet. */
	take(): Control | undefined {
		const update = this.#update;
		this.#update = undefined;
		// An update decoded before the stream ended still applies before the sticky end.
		if (update)
			return {
				kind: "update",
				update: update.update,
				applied: { retired: update.retired, added: [...update.added], retuned: [...update.retuned] },
			};
		if (this.#peerFin && !this.#finTaken) {
			this.#finTaken = true;
			return { kind: "fin" };
		}
		if (this.#end === undefined) return undefined;
		return this.#end === null ? { kind: "done" } : { kind: "error", error: this.#end };
	}

	/**
	 * Where each live Range ID sits among the track model's ranges, which hold them in Range ID
	 * order. The decoder applies each update to the model as it decodes it, ahead of {@link take},
	 * so this rather than the last control taken is what indexes the model. Costs every range.
	 */
	positions(): Map<bigint, number> {
		return new Map(this.#live.ids().map((id, index) => [id, index]));
	}

	/** Whether the track model holds Range ID `id`, as {@link positions} would index it. */
	holds(id: bigint): boolean {
		return this.#live.get(id) !== undefined;
	}

	/** The live range with Range ID `id`, as the subscriber asked it. */
	range(id: bigint): WireRange | undefined {
		return this.#live.get(id);
	}

	/** Whether {@link take} has a control to answer with now. */
	pending(): boolean {
		return this.#update !== undefined || (this.#peerFin && !this.#finTaken) || this.#end !== undefined;
	}

	/** Whether the subscriber cleanly FIN'd its send half (lite-07). */
	get peerFin(): boolean {
		return this.#peerFin;
	}

	/** Calls `fn` once {@link take} may answer differently. */
	changed(fn: () => void): Dispose {
		return this.#changed.changed(fn);
	}

	/** Returns false when peer departure supersedes a blocked response write. */
	async response(pending: Promise<void>): Promise<boolean> {
		// `#ended` lives as long as the stream, so it is raced as-is rather than mapped per call.
		const result = await race([
			pending.then(
				() => ({ kind: "sent" }) as const,
				(err: unknown) => ({ kind: "error", error: error(err) }) as const,
			),
			this.#ended,
		]);

		if (result !== null && !(result instanceof Error)) {
			if (result.kind === "sent") return true;
			throw result.error;
		}

		// The race leaves the blocked encode running, so reset the writable half too.
		this.#writer.reset(result ?? new StreamError(StreamCode.Cancel, { message: "cancel" }));
		if (result) throw result;
		return false;
	}

	/** Settles once the stream is over: `null` when it ended cleanly, or the failure. */
	get ended(): Promise<Error | null> {
		return this.#ended;
	}

	#finish(end: Error | null) {
		if (this.#end !== undefined) return;
		this.#end = end;
		this.#resolveEnd(end);
		this.#changed.update((value) => value + 1);
	}

	async #decode({ reader, version, live, apply, quic, reading }: SubscriptionControlOptions) {
		try {
			// A failed read fails the next one too.
			await reading?.catch(() => {});
			// Runs until the peer's half ends, even past our own FIN: a lite-05+ publisher waits
			// for that end, and every other teardown stops the reader.
			for (;;) {
				const yielded = updateBudget.poll();
				if (yielded !== undefined) await yielded;
				const update = await SubscribeUpdate.decodeMaybe(reader, version);
				if (!update) break;
				// Each lite-07 update edits the live ranges, which only the stream's history names.
				const edit = live.apply(update);
				// Lite-07 carries a priority and order per range, which rank each group by the ranges
				// wanting it (see `groupPolicy`). The subscription's as a whole still ranks a group no range
				// wants, and is what a copy asks upstream.
				if (hasRanges(version)) Object.assign(update, subscriptionPolicy(live.ranges()));
				apply(update, edit);
				// The latest one replaces any the loop has yet to take, its edit folded in.
				const pending = this.#update ?? {
					update,
					retired: [] as bigint[],
					added: new Map<bigint, WireRange>(),
					retuned: new Map<bigint, WireRange>(),
				};
				pending.update = update;
				for (const id of edit.retired) {
					pending.retuned.delete(id);
					if (!pending.added.delete(id)) pending.retired.push(id);
				}
				// A later retune of a range this added is that range added as it now reads, and one
				// of a range this retuned replaces that retune. Mirrors the Rust `Applied::then`.
				for (const [id, range] of edit.retuned) {
					if (pending.added.has(id)) pending.added.set(id, range);
					else pending.retuned.set(id, range);
				}
				for (const [id, range] of edit.added) pending.added.set(id, range);
				this.#update = pending;
				this.#changed.update((value) => value + 1);
			}
		} catch (err: unknown) {
			closeViolation(quic, err);
			this.#finish(error(err));
			return;
		}
		if (keepsSubscribeOpen(version)) {
			this.#peerFin = true;
			this.#changed.update((value) => value + 1);
			return;
		}
		this.#finish(null);
	}
}

/**
 * A subscription's requested ranges by Range ID, as the model holds them, with the bounds the read
 * cursor takes from them counted, so an edit moves them in what it costs. Mirrors the Rust
 * `Requested`.
 */
class Requested {
	#ranges = new Map<bigint, WireRange>();
	// The groups the ranges start at, and how many count back from the latest group instead.
	#starts = new Counts<bigint>();
	#unnamed = 0;
	// The exclusive groups the ranges end before, and how many have no such end.
	#ends = new Counts<bigint>();
	#unbounded = 0;
	// See `held`.
	#held: number | undefined;

	/** The ranges a SUBSCRIBE carried, by position. */
	constructor(ranges: readonly WireRange[]) {
		for (const [id, range] of ranges.entries()) this.insert(BigInt(id), range);
	}

	get(id: bigint): WireRange | undefined {
		return this.#ranges.get(id);
	}

	/** Placement keys in the same order as values(). */
	keys(): IterableIterator<bigint> {
		return this.#ranges.keys();
	}

	/** Every live range. */
	values(): IterableIterator<WireRange> {
		return this.#ranges.values();
	}

	/**
	 * The narrowest max age in milliseconds a live join among the ranges asks, undefined when none
	 * limits it. Mirrors the Rust `Subscription::narrowest`.
	 */
	narrowest(): number | undefined {
		let narrowest: number | undefined;
		for (const range of this.#ranges.values()) {
			const max = range.start?.live?.max ?? range.start?.joined?.max;
			if (typeof max === "number" && max < NO_MAX_DELAY) narrowest = Math.min(narrowest ?? max, max);
		}
		return narrowest;
	}

	/**
	 * The narrowest max age in milliseconds asked since every drop given up was last read, undefined
	 * for no limit. A drop is held for delivery to resolve or for the first SUBSCRIBE_START, and read
	 * only once the live join it falls to is placed, so an unjudged `OLD` names no wider: a widening
	 * meanwhile never judged it. Mirrors the Rust `Ranges::held_narrowest`.
	 */
	get held(): number | undefined {
		return this.#held;
	}

	/** Take `maxAge`, by default the {@link narrowest} asked now, into {@link held}. */
	hold(maxAge: number | undefined = this.narrowest()): void {
		this.#held = narrower(this.#held, maxAge);
	}

	/** Every drop so far was read, so what bound them caps no later one. */
	release(): void {
		this.#held = undefined;
	}

	/** Hold `range` as Range ID `id`, replacing any it held. */
	insert(id: bigint, range: WireRange): void {
		this.remove(id);
		this.#count(range, true);
		this.#ranges.set(id, range);
	}

	remove(id: bigint): void {
		const range = this.#ranges.get(id);
		if (range === undefined) return;
		this.#count(range, false);
		this.#ranges.delete(id);
	}

	#count(range: WireRange, add: boolean): void {
		const [from, to] = rangeBounds(range);
		if (from === undefined) this.#unnamed += add ? 1 : -1;
		else if (add) this.#starts.add(from);
		else this.#starts.remove(from);
		if (to === undefined) this.#unbounded += add ? 1 : -1;
		else if (add) this.#ends.add(to);
		else this.#ends.remove(to);
	}

	/** The lowest group the ranges start at, undefined unless each names its start; see {@link spanOf}. */
	start(): bigint | undefined {
		return this.#unnamed > 0 ? undefined : this.#starts.first();
	}

	/** The exclusive end past every range, undefined when one has no such end; see {@link spanOf}. */
	end(): bigint | undefined {
		return this.#unbounded > 0 ? undefined : this.#ends.last();
	}
}

/**
 * Lite-07 ranges whose time starts, live joins, or time ends may still resolve, by Range ID, each
 * due once the latest group reaches the lowest start that could resolve it. Mirrors the Rust
 * `Unpinned`.
 */
class Unpinned {
	#due = new Map<bigint, bigint>();
	#byDue = new Map<bigint, Set<bigint>>();
	#dues = new Counts<bigint>();

	/** Hold range `id` until `due`, or let it go for undefined. */
	insert(id: bigint, due: bigint | undefined): void {
		this.remove(id);
		if (due === undefined) return;
		this.#due.set(id, due);
		let ids = this.#byDue.get(due);
		if (!ids) {
			ids = new Set();
			this.#byDue.set(due, ids);
			this.#dues.add(due);
		}
		ids.add(id);
	}

	remove(id: bigint): void {
		const due = this.#due.get(id);
		if (due === undefined) return;
		this.#due.delete(id);
		const ids = this.#byDue.get(due);
		ids?.delete(id);
		if (ids?.size === 0) {
			this.#byDue.delete(due);
			this.#dues.remove(due);
		}
	}

	/** The ranges due once the latest group starts at `latest`. */
	due(latest: bigint): bigint[] {
		return this.#dues.through(latest).flatMap((due) => [...(this.#byDue.get(due) ?? [])]);
	}
}

/**
 * The lowest latest group start that could resolve `range`'s time start, unless `started`, then
 * its time end. Undefined once neither can move. A live join is never pinned: as a time start its
 * groups would turn from live ones that expire past its max into history, and the model already
 * keeps it placed by its Range ID. Mirrors the Rust `due`.
 */
function due(range: WireRange, started: boolean): bigint | undefined {
	if (range.start?.live !== undefined || range.start?.joined !== undefined || isEmpty(requestedRange(range)))
		return undefined;
	if (!started && range.start !== undefined && range.start.absolute === undefined) return 0n;
	if (range.end?.time !== undefined) return range.end.time + 1n;
	return undefined;
}

// Whether `range` starts partway through its group: a Position start, or a placed join's.
function framed(range: WireRange): boolean {
	const start = range.start?.joined ?? range.start;
	return start?.absolute !== undefined && !!start.frame;
}

// `entry`, a range this subscription already held, resolved as it was: a range resolves once, so
// an update that leaves it live never looks a time start up again in newer holdings. A live join
// stays as asked (see `due`). A start reaching back to the oldest group held stays as it was, since
// an absolute start would turn it into a floor the subscriber never named.
function pin(asked: WireRange, resolved: Resolved | undefined): WireRange {
	if (!resolved) return asked;
	const range = { ...asked };
	if (resolved.floored && range.start?.absolute === undefined) range.start = { absolute: resolved.start };
	// An end resolves once it settles; until then it is reported open.
	if (range.end?.time !== undefined && resolved.end !== undefined) range.end = { absolute: resolved.end };
	return range;
}

// `current`, a held range, at the policy a retune `asked` for, and a live join at its new max.
function retunedRange(current: WireRange, asked: WireRange): WireRange {
	const range: WireRange = { ...current, priority: asked.priority, order: asked.order };
	// `null` is no limit, so pick the anchor before reading its max.
	const join = asked.start?.live ?? asked.start?.joined;
	if (join === undefined) return range;
	if (range.start?.live) range.start = { live: { ...range.start.live, max: join.max } };
	else if (range.start?.joined) range.start = { joined: { ...range.start.joined, max: join.max } };
	return range;
}

/** A live join's max in milliseconds, and the exclusive end of its range, undefined for none. */
interface AskedJoin {
	max: number;
	end: bigint | undefined;
}

/** A lite-07 range still waiting for its SUBSCRIBE_START, as it was asked. Mirrors the Rust `Unstarted`. */
interface Asked {
	/**
	 * It starts with a live join not yet placed, which starts at the history this hop vouches for
	 * from where it is placed, whatever its max, in milliseconds: delivery names the groups the max
	 * expired as old.
	 */
	joins: AskedJoin | undefined;
	/**
	 * It starts with a live join already placed, with its max in milliseconds, which starts there
	 * wherever delivery does: delivery names the groups from there that expired as old, and those
	 * skipped as skipped.
	 */
	joined: AskedJoin | undefined;
	/** It follows the live edge, starting with a live join or ending at none, so its answer waits until this hop knows the largest position. */
	live: boolean;
	/** It starts at the oldest group, which places it at group 0 on a track with none yet. */
	oldest: boolean;
	/**
	 * The time from which a time range names its misses. An absolute start is one too, placed at
	 * its exact group, as the Rust `Start::Time` it maps to, so a bounded one is history.
	 */
	time: bigint | undefined;
}

function asked(range: WireRange): Asked {
	const live = range.start?.live !== undefined || range.end === undefined;
	const time = range.start?.time ?? (range.start?.joined === undefined ? range.start?.absolute : undefined);
	const bound = (join: { max?: number | null } | undefined) =>
		join && { max: typeof join.max === "number" ? join.max : NO_MAX_DELAY, end: rangeBounds(range)[1] };
	return {
		joins: bound(range.start?.live),
		joined: bound(range.start?.joined),
		live,
		oldest: range.start === undefined,
		time,
	};
}

/**
 * What places a lite-07 range on the copy a subscription reads, which decides where it starts:
 * the track's own publisher (`source`), a relay's copy placing each range only where its upstream
 * would (`upstream`, with where its feed starts, polled once per batch), or any other copy placing
 * ranges from whatever groups it holds (`held`). Mirrors the Rust `Placer`.
 */
type Placer = { kind: "source" } | { kind: "upstream"; feed: bigint | "pending" | undefined } | { kind: "held" };

/**
 * Where delivery starts, as a lite-07 range being answered sees it: `resolving` now with the range
 * in view, so it passed every group held below it that it can't serve, or `started` before the
 * range was asked, which may still reach below it. Mirrors the Rust `DeliveryStart`.
 */
interface DeliveryStart {
	kind: "resolving" | "started";
	at: bigint;
}

/**
 * What the subscribe stream has said of where delivery starts. Mirrors the Rust `Answer`, with
 * lite-07's per-range answers kept beside it as the ranges still `unstarted`.
 *
 * - `legacy`: lite-03/04 send no SUBSCRIBE_START, and so no drops either.
 * - `waiting`: lite-05/06, whose one START is the first message and names where delivery starts for
 *   good, so the `first` servable group and the edge seen before it was popped wait for the source to
 *   say where its feed starts. The groups given up meanwhile are named once the start is.
 * - `started`: lite-05/06, delivery starts at `from`.
 * - `unresolved`: lite-07, where delivery starts is not known yet. Groups are served meanwhile, the
 *   lowest at `served`, which delivery starts at or below, so a range waiting on its start holds back
 *   no other's. The groups given up meanwhile are named once delivery resolves.
 * - `withheld`: lite-07, delivery starts at `from`, but no range is answered yet, as one following an
 *   edge this hop does not know leaves it: the drops given up since go out after the first START.
 * - `answered`: lite-07, a range is answered, so drops go out as they are given up.
 */
/** The narrower of two max ages in milliseconds, undefined being no limit. */
function narrower(a: number | undefined, b: number | undefined): number | undefined {
	if (a === undefined) return b;
	if (b === undefined) return a;
	return Math.min(a, b);
}

// A stream reset before the first START borrows the budget of the held drops.
type QueuedHole = Hole | { reason: "held-old" };
type QueuedDrop = Run & QueuedHole;

type StartAnswer =
	| { kind: "legacy" }
	| {
			kind: "waiting";
			first?: { group: group.Consumer; largest: track.Position | undefined };
			skipped: Runs<QueuedDrop>;
	  }
	| { kind: "started"; from: bigint }
	| { kind: "unresolved"; served?: bigint; skipped: Runs<QueuedDrop> }
	| { kind: "withheld"; from: bigint; held: [bigint, bigint, QueuedHole][] }
	| { kind: "answered"; from: bigint };

/** Runs given up but not sent yet, merging neighbours one message can name. */
function queuedDrops(): Runs<QueuedDrop> {
	return new Runs((a, b) =>
		a.reason === "held-old" || b.reason === "held-old" ? a.reason === b.reason : sameHole(a, b),
	);
}

/** What `version` has said of where delivery starts before anything resolved it. */
function startAnswer(version: Version): StartAnswer {
	if (!hasTrackStream(version)) return { kind: "legacy" };
	const skipped = queuedDrops();
	return hasRanges(version) ? { kind: "unresolved", skipped } : { kind: "waiting", skipped };
}

/** Where delivery starts once `answer` resolved it. */
function answerFrom(answer: StartAnswer): bigint | undefined {
	return answer.kind === "started" || answer.kind === "withheld" || answer.kind === "answered"
		? answer.from
		: undefined;
}

// The later of two locations, either of which may be unknown.
function newer(a: track.Position | undefined, b: track.Position | undefined): track.Position | undefined {
	if (!a || !b) return a ?? b;
	return b.group > a.group || (b.group === a.group && b.frame > a.frame) ? b : a;
}

// Register both readiness sources in the same turn after the caller observed neither ready.
// The winner disposes both registrations, so an idle subscription accumulates nothing no
// matter how many times it wakes.
function waitForSubscription(
	controls: SubscriptionControls,
	subscriber: track.Subscriber,
	drops: Signal<number>,
	extra?: Iterable<Getter<unknown>>,
): Promise<void> {
	return armSubscription(controls, subscriber, drops, extra).woke;
}

// `waitForSubscription`, registered now and awaited later, so a change between the two still wakes
// it. `dispose` drops a registration left unawaited.
function armSubscription(
	controls: SubscriptionControls,
	subscriber: track.Subscriber,
	drops: Signal<number>,
	extra?: Iterable<Getter<unknown>>,
): { woke: Promise<void>; add: (signals: Iterable<Getter<unknown>>) => void; dispose: Dispose } {
	const dispose: Dispose[] = [];
	let settled = false;
	const settle = () => {
		if (settled) return false;
		settled = true;
		for (const close of dispose) close();
		return true;
	};
	let wake!: () => void;
	const woke = new Promise<void>((resolve) => {
		wake = () => {
			if (settle()) resolve();
		};
		dispose.push(controls.changed(wake), hooks.groupChanged(subscriber, wake));
		dispose.push(drops.changed(wake));
		if (extra) for (const signal of extra) dispose.push(signal.changed(wake));
	});
	const add = (signals: Iterable<Getter<unknown>>) => {
		if (settled) return;
		for (const signal of signals) dispose.push(signal.changed(wake));
	};
	return { woke, add, dispose: () => void settle() };
}

/** Resolves once the subscriber's next control (an update, its FIN, or a failure) arrives. */
function waitForControl(controls: SubscriptionControls): Promise<void> {
	return new Promise((resolve) => {
		const dispose = controls.changed(() => {
			dispose();
			resolve();
		});
	});
}

/**
 * The floor of a subscription's read cursor for the wire serving it.
 *
 * Lite-07 has none: its ranges name the group containing a time start, which a floor at the time
 * would cut. Before lite-07 a start names the first group starting at or after it, so the floor
 * is the start the subscription named (or 0 on lite-06), and its max delay decides what above the
 * floor is worth delivering. Mirrors the Rust `Frames::floor`.
 *
 * Pre-06 wires are the exception: their drafts define an absent `Group Start` as the
 * latest group, so say so explicitly rather than letting the budget reach back. Lite-03/04/05
 * carry a `Subscriber Max Age`, but there it is a staleness tolerance only; lite-01/02 additionally get
 * an unbounded budget so nothing is dropped under them (they carry no max age, which decodes as none), which
 * must not read as a request to replay the whole cache on join.
 */
function cursorFloor(version: Version, startGroup: bigint | undefined, latest: bigint | undefined): bigint {
	if (hasRanges(version)) return 0n;
	if (startGroup !== undefined) return startGroup;
	if (resolvesStart(version)) return 0n;
	return latest ?? 0n;
}

/**
 * Where the read cursor stops. A lite-07 range's end only bounds which groups are delivered, which
 * the window already does: newer groups past it still age the ones before it, so it never caps the
 * cursor. An older wire judges only within its one range. Mirrors the Rust `cap`.
 */
function readCap(version: Version, endGroup: bigint | undefined): track.Bound | undefined {
	return hasRanges(version) || endGroup === undefined ? undefined : { included: endGroup };
}

/**
 * Handles publishing broadcasts and managing their lifecycle.
 *
 * @internal
 */
export class Publisher {
	// SUBSCRIBE and DATAGRAMS share one ID space until their requests finish draining.
	#subscriptions = new Set<bigint>();

	#claim(id: bigint) {
		if (this.#subscriptions.has(id)) throw new ProtocolViolation("duplicate Subscribe ID");
		this.#subscriptions.add(id);
	}

	#withdrawal = new Withdrawal();

	// Served SUBSCRIBE, DATAGRAMS, and TRACK requests, from dispatch until they end, which a
	// draining close waits for.
	#owed = new Set<Promise<void>>();

	// The version of the connection.
	readonly version: Version;

	// Per-connection origin appended to outbound Announce hops, so the peer
	// can detect loops and prefer shorter paths. Created by Connection and
	// shared with Subscriber, which can optionally use it to filter out its
	// own announcements.
	readonly hop: Hop;

	#quic: WebTransportLike;

	// Select the transport's current or legacy datagram send API once at setup.
	#datagramWriter?: ReturnType<typeof DatagramStream.datagramWriter>;

	// Originated advertisements this session forwards.
	#advertised: Getter<Advertisements | undefined>;

	#publish?: OriginConsumer;

	// Our grant: only what it lets us publish is announced and served, and a shrink
	// withdraws what it no longer covers. Undefined until the peer answers, and forever on a
	// version without AUTH, which allows everything.
	#grant?: Getter<Grant | undefined>;
	// Holds every incoming request to that grant from dispatch to its end.
	#gate: Gate;

	// Resolves once the tokens this session presented at setup are answered, so nothing is
	// announced before the grant it would be checked against.
	#ready: Promise<void>;
	/** The connection this session serves for, whose allocator counts its subscriptions; see `bandwidth.audience`. */
	#audience?: Audience;

	// Lite-07: answers the prefixes the peer asks for, and its loop once the peer asked.
	#answer?: Answer;
	#answering?: Promise<void>;

	// What the session carries, and our hold there once we announced a broadcast: nothing says when
	// a session replacing this one has announced it too.
	#work?: Count;
	#announced?: Dispose;
	// Ends the PROBE stream being served, if any.
	#replaceProbe?: () => void;

	// TRACK_INFO is immutable per track, so resolve it from the application once
	// (via a throwaway subscribe whose info() resolves when the app calls accept)
	// and reuse it for every later TRACK request of the same track. Keyed by the
	// routing front rather than the path: immutability holds for one broadcast, and a
	// republish puts a different one on the path, so its entries must not be reused.
	// A rejected lookup is evicted so a retry can re-probe.
	#trackInfo = new WeakMap<broadcast.Consumer, Map<string, TrackInfoEntry>>();

	// Lite-05/06: the datagram tracks this session's answered TRACKs hold, read from each
	// answer on, oldest first. The requester reads TRACK_INFO as the publisher accepting the
	// name, but the datagrams flow on the SUBSCRIBE it sends alongside, which can arrive later.
	// That SUBSCRIBE reads from a clone of the hold, keeping its position, rather than from its
	// own arrival, which would lose what was written in between. The requester keeps its TRACK
	// open until the SUBSCRIBE has a response, so the hold outlasts its arrival. A hold is
	// matched by the track it reads, not by name, so one left on a replaced track never stands
	// in for the current one. It is a passive observer: it keeps a position without adding
	// demand, which the SUBSCRIBE adds when it reads the track.
	#heldDatagrams = new Set<datagram.Consumer>();

	/**
	 * Creates a new Publisher instance.
	 * @param quic - The WebTransport session to use
	 * @param version - Negotiated protocol version
	 * @param origin - Hop id shared with the Subscriber
	 * @param publish - The origin whose broadcasts this session serves; omit to publish nothing
	 * @param auth - The union of our tokens' grants, which bounds what we publish, and when the
	 *   setup tokens are answered
	 *
	 * @internal
	 */
	constructor(
		quic: WebTransportLike,
		version: Version,
		hop: Hop,
		publish?: OriginConsumer,
		auth?: { grant: Getter<Grant | undefined>; ready: Promise<void> },
		audience?: Audience,
		work?: Count,
	) {
		this.#quic = quic;
		this.#work = work;
		this.#audience = audience;
		this.#grant = auth?.grant;
		this.#gate = new Gate(auth?.grant);
		this.#ready = auth?.ready ?? Promise.resolve();
		this.version = version;
		this.hop = hop;
		const origin = publish && wireOf(publish);
		this.#advertised = origin?.advertised ?? new Signal(new Map());
		this.#publish = publish;
		if (hasRoutes(version)) {
			this.#answer = new Answer({
				version,
				advertised: this.#advertised,
				origin,
				grant: this.#grant,
				ready: this.#ready,
				closing: this.#withdrawal.closing,
				stream: AnnounceStream.of(quic, version),
				announced: () => this.#announce(),
			});
		}

		// Grab the datagram writer up front when the transport carries datagrams (no group
		// fallback, so it stays undefined otherwise). One writer for all subscriptions.
		if (hasDatagrams(version)) {
			this.#datagramWriter = DatagramStream.datagramWriter(quic);
		}
	}

	/**
	 * Whether the peer's edit continues in its next message, which must be its next ANNOUNCE_REQUEST.
	 *
	 * @internal
	 */
	continuing(): boolean {
		return this.#answer?.continuing() ?? false;
	}

	/**
	 * Lite-07 ANNOUNCE_REQUEST: the peer edits the prefixes it asks for, answered on this
	 * session's Announce Stream. Throws a {@link ProtocolViolation} for an edit the peer may not send.
	 *
	 * @internal
	 */
	request(more: boolean, remove: bigint[], add: Add[]): void {
		if (!this.#answer) throw new ProtocolViolation("ANNOUNCE_REQUEST before lite-07");
		const started = this.#answering === undefined;
		const answering = this.#answer.request(more, remove, add);
		if (!started) return;
		this.#answering = this.#withdrawal.track(answering);
		// The peer would wait on answers that never come, so the session fails with it, unless the
		// session is already ending or its Announce Stream broke first.
		this.#answering.catch((err: unknown) => AnnounceStream.of(this.#quic, this.version).fail(err));
	}

	#announce(): void {
		this.#announced ??= this.#work?.hold();
	}

	/**
	 * Handles a pre-lite-07 announce interest message.
	 * @param msg - The announce interest message
	 * @param stream - The stream to write announcements to
	 *
	 * @internal
	 */
	runAnnounce(msg: AnnounceRequest, stream: Stream): Promise<void> {
		return this.#withdrawal.track(this.#runAnnounce(msg, stream));
	}

	async #runAnnounce(msg: AnnounceRequest, stream: Stream) {
		if (this.#withdrawal.closing.peek()) return;
		console.debug(`announce: prefix=${msg.prefix}`);

		// Keyed by suffix, valued by ref plus route, so a republish diffs as a restart
		// and a re-price as an update.
		const active = new Map<Path.Valid, Advertised>();

		// Lite06+: announce ids. Every active we send implicitly assigns the next per-stream
		// ordinal; ended/update/restart reference the id instead of repeating the path.
		let nextAnnounceId = 0n;
		const announceIds = new Map<Path.Valid, bigint>();

		const wireHops = (route: WireRoute): Hop[] => {
			if (hasAnnounceOk(this.version)) return [...route.hops];
			return [...route.hops, this.hop];
		};

		// What the peer decodes for a route: pre-lite-06 wires carry no cost, so a re-price
		// there must not restart.
		// moq-lite carries no per-request auth, so a swap alone sends nothing.
		// A drain is this node's ranking, never an announcement: the peer hears the route as it is.
		const onWire = (route: WireRoute): WireRoute => ({
			...route,
			cost: hasRouteCost(this.version) ? route.cost : Cost.zero,
			auth: undefined,
			draining: undefined,
		});

		// Another identity is another stream, which these versions announce as an end and a start.
		const restarted = (prev: Advertised, next: Advertised): boolean => !sameIdentity(prev, next);

		const announce = async (suffix: Path.Valid, route: WireRoute) => {
			console.debug(`announce: broadcast=${suffix} active=true identity=${route.identity}`);
			this.#announce();
			if (hasAnnounceId(this.version)) announceIds.set(suffix, nextAnnounceId++);
			await encodeAnnounceBroadcast(
				stream.writer,
				{ status: "active", suffix, hops: wireHops(route), cost: route.cost },
				this.version,
			);
		};

		const update = async (suffix: Path.Valid, route: WireRoute) => {
			if (!hasAnnounceId(this.version)) {
				await retract(suffix);
				await announce(suffix, route);
				return;
			}
			const id = announceIds.get(suffix);
			if (id === undefined) {
				await announce(suffix, route);
				return;
			}
			console.debug(`announce: broadcast=${suffix} update=true`);
			await encodeAnnounceBroadcast(
				stream.writer,
				{ status: "update", id, hops: wireHops(route), cost: route.cost },
				this.version,
			);
		};

		// Another identity: an end and a start.
		const restart = async (suffix: Path.Valid, route: WireRoute) => {
			await retract(suffix);
			await announce(suffix, route);
		};

		// Lite06+ retracts by announce id; older versions repeat the path (ended announces
		// don't need hops).
		const retract = async (suffix: Path.Valid) => {
			console.debug(`announce: broadcast=${suffix} active=false`);
			if (!hasAnnounceId(this.version)) {
				await encodeAnnounceBroadcast(stream.writer, { status: "ended", suffix }, this.version);
				return;
			}

			const id = announceIds.get(suffix);
			announceIds.delete(suffix);
			if (id === undefined) return; // never announced
			await encodeAnnounceBroadcast(stream.writer, { status: "endedId", id }, this.version);
		};

		// A hidden route stays off the wire: only a lite-07 request can opt in.
		const carries = (covered: Path.Valid) => !hiddenBelow(msg.prefix, covered);

		// What the peer currently sees: the table under the prefix, less whatever our grant
		// does not let us publish.
		const visible = (table: Advertisements): Map<Path.Valid, Advertised> => {
			const origin = this.#publish && wireOf(this.#publish);
			const shows = (advertised: Advertised, path: Path.Valid) => origin?.shows(path, advertised) ?? true;
			const out = presented(msg.prefix, table, carries, { root: origin?.root, shows });
			const grant = members(this.#grant, "publish");
			if (grant) {
				for (const suffix of [...out.keys()]) {
					if (!grant.matches(Path.join(msg.prefix, suffix))) out.delete(suffix);
				}
			}
			return out;
		};

		// Subscribe BEFORE writing anything: every encode below awaits the wire, and a publish
		// landing in that window only notifies the listeners already registered. One created
		// afterwards would sleep through it, leaving the change unannounced until something
		// unrelated moved. A grant change re-diffs the same way, withdrawing what it no longer
		// covers and announcing what it now does.
		const cursor = new RouteCursor();
		const grant = changes(this.#grant);
		const reset = grant?.subscribe(() => cursor.reset());
		const arm = () => nextChange(this.#advertised, grant);
		let { changed, dispose } = arm();

		try {
			// Nothing is announced before the grant it would be checked against. A local close
			// meanwhile finishes the stream with nothing announced.
			const ready = this.#ready.then(() => "ready" as const);
			if ((await race([ready, stream.reader.closed, this.#withdrawal.closing])) !== "ready") {
				if (this.#withdrawal.closing.peek()) {
					stream.close();
					await stream.writer.closed;
				}
				return;
			}

			const initial = this.#advertised.peek();
			if (!initial) return; // closed

			cursor.read(initial);
			for (const [name, snap] of visible(initial)) {
				active.set(name, snap);
			}

			switch (this.version) {
				case Version.DRAFT_01:
				case Version.DRAFT_02: {
					for (const suffix of active.keys()) {
						console.debug(`announce: broadcast=${suffix} active=true`);
						this.#announce();
					}
					const init = new AnnounceInit([...active.keys()]);
					await init.encode(stream.writer, this.version);
					break;
				}
				default: {
					if (!hasAnnounceOk(this.version)) {
						for (const [suffix, snap] of active) {
							await announce(suffix, snap.route);
						}
						break;
					}

					const ok = new AnnounceOk(this.hop, active.size);
					await ok.encode(stream.writer, this.version);
					for (const [suffix, snap] of active) {
						await announce(suffix, snap.route);
					}
					break;
				}
			}

			for (;;) {
				const woke = await race([changed, stream.reader.closed, this.#withdrawal.closing]);
				dispose();
				if (woke !== "changed") break;

				// Re-arm before reading, so an advertise that lands while we write is not lost.
				({ changed, dispose } = arm());

				const latest = this.#advertised.peek();
				if (!latest) break;

				const paths = cursor.read(latest);
				const delta = paths && affected(latest, msg.prefix, paths);
				const updated = visible(delta?.rows ?? latest);

				for (const suffix of delta?.suffixes ?? active.keys()) {
					if (!updated.has(suffix) && active.delete(suffix)) await retract(suffix);
				}
				for (const [suffix, snap] of updated) {
					const prev = active.get(suffix);
					if (!prev) {
						await announce(suffix, snap.route);
					} else if (restarted(prev, snap)) {
						await restart(suffix, snap.route);
					} else if (!routesEqual(onWire(prev.route), onWire(snap.route))) {
						await update(suffix, snap.route);
					}
					active.set(suffix, snap);
				}
			}
			if (this.#withdrawal.closing.peek()) {
				for (const suffix of active.keys()) await retract(suffix);
				stream.close();
				await stream.writer.closed;
			}
		} finally {
			dispose();
			reset?.();
		}
	}

	/** The broadcast a request names, from this session's origin. */
	async #resolve(
		msg: { broadcast: Path.Valid; identity?: Identity.Valid },
		signal: AbortSignal,
	): Promise<broadcast.Consumer> {
		const origin = this.#publish && wireOf(this.#publish);
		if (!origin) throw new StreamError(StreamCode.Unroutable, { message: "unroutable" });
		return origin.local(msg.broadcast, msg.identity) ?? (await origin.demand(msg.broadcast, msg.identity, signal));
	}

	/**
	 * Handles a subscribe message.
	 * @param msg - The subscribe message
	 * @param stream - The stream to write track data to
	 *
	 * @internal
	 */
	async runSubscribe(msg: Subscribe, stream: Stream) {
		this.#claim(msg.id);
		// Serve only what our grant lets us publish, and stop once it no longer does. The
		// watch is armed before the first check and held to the end, so a shrink while the
		// broadcast resolves is never missed.
		const revoked = unauthorized(msg.broadcast);
		let serving: { close(reason: Error): void } | undefined;
		const watch = this.#gate.watch(msg.broadcast, () => {
			console.debug(`publish revoked: broadcast=${msg.broadcast} track=${msg.track}`);
			serving?.close(revoked);
			stream.abort(revoked);
		});
		try {
			await this.#serveSubscribe(msg, stream, watch, (track) => {
				serving = track;
			});
		} finally {
			watch.dispose();
			this.#subscriptions.delete(msg.id);
		}
	}

	#isCancel(err: unknown): boolean {
		if (err instanceof SessionError) return err.code === SessionCode.Cancel;
		if (err instanceof StreamError && (err.code === StreamCode.Cancel || err.code === StreamCode.SessionClosed))
			return true;
		// Native WebTransport can report session loss as an uncoded stream reset.
		return sessionClosed(err) || peerEnded(this.#quic, err);
	}

	async #serveSubscribe(
		msg: Subscribe,
		stream: Stream,
		watch: { revoked: () => boolean },
		serving: (track: { close(reason: Error): void }) => void,
	) {
		// Checked before resolving, so a denied request never reaches the origin.
		if (watch.revoked()) {
			stream.writer.reset(unauthorized(msg.broadcast));
			return;
		}

		// The requester leaving while the broadcast and track resolve ends the request, as
		// Rust polls the requester throughout, so a cancelled subscription gives back its
		// charge instead of holding it until the track is answered, which may be never. A
		// subscriber's close (STOP_SENDING) and its abort (RESET_STREAM) both land here.
		const left = new AbortController();
		const cancel = new StreamError(StreamCode.Cancel, { message: "cancel" });
		const leave = () => left.abort(cancel);
		// On lite-07, clean subscriber FIN means "no further updates; deliver what was requested",
		// so only STOP_SENDING (writer.closed) or RESET_STREAM (reader.closed rejection) cancels.
		if (keepsSubscribeOpen(this.version)) {
			void stream.writer.closed.then(leave, leave);
			void stream.reader.closed.then(undefined, leave);
		} else {
			void race([stream.reader.closed, stream.writer.closed]).then(leave, leave);
		}

		let front: broadcast.Consumer;
		try {
			front = await this.#resolve(msg, left.signal);
		} catch (err: unknown) {
			const e = error(err);
			console.debug(`publish refused: broadcast=${msg.broadcast} error=${reason(e)}`);
			stream.writer.reset(servedError(e));
			return;
		}
		// Revoked while the broadcast resolved: the watch already reset the stream.
		if (watch.revoked()) return;

		const consumer = subscribed(front, msg);
		// A metadata reader takes headers alone, which only a subscription asks upstream for.
		const slice = msg.meta ? undefined : sliceOf(this.version, msg);
		let reading: Promise<boolean> | undefined;
		if (slice) {
			reading = stream.reader.done();
			if (await this.#serveSlice(msg, slice, { consumer, stream, serving, left: left.signal, reading })) return;
			if (watch.revoked()) return;
		}
		// The live joins already placed, which start where they were placed.
		const absent = legacyStart(this.version, msg.maxDelay);
		const placed = requestedPlaced(msg, absent);
		const subscription = (ranges: track.Range[]): track.Subscription => {
			const out: track.Subscription = { ranges };
			if (placed.size > 0) out.placed = placed;
			return out;
		};
		let ranges: track.Range[];
		try {
			ranges = requestedRanges(msg, absent);
		} catch (err: unknown) {
			stream.writer.reset(error(err));
			return;
		}
		// Parked past a bounded window's end: the peer reads this stream's end as the track's.
		const track = hooks.serves(hooks.consumeIn(consumer, subscription(ranges), this.#audience));
		// The SUBSCRIBE's ranges, whose positions are their Range IDs, which key them in the model.
		const asked = rangesOf(msg);
		// Lite-07: how each live range counts toward a fetch, as its subscriber asked it: pinning a
		// time start to the group it resolved to leaves it no fetch.
		const exact = new ExactRanges(asked);
		if (hasRanges(this.version)) hooks.fetches(track, exact.fetches());
		serving(track);
		if (watch.revoked()) {
			track.close();
			return;
		}
		const latest = hooks.latestKey(track);
		let floor = cursorFloor(this.version, msg.startGroup, latest);
		// The ranges cap what is served; the bounds only pin what an older wire reads and judges by.
		track.withRange({ start: { included: floor }, end: readCap(this.version, msg.endGroup) });

		// An old subscription carries both kinds until its stream track ends.
		let datagrams = Promise.resolve();
		// Position and Joined starts with no time end name their entire span. Their frame
		// bounds stay valid until the next batch of edits, even as new groups arrive.
		const fixed = (range: WireRange) => placedAt(range) !== undefined && range.end?.time === undefined;
		const resolved = hooks.servingResolved(track);
		let framesFixed =
			hasRanges(this.version) && asked.every((range, index) => fixed(range) && resolved[index] !== undefined);
		const bounds: FrameBounds = {
			startGroup: msg.startGroup,
			startFrame: msg.startFrame,
			endGroup: msg.endGroup,
			endFrame: msg.endFrame,
			// As asked, until the run bounds them by where each range is placed (see `placeFrames`).
			starts: hasRanges(this.version) ? positionFrames(asked) : undefined,
			stops: new Signal<ReadonlyMap<bigint, number>>(
				framesFixed ? positionStops(asked, hooks.servingResolved(track)) : new Map(),
			),
		};
		// A group is served whole from the frame asked: the reader fetches what its copy lacks.
		hooks.wholeGroups(track, (key) => frameRange(bounds, key).start);
		let legacy: datagram.Consumer | undefined;
		// The sequences the carried datagrams went out under, which the end declares.
		const sent = new DatagramEnd();
		const legacyPriority = new Signal(msg.priority);
		let controls: SubscriptionControls | undefined;
		// Lite-05 and later name every key below the end that this subscription never
		// got with SUBSCRIBE_DROP, so the subscriber settles without waiting out its grace
		// for a group that will not come. A gap that never arrived stays until the end sweep
		// names it: this side cannot tell when the subscriber stopped waiting for it.
		const named = hasTrackStream(this.version);

		try {
			// Every draft waits for the track's info, as Rust does: it surfaces a rejected track
			// (accept never called, track closed) as an error here, which resets the stream, and
			// its priority breaks ties between this session's subscriptions at one subscriber
			// priority.
			let info: track.Info;
			try {
				info = await untilAborted(track.info(), left.signal);
			} catch (err) {
				if (
					!left.signal.aborted &&
					hasDatagrams(this.version) &&
					!hasDatagramTracks(this.version) &&
					hooks.trackAbsent(track)
				) {
					track.close();
					await this.#serveLegacyDatagrams(front, msg, stream, left.signal);
					return;
				}
				throw err;
			}
			const publisher = info.priority;
			// A SUBSCRIBE can arrive before its track resolves, such as one a relay serves from a
			// copy still fetching upstream, or on lite-05 one sent alongside its TRACK: the newest
			// group known once it resolves stands in, including a largest the upstream's answer
			// reported, whether or not the copy already held a group. A newer group the answer
			// brings later is not waited for. Lite-01/02 keep their arrival floor, as Rust does.
			if (this.version !== Version.DRAFT_01 && this.version !== Version.DRAFT_02) {
				let newest = latest;
				for (const known of [hooks.latestKey(track), hooks.peekLargest(track).largest?.group]) {
					if (known !== undefined) newest = newest === undefined ? known : max(newest, known);
				}
				const resolved = cursorFloor(this.version, msg.startGroup, newest);
				if (resolved !== floor) {
					floor = resolved;
					track.withRange({ start: { included: floor }, end: readCap(this.version, msg.endGroup) });
				}
			}
			// Older drafts carry no timestamps.
			let stamp: Stamp | undefined;
			let compress = false;

			if (hasTrackStream(this.version)) {
				// Lite-05+ accepts implicitly: no SUBSCRIBE_OK (the immutable
				// properties live in TRACK_INFO), and the resolved range arrives as
				// SUBSCRIBE_START / SUBSCRIBE_END emitted from #runTrack.
				//
				// The timescale is an immutable property, so serving MUST use exactly
				// what TRACK_INFO advertised. It comes from the producer's accept(), so
				// they always agree.
				stamp = stamping(this.version, info);
				compress = hasCompression(this.version) && info.compression === "deflate";
			} else {
				// Older drafts acknowledge with SUBSCRIBE_OK and stream frames verbatim.
				const ok = new SubscribeOk({
					priority: msg.priority,
					maxDelay: msg.maxDelay ?? 0,
					startGroup: msg.startGroup,
					endGroup: msg.endGroup,
				});
				await encodeSubscribeResponse(stream.writer, { ok }, this.version);
			}

			console.debug(`publish ok: broadcast=${msg.broadcast} track=${track.name}`);

			// Serve datagrams concurrently with groups whenever the transport carries them
			// (the writer exists iff so). No group fallback: otherwise they simply aren't sent.
			if (this.#datagramWriter && !hasDatagramTracks(this.version)) {
				const live = wireOf(front).liveDatagrams(msg.track);
				legacy = live && this.#adopt(live);
				if (legacy) {
					if (wireOf(front).localDatagrams) legacy.setPriority(msg.priority);
					datagrams = this.#runDatagrams(legacy, { sub: msg.id, stamp, priority: legacyPriority, sent })
						.then(() => {})
						.catch((err) => console.debug(`datagram send stopped: ${reason(err)}`));
				}
			}

			// The ranges as the model holds them, pinned, by Range ID, with the read cursor's bounds.
			const requested = new Requested(asked);
			// Lite-07: the Range IDs of the live ranges that start partway through a group, so an
			// edit recomputes the frame starts only while one is live.
			const positions = new Set<bigint>();
			for (const [id, range] of asked.entries()) if (framed(range)) positions.add(BigInt(id));
			// Lite-07: the Range IDs of the live ranges that end partway through a group, likewise.
			const stopping = new Set<bigint>();
			for (const [id, range] of asked.entries())
				if (range.end?.absolute !== undefined && range.end.frame) stopping.add(BigInt(id));
			// Lite-07: the ranges whose starts or time ends may still resolve.
			const unpinned = new Unpinned();
			if (hasRanges(this.version))
				for (const [id, range] of asked.entries()) unpinned.insert(BigInt(id), due(range, false));
			// The Range IDs of the live joins still to keep where they start; see `keepsLater`.
			const joining = new Set<bigint>();
			for (const [id, range] of asked.entries()) if (keepsLater(range)) joining.add(BigInt(id));
			// Keep each at the latest group from there on, under its own max, once the model places it:
			// asked under that max to begin with, it would reach back past the group it joined at.
			// Mirrors the Rust `TrackRun::keep_joined`.
			const keepJoined = () => {
				if (joining.size === 0) return;
				const ids = [...joining];
				const add: [bigint, track.Range][] = [];
				const placed = new Map<bigint, bigint>();
				const resolution = hooks.servingResolvedKeys(track, ids);
				for (const [index, id] of ids.entries()) {
					const range = requested.get(id);
					const at = resolution[index]?.start;
					const live = range?.start?.live;
					if (!live || at === undefined) continue;
					const kept = { ...range, start: { joined: { absolute: at, frame: 0, max: live.max } } };
					joining.delete(id);
					requested.insert(id, kept);
					placed.set(id, at);
					// Under its own max even when placed past its end, where it covers no group.
					add.push([id, { ...requestedRange(range), start: liveStart(live.max ?? NO_MAX_DELAY) }]);
				}
				if (add.length > 0) hooks.editSubscriber(track, { retire: [...placed.keys()], add, placed });
			};
			// Recompute the frame bounds from the groups each range covers where it was placed, as an edit
			// or a placement moves one. Returns whether a stop moved, which the groups in flight follow.
			// Mirrors the Rust `TrackRun::place_frames`.
			const placeFrames = (): boolean => {
				if (!hasRanges(this.version) || framesFixed) return false;
				const bounded = positions.size > 0 || stopping.size > 0;
				if (!bounded && !bounds.starts?.size && bounds.stops.peek().size === 0) return false;
				const ranges = bounded ? [...requested.values()] : [];
				const placements = bounded ? hooks.servingResolvedKeys(track, [...requested.keys()]) : [];
				framesFixed = ranges.every((range, index) => fixed(range) && placements[index] !== undefined);
				bounds.starts = positions.size > 0 ? positionFrames(ranges, placements) : new Map();
				const stops = stopping.size > 0 ? positionStops(ranges, placements) : new Map();
				if (sameStops(stops, bounds.stops.peek())) return false;
				bounds.stops.set(stops);
				return true;
			};
			// Each live range due once the latest group reached where it may resolve, with its start and
			// end replaced by the groups they resolved to: a range resolves once, so an update that
			// leaves it live never places a live join again against a newer live edge, nor looks a time
			// start up again in newer holdings, here or on a relay's copies. Only the ranges still
			// waiting are asked, and each is let go once its anchors settle, so this costs those ranges
			// rather than every range. Mirrors the Rust `TrackRun::pin`.
			const pinDue = (): [bigint, WireRange][] => {
				const latest = hooks.latestKey(track);
				if (latest === undefined) return [];
				const pins: [bigint, WireRange][] = [];
				const asking: [bigint, WireRange][] = [];
				for (const id of unpinned.due(latest)) {
					const range = requested.get(id);
					if (range === undefined) unpinned.remove(id);
					else asking.push([id, range]);
				}
				const resolution = hooks.servingResolvedKeys(
					track,
					asking.map(([id]) => id),
				);
				for (const [index, [id, range]] of asking.entries()) {
					const resolved = resolution[index];
					if (!resolved) continue;
					const pinned = pin(range, resolved);
					// The start settled; the end is due again once it may settle.
					unpinned.insert(id, resolved.end === undefined ? due(pinned, true) : undefined);
					// One pinned to the groups it already names holds the same model range.
					if (rangeKey(requestedRange(pinned)) === rangeKey(requestedRange(range)))
						requested.insert(id, pinned);
					else pins.push([id, pinned]);
				}
				return pins;
			};
			controls = new SubscriptionControls({
				quic: this.#quic,
				reading,
				reader: stream.reader,
				writer: stream.writer,
				version: this.version,
				live: new LiveRanges(this.version, asked),
				apply: (update, { retired, added, retuned }) => {
					legacyPriority.set(update.priority);
					if (wireOf(front).localDatagrams) legacy?.setPriority(update.priority);
					// Every update restates the wanted group. Past our largest it is a refresh, which
					// repeats the pending ask; at or below it the group already exists.
					const largest = hooks.peekLargest(track).largest?.group;
					if (update.wantedGroup !== undefined && (largest === undefined || update.wantedGroup > largest))
						hooks.askSubscriber(track, "refresh");
					if (!hasRanges(this.version)) {
						// An older update restates its one span, replacing every range: an absent start is
						// placed afresh within the new max age rather than retuned where the old one joined.
						const absent = legacyStart(this.version, update.maxDelay);
						const restated: track.Subscription = { ranges: requestedRanges(update, absent) };
						const placed = requestedPlaced(update, absent);
						if (placed.size > 0) restated.placed = placed;
						hooks.restateSubscriber(track, restated);
						return;
					}
					// Lite-07 hands the model the edit by Range ID, so it costs the ranges it names
					// whatever else is live. A pinned or retuned range is replaced in place, keeping its
					// Range ID. A retune changes only a range's policy and a live join's max: it keeps the
					// range as it resolved, pinned in this same edit or before, so a time start is never
					// looked up again. Mirrors the Rust `TrackRun::edit`.
					requested.hold();
					framesFixed = false;
					for (const id of retired) unpinned.remove(id);
					const pinned = new Map(pinDue());
					const tuned: [bigint, WireRange][] = [];
					for (const [id, asked] of retuned) {
						const current = pinned.get(id) ?? requested.get(id);
						if (current === undefined) continue;
						pinned.delete(id);
						tuned.push([id, retunedRange(current, asked)]);
					}
					const replaced = [...pinned, ...tuned];
					for (const id of retired) {
						requested.remove(id);
						joining.delete(id);
					}
					for (const [id, range] of [...replaced, ...added]) {
						requested.insert(id, range);
						if (keepsLater(range)) joining.add(id);
						else joining.delete(id);
					}
					for (const [id, range] of added) unpinned.insert(id, due(range, false));
					for (const id of retired) positions.delete(id);
					for (const [id, range] of added) if (framed(range)) positions.add(id);
					for (const id of retired) stopping.delete(id);
					for (const [id, range] of added)
						if (range.end?.absolute !== undefined && range.end.frame) stopping.add(id);
					Object.assign(update, spanBetween(this.version, requested.start(), requested.end()));
					const add = [...replaced, ...added].map(([id, range]) => [id, requestedRange(range)] as const);
					// A placed join or exact-group Position range stays placed where it was.
					const placed = new Map<bigint, bigint>();
					for (const [id, range] of [...replaced, ...added]) {
						const at = placedAt(range);
						if (at !== undefined) placed.set(id, at);
					}
					for (const id of retired) exact.delete(id);
					for (const [id, range] of added) exact.set(id, range);
					// An update editing no range leaves a fetch apart from the demand, as the Rust
					// `Preferences::edit` does.
					if (retired.length > 0 || add.length > 0) hooks.fetches(track, exact.fetches());
					hooks.editSubscriber(track, {
						retire: [...retired, ...replaced.map(([id]) => id)],
						add,
						placed,
					});
					// Before a group in flight is judged by the join at the latest group alone.
					keepJoined();
				},
			});
			const finished = await this.#runTrack(track, stream.writer, controls, {
				sub: msg.id,
				broadcast: msg.broadcast,
				stamp,
				publisher,
				compress,
				meta: msg.meta,
				named,
				floor,
				maxDelay: msg.maxDelay,
				bounds,
				initial: BigInt(asked.length),
				requested,
				keepJoined,
				placeFrames,
				maxAge: info.maxAge?.asMillis(),
				carried: legacy && { consumer: legacy, sent },
			});

			console.debug(`publish done: broadcast=${msg.broadcast} track=${track.name}`);
			// A lite-05+ subscriber FINs once it has read the tail, so leave its half open and
			// wait for that: a receiver may drop unread bytes on close. Older versions stop it
			// here, which ends the decoder.
			if (waitsForSubscriberFin(this.version)) stream.writer.close();
			else stream.close();
			// Ends both kinds carried by this old subscription.
			track.close();
			legacy?.close();
			// A subscriber that left is owed nothing more, and its stream may already be reset.
			await Promise.all([datagrams, controls.decoding, finished && acknowledged(stream.writer)]);
		} catch (err: unknown) {
			// The served track's error, such as a malformed group upstream, ends only this
			// subscription: its decoder (`SubscriptionControls`) closes the session for its own input.
			// A read can fail with one group's verdict, as when the group placing a time start is
			// retracted: the reset ends the others too.
			const e = beyondGroup(servedError(error(err)));
			if (this.#isCancel(e)) console.debug(`publish cancelled: broadcast=${msg.broadcast} track=${track.name}`);
			else console.warn(`publish error: broadcast=${msg.broadcast} track=${track.name} error=${reason(e)}`);
			track.close(e);
			legacy?.close(e);
			stream.abort(e);
			await Promise.all([datagrams, controls?.decoding]);
		}
	}

	/**
	 * Serves a lite-07 SUBSCRIBE for `slice` of one group by fetching those frames alone. A
	 * subscription delivers whole groups, so serving it through one would ask upstream for every
	 * frame and stop the stream partway. Mirrors the Rust `SliceServe`.
	 *
	 * Returns false, with nothing written, when only a subscription can answer: one the subscriber
	 * may still update, or a failed fetch, since a subscription waits for a group yet to be produced
	 * and names one that never comes.
	 */
	async #serveSlice(
		msg: Subscribe,
		{ key, start, limit }: { key: bigint; start: number; limit: number },
		{
			consumer,
			stream,
			serving,
			left,
			reading,
		}: {
			consumer: track.Consumer;
			stream: Stream;
			serving: (track: { close(reason: Error): void }) => void;
			left: AbortSignal;
			/** Whether the subscriber FIN'd its half, once it did or sent an update. */
			reading: Promise<boolean>;
		},
	): Promise<boolean> {
		let finned = false;
		void reading.then(
			(fin) => {
				finned = fin;
			},
			() => {},
		);
		let group: group.Consumer | undefined;
		const revoked = new AbortController();
		serving({
			close: (reason) => {
				revoked.abort(reason);
				if (group) hooks.releaseGroupReader(group, reason);
			},
		});
		const signal = AbortSignal.any([left, revoked.signal]);
		// Judges the group's budget until the FIN is acknowledged.
		const drain = new AbortController();
		let stopping: GivenUp | undefined;
		try {
			let info: track.Info;
			try {
				const fetch = (frameStart: number) => {
					const options: FetchOptions = {
						priority: msg.priority,
						frameStart,
						frameLimit: limit,
						signal,
						drain: drain.signal,
					};
					return consumer.fetchGroup(key, options);
				};
				if (start === 0) {
					const fetching = fetch(0);
					// Alongside the group, whose copy it describes.
					[group, info] = await Promise.all([fetching, consumer.info({ signal })]).catch((err: unknown) => {
						void fetching.then(
							(group) => group.close(),
							() => {},
						);
						throw err;
					});
				} else {
					info = await consumer.info({ signal });
					// A compressed group cannot start without its prefix.
					group = await fetch(info.compression === "none" ? start : 0);
				}
			} catch (err: unknown) {
				console.debug(`publish slice missed: track=${msg.track} group=${key} error=${reason(error(err))}`);
				return false;
			}
			if (!finned || hooks.groupIndex(group) > start) {
				group.close();
				return false;
			}

			const respond = (resp: SubscribeResponse) => encodeSubscribeResponse(stream.writer, resp, this.version);
			await respond({ start: new SubscribeStart({ id: 0n, start: key, largest: "unknown" }) });

			stopping = new GivenUp(group);
			// The only stream it opens, so it ranks behind none of its own.
			const order = sendOrder({ priority: msg.priority, publisher: info.priority });
			const options: RunGroup = {
				sub: msg.id,
				group,
				givenUp: stopping,
				stamp: stamping(this.version, info),
				compress: hasCompression(this.version) && info.compression === "deflate",
				meta: false,
				priority: {
					reserve: () => ({ rank: () => order, release: () => {} }),
					add: (stream) => stream.setPriority(order),
					remove: () => {},
				},
				unsubscribed: new Promise((resolve) => {
					if (signal.aborted) resolve();
					else signal.addEventListener("abort", () => resolve(), { once: true });
				}),
				start,
				end: limit - 1,
			};
			const writer = await this.#openGroup(options);
			const failed = writer instanceof Error ? writer : await this.#serveGroup(writer, options);
			// It failed on a stream that may never say which group it carried.
			if (failed && !signal.aborted) {
				const budget = group.staleUnder;
				const hole = budget === undefined ? holeOf(failed) : staleHole(budget);
				await respond(givenUp(key, key + 1n, hole, undefined, this.version));
			}
			stream.writer.close();
			await acknowledged(stream.writer);
			console.debug(`publish slice done: broadcast=${msg.broadcast} track=${msg.track} group=${key}`);
		} catch (err: unknown) {
			const e = beyondGroup(servedError(error(err)));
			if (group) hooks.releaseGroupReader(group, e);
			console.debug(`publish slice error: broadcast=${msg.broadcast} track=${msg.track} error=${reason(e)}`);
			stream.abort(e);
		} finally {
			stopping?.close();
			drain.abort();
		}
		return true;
	}

	/**
	 * Answers a lite-05/06 FETCH stream (0x3): one group, or a slice of its frames, as bare frame
	 * records closed with a FIN. Mirrors the Rust `FetchServe`.
	 *
	 * @internal
	 */
	async runFetch(msg: Fetch, stream: Stream) {
		// Like a subscription, the fetch holds its watch until the last frame: a group can stay
		// open as long as its track, so a check at accept alone would keep serving after a shrink.
		const revoked = unauthorized(msg.broadcast);
		let fetched: group.Consumer | undefined;
		const watch = this.#gate.watch(msg.broadcast, () => {
			console.debug(`fetch revoked: broadcast=${msg.broadcast} track=${msg.track} group=${msg.group}`);
			if (fetched) hooks.releaseGroupReader(fetched, revoked);
			stream.abort(revoked);
		});
		// FETCH has no message after the request, so only a reset or a lost session cancels it.
		const left = new AbortController();
		void stream.reader.closed.catch(() => left.abort());
		void stream.writer.closed.catch(() => left.abort());
		// Judges the group's budget until the FIN is acknowledged.
		const drain = new AbortController();
		let givenUp: GivenUp | undefined;
		try {
			if (watch.revoked()) throw revoked;
			// The lookups hold the broadcast and track only until the track info answers.
			const hold = new AbortController();
			let info: TrackInfoMessage;
			let front: broadcast.Consumer;
			try {
				const holding = AbortSignal.any([left.signal, hold.signal]);
				front = await this.#resolve(msg, holding);
				// The timescale is immutable, so serve exactly what TRACK_INFO advertised.
				const found = await this.#resolveTrackInfo(front, msg.track, holding);
				// FETCH reads a stream group, so a name with only a datagram track has nothing to serve.
				if (!found) throw new NotFound(`track ${msg.track}`);
				info = found;
			} finally {
				hold.abort();
			}
			// Revoked while the lookups ran: the watch already reset the stream.
			if (watch.revoked()) return;

			// The subscriber opened this stream, so its send order only ranked the request. Rank the
			// response here, on the same scale as the group streams it competes with.
			stream.writer.setPriority(sendOrder({ priority: msg.priority }));
			// A cached group, or one the track's request handler fills from frame 0, which the reply
			// then slices: a compressed group cannot start without its prefix.
			const options: FetchOptions = {
				priority: msg.priority,
				signal: left.signal,
				frameEnd: msg.endFrame,
				drain: drain.signal,
			};
			const group = await front.track(msg.track).fetchGroup(msg.group, options);
			fetched = group;
			if (watch.revoked()) throw revoked;
			// The group's budget gives it up while a write waits on flow control and while its FIN
			// waits for the acknowledgement: stale bytes must not hold the send window.
			givenUp = new GivenUp(group);
			await this.#runFetchGroup(group, stream.writer, {
				stamp: stamping(this.version, info),
				start: msg.startFrame,
				end: msg.endFrame,
				givenUp,
			});
			console.debug(`fetch done: broadcast=${msg.broadcast} track=${msg.track} group=${msg.group}`);
		} catch (err: unknown) {
			const e = error(err);
			// Giving up a group past its budget is routine, as in Rust's `RequestServe`.
			const missing = e instanceof StreamError && [StreamCode.NotFound, StreamCode.Unroutable].includes(e.code);
			const log = e === givenUp?.peek() || missing ? console.debug : console.warn;
			log(`fetch error: broadcast=${msg.broadcast} track=${msg.track} group=${msg.group} error=${reason(e)}`);
			if (fetched) hooks.releaseGroupReader(fetched, e);
			stream.abort(servedError(e));
		} finally {
			givenUp?.close();
			drain.abort();
			watch.dispose();
		}
	}

	// Writes a fetched group's frames as lite-05/06 bare records: a zigzag timestamp delta from 0
	// (at the track's wire timescale, if any), the size, and the payload, then the FIN.
	async #runFetchGroup(
		group: group.Consumer,
		stream: Writer,
		{
			stamp,
			start,
			end,
			givenUp,
		}: { stamp: Stamp | undefined; start: number; end: number | undefined; givenUp: GivenUp },
	) {
		const write = async (op: () => Promise<unknown>) => {
			const stop = await givenUp.write(op);
			if (stop) throw stop;
		};
		// The response carries no header, so the receiver numbers the first frame it gets as
		// `start`: serve only a range this cursor covers exactly, resetting as Rust's `Lagged` does.
		if (hooks.groupIndex(group) > start) throw new TooFarBehind();
		let prevTs = 0n;
		let reached = hooks.groupIndex(group) === start;
		for (;;) {
			// From the requested start, so a fill from frame 0 is sliced here.
			const read = await race([hooks.readGroupFrame(group, false, start), stream.closed]);
			if (!read) {
				// A group that ends before the start can't serve the range: a FIN would claim it empty.
				if (!reached && group.frameCount < start) throw new TooFarBehind();
				break;
			}
			if (read.index + 1 >= start) reached = true;
			if (read.index < start) continue;
			if (end !== undefined && read.index > end) break;

			let delta: bigint | undefined;
			if (stamp !== undefined) {
				const ts = wireTime(read.frame.timestamp, stamp);
				delta = ts - prevTs;
				prevTs = ts;
			}
			const header = frameHeader(stream.version, delta, undefined, readSize(read), false, false);
			const chunks = read.chunks;
			const payload = chunks ? undefined : read.frame.payload;
			// One budget race covers the frame's header and payload.
			await write(async () => {
				await stream.frame(header, payload);
				if (chunks) await sendPayload(chunks, (chunk) => stream.write(chunk), stream.closed);
			});
			if (end !== undefined && read.index >= end) break;
		}
		stream.close();
		group.close();
		// Free stale bytes from the send window unless only the FIN remains: a reset then could
		// turn a clean end into loss.
		const stop = await givenUp.write(() => stream.closed);
		if (stop) {
			if (!(await stream.acknowledged())) throw stop;
			await stream.closed;
		}
	}

	/**
	 * Runs a track and sends its data to the stream.
	 * @param sub - The subscription ID
	 * @param broadcast - The broadcast name
	 * @param track - The track to run
	 * @param stream - The stream to write to
	 * @returns Whether the track finished with every group stream done, rather than the
	 *   subscriber leaving
	 *
	 * @internal
	 */
	async #runTrack(
		track: track.Subscriber,
		stream: Writer,
		controls: SubscriptionControls,
		serving: {
			sub: bigint;
			broadcast: Path.Valid;
			stamp: Stamp | undefined;
			/** The track's publisher priority, breaking ties between subscriptions. */
			publisher: number;
			compress: boolean;
			/** Whether each frame goes out as its header alone (lite-07 `Meta`). */
			meta: boolean;
			// Whether the wire names what it never served (lite-05 and later), recording what it
			// told in the reader's own record.
			named: boolean;
			// The read cursor's floor; see {@link cursorFloor}.
			floor: bigint;
			// Before lite-07: the SUBSCRIBE's one max age in milliseconds, null for none.
			maxDelay: number | null;
			bounds: FrameBounds;
			// How many ranges the SUBSCRIBE carried, which take Range IDs from 0.
			initial: bigint;
			// Live ranges currently requested on this subscription.
			requested: Requested;
			// Keep each live join the peer asked to from where it is placed; see `keepsLater`.
			keepJoined: () => void;
			// Bound the frames served by where each range is placed, returning whether a stop moved.
			placeFrames: () => boolean;
			// The track's Publisher Max Age in milliseconds, undefined for none: no subscriber
			// budget reaches past it.
			maxAge?: number;
			// Lite-05/06: the name's datagram track riding this subscription, and the sequences sent.
			carried?: { consumer: datagram.Consumer; sent: DatagramEnd };
		},
	): Promise<boolean> {
		const { sub, broadcast, stamp, publisher, compress, meta, named, bounds, initial, requested } = serving;
		// What the wire was told of each key: served, or given up, and how. Kept in the
		// reader's own record, which its drops consult too. Undefined before lite-05.
		const record = named ? hooks.wire(track) : undefined;
		// The read cursor's floor; the subscription's ranges cap it.
		let floor = serving.floor;
		// Before lite-07: the one max age the subscription last asked, null for none.
		let maxDelay = serving.maxDelay;
		const moveCursor = () =>
			track.withRange({ start: { included: floor }, end: readCap(this.version, bounds.endGroup) });
		// Raise the floor to `start`, keeping any higher floor already set.
		const raiseFloor = (start: bigint) => {
			if (start <= floor) return;
			floor = start;
			moveCursor();
		};
		// Lite-05+ resolves the range on the subscribe stream: SUBSCRIBE_START once the
		// first group is known, SUBSCRIBE_END when the track finishes.
		const emitRange = hasTrackStream(this.version);
		// Dispositions before delivery resolves refine its start; later ones are named as drops. Each
		// replaces the runs it covers, as a skip may go out over a drop, so they stay sorted and
		// disjoint. Where delivery resolved is lowered by an update that asks for groups below it.
		let answer = startAnswer(this.version);
		// Before lite-07: where delivery first started, once a lowered start owes the drops below it.
		// Mirrors the Rust `TrackRun::first_start`.
		let firstStart: bigint | undefined;
		// Before lite-07: the keys `nameOwed` has walked, untold or not, contiguous. Mirrors the Rust
		// `TrackRun::scanned`.
		let scanned: Run = { start: 0n, end: 0n };
		// Before lite-07, for a subscription naming no start: where delivery starts, below which no drop
		// is owed. A budget change places its live join afresh, reaching back to the oldest group held,
		// so the scan judges the whole history again, or after a change that landed before the
		// SUBSCRIBE_START, everything the start left untold below it; a relay's front also learns of
		// history below its copy's feed start from upstream. Those drops stay untold until a start
		// lowered to them owes them, one per gap and stale group otherwise. Mirrors the Rust
		// `TrackRun::drop_floor`.
		const dropFloor = (): bigint | undefined =>
			answer.kind === "started" && resolvesStart(this.version) && bounds.startGroup === undefined
				? answer.from
				: undefined;
		// Lower where delivery starts to `start`, once resolved, owing the drops the track holds below
		// the old start from there up that settle the reader, within the ranges, which the scan left
		// untold (see `owed`). Mirrors the Rust `TrackRun::lower_from`.
		const lowerFrom = (start: bigint) => {
			if (answer.kind === "started" && start < answer.from) firstStart ??= answer.from;
			if (answer.kind === "started" || answer.kind === "withheld" || answer.kind === "answered")
				answer.from = min(answer.from, start);
		};
		// Find the contiguous suffix of final drops and skips below a lite-06 join. A successful
		// probe extends that suffix, a failed one rules out every key through the break. Neither
		// walks those verdicts again. Mirrors Rust's TrackRun::final_reach.
		const finalReach = (start: bigint, end: bigint): bigint | undefined => {
			const walk = (from: bigint, to: bigint): bigint => {
				let at = from;
				while (at < to) {
					const run = hooks.nextSettledDrop(track, at, to);
					if (!run || run === "pending" || run.start !== at) break;
					if (run.reason === "old" && run.maxAge !== undefined) break;
					at = run.end;
				}
				return at;
			};
			if (start >= end || walk(end - 1n, end) < end) return undefined;
			let low = start;
			let reach = end - 1n;
			while (low < reach) {
				const mid = low + (reach - low) / 2n;
				const stop = walk(mid, reach);
				if (stop >= reach) reach = mid;
				else low = stop + 1n;
			}
			return reach;
		};
		// Before lite-07: the keys a lowered start owes the drops of now, which nothing stores: below
		// where delivery first started, from where it starts now, within the ranges' start and end.
		// Mirrors the Rust `TrackRun::owed`.
		const owed = (): Run => {
			if (!record || firstStart === undefined || answer.kind !== "started") return { start: 0n, end: 0n };
			const end = bounds.endGroup === undefined ? firstStart : min(firstStart, bounds.endGroup + 1n);
			return { start: max(answer.from, floor), end };
		};
		// The next drop a lowered start owes, told already: its untold runs, or none when the step found
		// nothing to name; undefined once nothing is owed. Walks `owed` from where it left off, seeking
		// past what the wire was told through the record, so history told already costs nothing. A walk
		// below where the last one began starts over there, rejoining it once it reaches it. Mirrors the
		// Rust `TrackRun::name_owed`.
		const nameOwed = (): DropRun[] | undefined => {
			const window = owed();
			if (!record || window.start >= window.end) return undefined;
			const resumed = scanned.start <= window.start && window.start <= scanned.end;
			const from = resumed ? scanned.end : window.start;
			const gap = from < window.end ? record.firstUntold(from, window.end) : undefined;
			const run = gap && hooks.nextSettledDrop(track, gap.start, gap.end);
			// A front whose serving route has yet to answer knows no verdict there yet: the walk waits
			// on it rather than passing the gap by.
			if (run === "pending") return undefined;
			// Nothing untold is left, so no step goes here until the window moves.
			const walked = !gap
				? max(window.end, from)
				: !run
					? gap.end
					: run.reason === "skip"
						? run.end
						: spanEnd(run.end);
			const start = resumed ? scanned.start : window.start;
			const rejoined = start <= scanned.start && scanned.start <= walked;
			scanned = { start, end: rejoined ? max(walked, scanned.end) : walked };
			if (!gap) return undefined;
			if (!run) return [];
			const gaps = record.untold(run.start, walked);
			for (const told of gaps) record.tell(told.start, told.end);
			return gaps.map((told) => ({ ...run, ...told }));
		};
		// What this hop knows of the largest position, `position` the newest it saw: nothing on a
		// relay's copy its upstream has yet to answer, whatever its cache holds or wherever it ends: a
		// peer holding more than this names takes the track for another one. Mirrors the Rust
		// `TrackRun::largest`.
		const edge = (position: track.Position | undefined): Edge => {
			if (!hooks.vouchesEdge(track)) return "unknown";
			return position ? { position, ended: hooks.largestFinished(track, position) } : "empty";
		};
		const newest = () => newer(hooks.bufferedLargest(track), hooks.peekLargest(track).largest);
		let endSent = false;
		// Lite-07: the ranges no SUBSCRIBE_START answered yet, by Range ID, each as it was asked.
		const unstarted = new Map<bigint, Asked>();
		// Lite-07: placed Range IDs still to check against cached whole spans (mirrors Rust `TrackRun::skip_spanned`).
		const spannedPending = new Set<bigint>();
		const spannedCovered = new Set<bigint>();
		const spannedOpen = new Set<Getter<unknown>>();
		if (hasRanges(this.version)) {
			for (let id = 0n; id < initial; id++) {
				const range = controls.range(id);
				if (range) {
					unstarted.set(id, asked(range));
					if (placedAt(range) !== undefined) spannedPending.add(id);
				}
			}
		}
		// Lite-07: the narrowest Max Age as each outcome was given up before the first START. A held
		// OLD keeps it even once queued behind the START write; any other unjudged OLD is capped by
		// `Requested.held` alone.
		let heldNarrowest: number | undefined;
		const holdMaxAge = (maxAge: number | undefined) => {
			heldNarrowest = narrower(heldNarrowest, maxAge);
			requested.hold(maxAge);
		};
		// Use the budget when the outcome is accepted (`asked`, if captured earlier), before a control
		// update can retune it. Every outcome held before the first START contributes to its shared minimum.
		const snapshotHole = (hole: Hole, asked?: { maxAge: number | undefined }): QueuedHole => {
			if (!hasRanges(this.version)) return hole;
			const held = answer.kind === "unresolved" || answer.kind === "withheld";
			const unjudged = hole.reason === "old" && hole.maxAge === undefined;
			if (!held && !unjudged) return hole;
			const maxAge = asked ? asked.maxAge : narrower(requested.narrowest(), requested.held);
			if (held) holdMaxAge(maxAge);
			if (!unjudged) return hole;
			if (maxAge === undefined) return dropHole();
			return held ? { reason: "held-old" } : staleHole(maxAge);
		};
		// Hold `[start, end)` given up before delivery resolved, which the start names. Mirrors the Rust
		// `TrackRun::hold_hole`.
		const holdSkipped = (skipped: Runs<QueuedDrop>, start: bigint, end: bigint, run: QueuedDrop) => {
			if (hasRanges(this.version)) holdMaxAge(requested.narrowest());
			skipped.set(start, end, run);
		};
		// The end sweep owes every reported start, including history below live delivery.
		// The current window excludes retired ranges and the gaps between ranges.
		let earliest: bigint | undefined;
		// Send a range's SUBSCRIBE_START, then whatever was withheld for the first one.
		const sendStart = async (start: SubscribeStart): Promise<boolean> => {
			if (!(await controls.response(encodeSubscribeResponse(stream, { start }, this.version)))) return false;
			if (start.start !== undefined) earliest = min(earliest ?? start.start, start.start);
			if (answer.kind !== "withheld") return true;
			const { from, held } = answer;
			answer = { kind: "answered", from };
			// Empty while delivery resolves, whose own held drops go out after its starts.
			if (held.length === 0) return true;
			for (const [low, high, hole] of held) {
				const msg = holeMessage(low, high, hole);
				if (!(await controls.response(encodeSubscribeResponse(stream, msg, this.version)))) return false;
			}
			return true;
		};
		// Send `[start, end)` given up as `hole`, or hold it until a lite-07 subscription's first
		// SUBSCRIBE_START: one given up before delivery resolved, such as a group served meanwhile whose
		// stream failed, is named once it does.
		const sendHole = (start: bigint, end: bigint, hole: QueuedHole): Promise<boolean> => {
			if (answer.kind === "unresolved") holdSkipped(answer.skipped, start, end, { ...hole, start, end });
			else if (answer.kind === "withheld") {
				holdMaxAge(requested.narrowest());
				answer.held.push([start, end, hole]);
			} else
				return controls.response(encodeSubscribeResponse(stream, holeMessage(start, end, hole), this.version));
			return Promise.resolve(true);
		};
		// Lite-07: whether the track is a relay's copy that places each range only where its upstream
		// would, from that upstream's answer for it or groups proving it, so a range it placed waits
		// on no other. A copy that places ranges from whatever groups it holds, or a local track,
		// waits for where its whole feed starts. Mirrors the Rust `TrackRun::per_range`.
		const perRange = () => hasRanges(this.version) && hooks.placesAsUpstream(track);

		const history = (ask: Asked) => ask.time !== undefined && !ask.live;
		// A time reaching back past every group names misses only from its time.
		// Mirrors the Rust `Unstarted::reach`.
		const rangeReach = (ask: Asked, range: Resolved) =>
			ask.time !== undefined && !range.floored ? max(ask.time, range.start) : range.start;

		// What places ranges on the copy this run reads, with an upstream-placed copy's feed start
		// polled once per batch. Mirrors the Rust `TrackRun::placer`.
		const placer = (): Placer => {
			if (perRange()) return { kind: "upstream", feed: hooks.sourceStart(track) };
			return { kind: hooks.readsSource(track) ? "source" : "held" };
		};

		// Where a range starts once resolved to `range`: undefined for no group there, "pending" while
		// it waits on where the copy's feed starts, unless `finished`. The one rule for a range the
		// SUBSCRIBE carried and one an update added. A join can reach back into history, even past
		// groups its max expired. One placed before it was asked starts right there, on any copy,
		// unless the source knows no group can start in its range. The source answers any other from
		// its own cache or fill handler, below a
		// delivery that started before the range was asked too, but never below one resolving with
		// it in view, which passed every group it can't serve. A relay needs upstream placement to
		// vouch for history below delivery. Mirrors the Rust `Unstarted::start`.
		const rangeStart = (
			ask: Asked,
			range: Resolved,
			delivery: DeliveryStart,
			on: Placer,
			finished: boolean,
		): bigint | undefined | "pending" => {
			const from = delivery.at;
			let start: bigint | undefined;
			if (ask.joins) start = hooks.joinStart(track, range.start, NO_MAX_DELAY);
			else if (ask.joined) {
				const none = on.kind === "source" && hooks.sourceRangeStart(track, range, range.start).kind === "empty";
				if (!none) start = range.start;
			} else if (on.kind === "source") {
				const reached = rangeReach(ask, range);
				const source = hooks.sourceRangeStart(track, range, reached);
				if (source.kind === "named") start = source.at;
				else if (source.kind === "at" && history(ask)) start = max(source.floor, reached);
				else if (source.kind === "at") {
					const clamped = max(source.floor, from);
					const below = delivery.kind === "started" ? source.first : undefined;
					start = below === undefined ? clamped : min(below, clamped);
				}
			} else if ((on.kind === "upstream" || history(ask)) && range.floored) start = range.start;
			else if (on.kind === "upstream") {
				if (on.feed === "pending" && !finished) return "pending";
				// Delivery starts where another range asked, which says nothing of one from the oldest group.
				if (on.feed === "pending") start = ask.oldest ? range.start : max(range.start, from);
				else start = max(rangeReach(ask, range), on.feed ?? from);
			} else start = max(range.start, from);
			return start !== undefined && range.end !== undefined && range.end <= start ? undefined : start;
		};

		// The ranges this hop can answer at a delivery start, as in TrackRun::starts.
		const starts = function* (from: bigint, largest: Edge, before?: bigint) {
			const ids = [...unstarted.keys()].filter(
				(id) => (before === undefined || id < before) && controls.holds(id),
			);
			const resolution = hooks.servingResolvedKeys(track, ids);
			const on = placer();
			for (const [index, id] of ids.entries()) {
				const range = resolution[index];
				// An update taken while an earlier start went out may have retired it.
				const ask = unstarted.get(id);
				if (!range || !ask || !controls.holds(id) || (ask.live && largest === "unknown")) continue;
				// As a range an update adds starts (see `reportStarted`).
				const at = rangeStart(ask, range, { kind: "resolving", at: from }, on, false);
				if (at === "pending") continue;
				yield { id, at };
			}
		};

		// Lite-07: the live joins answered since the last fill probe. The history their max already
		// expired is never asked for, so it is named old here, which a wider max then reaches again.
		const joined: ({ start: bigint } & AskedJoin)[] = [];

		// Resolve delivery at `from`, `position` the newest this hop saw, then name the groups given up
		// above it while it was held back. Before lite-07 the one start answers the subscription. On
		// lite-07 each of the SUBSCRIBE's ranges resolved there is answered now; one still waiting, or
		// one following the live edge before this hop knows where it is, is answered later by
		// `reportStarted`, and the drops given up meanwhile wait for the first answer. The only way out
		// of an unresolved answer, so none leaves its held drops unsent. Mirrors the Rust
		// `TrackRun::resolve` and `TrackRun::starts`.
		const resolveStart = async (from: bigint, position: track.Position | undefined): Promise<boolean> => {
			if (answer.kind === "waiting") {
				const { skipped } = answer;
				answer = { kind: "started", from };
				if (!(await sendStart(new SubscribeStart({ id: 0n, start: from, largest: "unknown" })))) return false;
				return nameSkipped(from, skipped);
			}
			if (answer.kind !== "unresolved") throw new Error(`delivery resolves once, not when ${answer.kind}`);
			const { skipped } = answer;
			answer = { kind: "withheld", from, held: [] };
			const largest = edge(position);
			for (const { id, at } of starts(from, largest, initial)) {
				const ask = unstarted.get(id);
				unstarted.delete(id);
				if (at !== undefined && ask && !history(ask)) lowerFrom(at);
				const join = ask?.joins ?? ask?.joined;
				if (at !== undefined && join) joined.push({ start: at, ...join });
				if (!(await sendStart(new SubscribeStart({ id, start: at, largest })))) return false;
			}
			// A range an update added before this start is answered with it, before the drops held
			// for it, which a subscriber reads only once a range has started.
			if (!(await reportStarted(false))) return false;
			const resolved = answerFrom(answer);
			return resolved === undefined || nameSkipped(resolved, skipped);
		};

		// Name the runs in `skipped`, given up before delivery resolved at `start`, as they would have
		// been after it. Nothing below the start is owed. The final runs reaching up to it unbroken are
		// named all the same, so a reader filling below the start (a relay whose reader reaches lower)
		// learns nothing there exists. The rest, past a stale run, a group still held, or a key nothing
		// gave up, stay untold: naming them would send every gap in the track's history, as a lite-06
		// track keyed by timestamp holds one per group. An update that asks below the start names them
		// then, and a wider budget may still serve a stale one. On lite-07, whose ranges bound what a
		// stale verdict was judged within, a run stale under the track's own max age is final all the
		// same, since no budget reaches past it: a relay reading from the oldest group would otherwise
		// wait on it forever. Earlier drafts name a drop with no range, which a capped read could still
		// serve, so they stop there. Mirrors the Rust `TrackRun::name_skipped`, whose bound also takes in
		// the hop's cache ceiling, which a TypeScript publisher does not have.
		//
		// On lite-07, a skip run from 0 ending where those runs reach is named with them though this
		// subscription never scanned it: a live join placed at a track's first group starts its window
		// there, below which the append skipped everything, and a reader tells the track's first packet
		// only from that skip. Earlier drafts carry a skip as a drop, which proves nothing.
		const nameSkipped = async (start: bigint, skipped: Runs<QueuedDrop>): Promise<boolean> => {
			const bound = hasRanges(this.version) ? serving.maxAge : undefined;
			const finalStale = (stale: number) => bound !== undefined && stale >= bound;
			let reach = start;
			for (let i = skipped.size - 1; i >= 0; i--) {
				const range = skipped.all[i];
				if (range.start >= reach) continue;
				if (
					range.end < reach ||
					(range.reason !== "held-old" && range.maxAge !== undefined && !finalStale(range.maxAge))
				)
					break;
				reach = range.start;
			}
			if (hasSkip(this.version) && reach > 0n && hooks.skippedBelow(track, reach) === reach) {
				skipped.set(0n, reach, { ...skipHole(), start: 0n, end: reach });
				reach = 0n;
			}
			if (skipped.size === 0) return true;
			// On lite-07, a subscription can also name history ranges and placed live joins from below
			// `reach`, whose groups were already given up before delivery resolved: forward their drops too.
			const send: Run[] = [];
			const maxEnd = 1n << 64n;
			insertRun(send, reach, maxEnd);
			if (hasRanges(this.version)) {
				// A bounded time lookup owes skips from the preceding End, even before
				// the range is pinned and its requested start reflects that placement.
				const resolved = hooks.servingResolvedKeys(track, [...requested.keys()]);
				for (const [index, askedRange] of [...requested.values()].entries()) {
					const model = requestedRange(askedRange);
					// A placed live join owes what its max age expired from there, as old.
					const at = typeof model.start === "bigint" ? model.start : askedRange.start?.joined?.absolute;
					if (at === undefined) continue;
					const to = model.end !== undefined ? model.end + 1n : maxEnd;
					const range = resolved[index];
					const from = model.end !== undefined && range?.floored ? range.start : at;
					if (from < to) insertRun(send, from, to);
				}
			}
			// Below reach they stay untold: a start lowered to them owes them (see `lowerFrom`), and
			// otherwise only a rescan names them again.
			//
			// A live join starts at the oldest group held, so this can be the track's whole history. An
			// expired group's OLD names its span, so the skip of the starts inside it is not named again,
			// and the groups around it share its message rather than sending one each.
			const named = queuedDrops();
			let told = 0n;
			for (const range of skipped.all) {
				for (const gap of runGaps(send, range.start, range.end)) record?.untell(gap.start, gap.end);
				for (const part of send) {
					const from = max(max(part.start, range.start), told);
					const to = min(part.end, range.end);
					if (from >= to) continue;
					told = range.reason === "skip" ? to : spanEnd(to);
					named.set(from, told, { ...range, start: from, end: told });
				}
			}
			for (const run of named.all) if (!(await forward(run.start, run.end, run))) return false;
			return true;
		};

		// On lite-07, once delivery resolved, what the wire has yet to hear of `[0, from)` when the
		// track skipped all of it, to name as `nameSkipped` does at the join. A relay learns that skip
		// from its upstream's subscribe stream, which can land after the first group's own stream
		// resolved the join, and the cursor never yields it, since a join placed there starts its window
		// at `from`. The skip is final, so naming it late contradicts nothing. Synchronous, so a pass
		// owing nothing yields no turn. Mirrors the Rust `TrackRun::name_track_start`.
		const trackStartOwed = (): Run[] | undefined => {
			const from = answerFrom(answer);
			if (!record || from === undefined || from === 0n || !hasSkip(this.version)) return undefined;
			// The record first: once named, nothing below `from` is left untold, and only then the track's runs.
			if (record.firstUntold(0n, from) === undefined || hooks.skippedBelow(track, from) !== from)
				return undefined;
			return record.untold(0n, from);
		};

		// While the source has yet to say where its whole feed starts, `position` the newest this hop
		// saw: whether a range still unanswered, one the SUBSCRIBE carried or an update added since,
		// names a group the copy placed as its upstream answered (see `perRange`), so `resolveStart`
		// answers it now rather than wait on a live join or older history upstream still places.
		// Mirrors the Rust `TrackRun::places_any`.
		const placesAny = (position: track.Position | undefined): boolean => {
			if (!perRange()) return false;
			const known = edge(position) !== "unknown";
			const ids = [...unstarted.keys()].filter((id) => controls.holds(id));
			const resolution = hooks.servingResolvedKeys(track, ids);
			return ids.some((id, index) => resolution[index]?.floored && (known || !unstarted.get(id)?.live));
		};

		// Lite-07: resolve delivery from the lowest group served while unresolved, `position` the newest
		// this hop saw, once the source says where its feed starts, or once one of the SUBSCRIBE's
		// ranges is placed, with delivery at the floor, at or below where any range still unplaced
		// starts, so its answer later is never raised past its own start. Undefined while neither
		// holds. Mirrors the Rust `TrackRun::start`.
		const resolveServed = async (position: track.Position | undefined): Promise<boolean | undefined> => {
			if (answer.kind !== "unresolved" || answer.served === undefined) return undefined;
			let source = hooks.sourceStart(track);
			if (source === "pending" && placesAny(position)) source = floor;
			if (source === "pending") return undefined;
			const from = hooks.deliveryStart(track, { first: answer.served, source, givenUp: answer.skipped });
			return resolveStart(from, position);
		};

		// An open track may have only drops. Wait for a known edge and feed, then
		// consider every range, including replacements made before the first answer.
		const heldStart = (position: track.Position | undefined): bigint | undefined => {
			const source = hooks.sourceStart(track);
			const largest = edge(position);
			if (source === "pending" || largest === "unknown") return undefined;
			if (answer.kind === "waiting") {
				const start = bounds.startGroup;
				return start === undefined ? undefined : max(start, source ?? floor);
			}
			// A copy placing each range upstream can vouch for history below its feed.
			const base = perRange() ? floor : (source ?? floor);
			let from: bigint | undefined;
			const asked = unstarted.size;
			let waiting = asked;
			for (const { at } of starts(base, largest)) {
				waiting--;
				if (at !== undefined) from = min(from ?? at, at);
			}
			// Every range placed with no group there is an answer too, which no group follows.
			if (waiting === 0) return from ?? (asked > 0 ? base : undefined);
			// An unplaced range could start below every one answered now.
			return from !== undefined ? base : undefined;
		};

		// Lite-07: whether a range still unanswered waits on this copy's upstream to place it, which
		// answers every range once the track ends: only while the copy's source has yet to say where
		// its feed starts. Mirrors the Rust `TrackRun::awaits_upstream`.
		const awaitsUpstream = (): boolean => {
			if (!perRange()) return false;
			const held = [...unstarted.keys()].filter((id) => controls.holds(id));
			if (hooks.servingResolvedKeys(track, held).every((range) => range !== undefined)) return false;
			return hooks.sourceStart(track) === "pending";
		};

		// What a range following the edge is answered with once the track finished and `known`,
		// `edge(position)`, is still unknown: what this hop holds, since nothing more arrives to tell it
		// and only such a range must be told an edge. Any other is answered `known`. Mirrors the Rust
		// `TrackRun::settled_largest`.
		const settledLargest = (known: Edge, position: track.Position | undefined): Edge => {
			if (known !== "unknown") return known;
			if (position) return { position, ended: hooks.largestFinished(track, position) };
			return hooks.knowsEdge(track) ? "empty" : "unknown";
		};

		// Answer each range still waiting for its SUBSCRIBE_START once it resolves, or with no start
		// once nothing can resolve it (`finished`). One following the live edge also waits until this
		// hop knows where it is, unless the track finished, after which nothing more tells it. Waits
		// for delivery to resolve, which `resolveStart` does. Mirrors the Rust
		// `TrackRun::report_started`.
		const reportStarted = async (finished: boolean): Promise<boolean> => {
			const from = answerFrom(answer);
			if (from === undefined || unstarted.size === 0) return true;
			const position = newest();
			const known = edge(position);
			const settled = finished ? settledLargest(known, position) : known;
			// An update not taken yet retired one, and taking that update forgets it. In Range ID
			// order, as the Rust `TrackRun::report_started` reports them.
			const held = [...unstarted.keys()]
				.filter((id) => controls.holds(id))
				.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
			// Every range clamps against where delivery started before this batch, so one reported
			// later isn't clamped against a start an earlier join in the batch lowered.
			let lowest = from;
			let rescan = false;
			const on = placer();
			const resolution = hooks.servingResolvedKeys(track, held);
			for (const [index, id] of held.entries()) {
				// Or one taken while an earlier start went out.
				if (!controls.holds(id)) continue;
				const ask = unstarted.get(id);
				// Never answered without the largest, even once nothing else can resolve it: this hop's
				// feed answering or ending tells it.
				if (!ask) continue;
				const largest = ask.live ? settled : known;
				if (ask.live && largest === "unknown") continue;
				const range = resolution[index];
				if (!range && !finished) continue;
				let start: bigint | undefined;
				if (range) {
					const at = rangeStart(ask, range, { kind: "started", at: from }, on, finished);
					if (at === "pending") continue;
					start = at;
					if (start !== undefined && start < from) {
						// Bounded history owes earlier drops without moving live delivery.
						rescan = true;
						if (!history(ask)) lowest = min(lowest, start);
					}
				}
				unstarted.delete(id);
				const join = ask.joins ?? ask.joined;
				if (start !== undefined && join) joined.push({ start, ...join });
				if (!(await sendStart(new SubscribeStart({ id, start, largest })))) return false;
			}
			if (lowest < from) lowerFrom(lowest);
			if (rescan) hooks.rescanDrops(track);
			return true;
		};

		// Lite-07, on a track this hop knows has no group yet: answer each range starting at the
		// oldest group at once, since every group the track produces is owed, so the subscriber
		// learns the track is empty rather than wait on a group. A time start above the floor, or a
		// live join, waits for a group to place it; one at or below the floor starts where delivery
		// does. Mirrors the Rust `TrackRun::resolve_empty`.
		const resolveEmpty = async (): Promise<boolean | undefined> => {
			if (!hasRanges(this.version) || ![...unstarted.values()].some((ask) => ask.oldest)) return undefined;
			if (edge(newest()) !== "empty" || hooks.subscriberEnd(track) !== undefined) return undefined;
			if (!(await resolveStart(0n, undefined))) return false;
			for (const [id, ask] of [...unstarted]) {
				if (!ask.oldest || !controls.holds(id)) continue;
				unstarted.delete(id);
				if (!(await sendStart(new SubscribeStart({ id, start: 0n, largest: "empty" })))) return false;
			}
			return true;
		};

		// Lite-07, on a track that ended before its first group: its SUBSCRIBE_END at group 0 answers
		// every range, so none waits for a start, and nothing given up is owed. Mirrors the Rust
		// `TrackRun::answer_empty`.
		const answerEmpty = () => {
			unstarted.clear();
			answer = { kind: "answered", from: 0n };
		};

		// An unjudged OLD names the narrowest live budget, capped by `Requested.held`. A held OLD had a
		// finite Max Age when queued and shares the pre-START minimum. Mirrors the Rust `TrackRun::hole`.
		const holeMessage = (start: bigint, end: bigint, hole: QueuedHole): SubscribeResponse => {
			// The last group can still abort after SUBSCRIBE_END. While it is open,
			// give up earlier groups on this request without caching an age verdict.
			if (hole.reason === "old" || hole.reason === "held-old") {
				const boundary = hooks.subscriberEnd(track);
				if (boundary && end < finalKey(boundary)) {
					const { largest } = hooks.peekLargest(track);
					if (largest && largest.group + 1n === finalKey(boundary) && !hooks.largestFinished(track, largest))
						return givenUp(start, end, dropHole(), undefined, this.version);
				}
			}
			if (hole.reason !== "held-old") {
				// A judged one may have been held since a live range now gone asked for its max age.
				const asked = narrower(requested.narrowest(), requested.held) ?? heldNarrowest;
				return givenUp(start, end, hole, asked, this.version);
			}
			return givenUp(start, end, { reason: "old" }, narrower(heldNarrowest, requested.narrowest()), this.version);
		};

		// A drop of a group held whole names its span, `[start, max(End, start + 1))`, so the
		// subscriber accounts for the starts inside it too: no other group starts there. The
		// group is the highest one below `end`, starting at `end - 1n` or holding it in its span,
		// as the Rust `TrackState::span_end` takes it.
		const spanEnd = (end: bigint): bigint =>
			max(end, hooks.wholeEnd(track, end - 1n) ?? hooks.wholeAround(track, end - 1n)?.end ?? end);

		// The starts of the groups whose stream is still serving, which may yet send GROUP_END.
		const streaming = new Set<bigint>();

		// Give up, as `hole` says, whatever part of `[start, end)` this subscription has not been
		// served or given up yet.
		const drop = async (start: bigint, end: bigint, hole: QueuedHole): Promise<boolean> => {
			if (!record) return true;
			for (const gap of record.untold(start, end)) {
				// The starts inside a whole group whose stream is still serving are its GROUP_END's to
				// account for, which may still be on its way, or its drop's, which names its span. A
				// stream that already ended without one left them untold, so they are named here.
				const around = hooks.wholeAround(track, gap.start);
				const from = around && streaming.has(around.start) ? min(around.end, gap.end) : gap.start;
				if (from >= gap.end) continue;
				record.tell(from, gap.end);
				if (!(await sendHole(from, gap.end, hole))) return false;
			}
			return true;
		};

		// Forward a verdict the reader reached on `[start, end)`, which its record already took in, so
		// nothing went out over it. A drop of a group held whole names its span, past any start told
		// already. Mirrors the Rust `TrackRun::tell_span`.
		const forward = async (start: bigint, end: bigint, hole: QueuedHole): Promise<boolean> => {
			if (!record || start >= end) return true;
			const span = hole.reason === "skip" ? end : spanEnd(end);
			// A start inside the span may be told already, which no message names twice.
			const rest = record.firstUntold(end, span);
			const until = rest?.start === end ? rest.end : end;
			record.tell(start, until);
			return (await sendHole(start, until, hole)) && drop(until, span, hole);
		};

		// The track's exclusive final boundary. A Rust subscriber feeds SUBSCRIBE_END
		// straight into finish_at, so it must name the track's boundary (which counts
		// datagram sequences too), not the delivered range: a subscription cap can hold
		// produced groups back. The latest() fallback covers a subscription torn down
		// before the producer declared it.
		// Lite cannot name a frame, so a mid-group end rounds up past its group, whose own
		// stream FIN says where it stops.
		const boundary = () => {
			const end = hooks.subscriberEnd(track);
			return end ? finalKey(end) : (hooks.latestKey(track) ?? -1n) + 1n;
		};

		// Declare the boundary immediately; groups below it can still be in flight.
		const sendEnd = async (): Promise<boolean> => {
			endSent = true;
			if (!emitRange) return true;
			// Lite-05/06 carry the name's datagrams on this subscription, keyed in the groups' space:
			// the end covers the highest datagram sent, everything above the stream's own end is
			// dropped, and no later datagram goes out. Keys below the stream's own end stay open,
			// since its groups may be in flight.
			let end = boundary();
			const { carried } = serving;
			if (carried) {
				const settled = carried.sent.settle(end);
				carried.consumer.close();
				end = settled.end;
				if (settled.span) {
					const [from, to] = settled.span;
					if (!(await drop(from, to, dropHole()))) return false;
				}
			}
			return controls.response(encodeSubscribeResponse(stream, { end: new SubscribeEnd(end) }, this.version));
		};

		// The FIN tells the subscriber every group is accounted for, so it waits until each group
		// stream finished or reset. False once the subscriber left instead, which cancels whatever
		// is still queued. `race`, since this repeats per batch of drops against the subscription's end.
		const drained = async (): Promise<boolean> => {
			const done = Symbol("drained");
			const end = await race([Promise.all(groups).then(() => done), controls.ended]);
			if (end instanceof Error) throw end;
			return end === done;
		};
		// Lite-07: true once every group settled, or `undefined` once a control is there to take,
		// its FIN or failure included. An update may move a stop a group is parked at, which only
		// the loop applies, so the drain waits for it no longer. Each wait is disposed once it
		// wakes, so updates that leave a group parked leave nothing behind.
		const drainedOrControl = async (): Promise<true | undefined> => {
			for (;;) {
				if (controls.pending()) return undefined;
				if (groups.size === 0) return true;
				const dispose: Dispose[] = [];
				await new Promise<void>((resolve) => {
					dispose.push(
						controls.changed(resolve),
						groupEnded.changed(() => resolve()),
					);
				});
				for (const close of dispose) close();
			}
		};
		// One ranking for the whole subscription, shared by every group it serves.
		const priority = new Priority(track, publisher);
		// Lite-07: the policy and budget of the live range with Range ID `id`, as the latest update
		// left it, so a retuned max moves a group already going out. Mirrors the Rust `Steering::of`.
		const rangeSteering = (id: bigint) => {
			const range = controls.range(id);
			if (!range) return undefined;
			const max = range.start?.live?.max ?? range.start?.joined?.max;
			return { policy: policyOf(range), budget: typeof max === "number" ? max : NO_MAX_DELAY };
		};
		// Lite-07: a group goes out at the top of the live ranges still wanting it, falling as it ages
		// past the ones above, so its stream ranks by its own policy. The ranges covering it are read
		// again each time it is ranked, so an update that adds a range over it, or re-adds its span
		// under a new Range ID, moves it, as the Rust `Steer::inflight` does. So does a range placed
		// meanwhile: a live join waiting on its upstream's answer covers every group up to its end.
		const placements = hooks.placements(track);
		const rankingOf = (group: group.Consumer): Ranking | undefined => {
			if (!hasRanges(this.version)) return undefined;
			const expiry = hooks.groupExpiry(group);
			// The widest budget the group is known to have aged past, which only grows.
			let aged: number | undefined;
			return {
				policy: (whole) => {
					const covers = hooks.servingCovering(track, group.start).map(([id]) => id);
					for (;;) {
						const { policy, lasts } = groupPolicy({ whole, steering: rangeSteering }, covers, aged);
						if (lasts === undefined || !expiry?.aged?.(lasts)) return policy;
						aged = lasts;
					}
				},
				changed: [...(expiry?.changed ?? []), placements],
			};
		};

		// Every group this subscription started serving, until its stream finishes or resets.
		const groups = new Set<Promise<void>>();
		// Bumped each time one of `groups` ends.
		const groupEnded = new Signal(0);
		const drops = new Signal(0);
		// Groups whose stream failed, with why, for the control stream to name, as runs: a group held
		// whole names its span. One whose GROUP_END went out (`ended`) names it whole: the record holds
		// starts inside it as told that the lost stream may never tell. Mirrors the Rust `Dropped`.
		const pendingDrops: { start: bigint; end: bigint; ended: boolean; hole: QueuedHole }[] = [];
		// Lite-07: the starts inside whole groups' spans whose GROUP_END a reset may have cut, to name
		// again as a skip. Mirrors the Rust `GroupOutcomes::cut`.
		const pendingCuts: Run[] = [];
		// Lite-07: the starts inside whole groups' spans whose stream reset before any GROUP_END told
		// them, to skip unless named already. Mirrors the Rust `GroupOutcomes::unended`.
		const pendingUnended: Run[] = [];

		// Cancels groups still queued for a stream slot. Only the subscriber leaving counts:
		// a track that ran out of groups still has to flush the ones already queued, and the
		// caller FINs the subscribe stream to say so.
		let finished = false;
		// Lite-07: the subscriber cleanly FIN'd its send half (no further updates).
		let peerFin = false;
		// Lite-07: the starts a range placed at a position names strictly inside the span of a group
		// held whole that no whole range covers. Synchronous, so a pass owing nothing yields no turn.
		// Mirrors the Rust `TrackRun::skip_spanned`.
		const spannedOwed = (): Run[] | undefined => {
			spannedOpen.clear();
			if (!record || spannedPending.size === 0) return undefined;
			const owed: Run[] = [];
			const done: bigint[] = [];
			const covered: bigint[] = [];
			const stops = bounds.stops.peek();
			for (const id of spannedPending) {
				const range = controls.range(id);
				if (!range) {
					done.push(id);
					continue;
				}
				const at = placedAt(range);
				if (at === undefined) {
					done.push(id);
					continue;
				}
				const span = hooks.wholeAround(track, at);
				if (!span) {
					const open = hooks.openAround(track, at);
					if (open) spannedOpen.add(open);
					continue;
				}
				// A range covering the group whole tells these starts with its GROUP_END;
				// a frame-limited slice ends with bare FIN and no GROUP_END.
				if (hooks.servingHolds(track, span.start) && !stops.has(span.start)) {
					covered.push(id);
					continue;
				}
				const [, to] = rangeBounds(range);
				const end = to === undefined ? span.end : min(span.end, to);
				if (at < end) {
					for (const gap of record.untold(at, end)) {
						record.tell(gap.start, gap.end);
						owed.push(gap);
					}
				}
				done.push(id);
			}
			for (const id of done) spannedPending.delete(id);
			for (const id of covered) {
				spannedPending.delete(id);
				spannedCovered.add(id);
			}
			return owed.length > 0 ? owed : undefined;
		};

		let armed: ReturnType<typeof armSubscription> | undefined;
		// Park until the subscription changes, from the wait armed this pass if any.
		const park = () => armed?.woke ?? waitForSubscription(controls, track, drops, spannedOpen);
		let unsubscribe!: () => void;
		const unsubscribed = new Promise<void>((resolve) => {
			unsubscribe = resolve;
		});
		// Unlike `unsubscribed`, settles however the run ends: a group parked at a stop waits on an
		// update, which no longer comes.
		let end!: () => void;
		const ended = new Promise<void>((resolve) => {
			end = resolve;
		});
		try {
			for (;;) {
				for (const { start, end } of pendingCuts.splice(0)) {
					record?.tell(start, end);
					if (!(await sendHole(start, end, skipHole()))) return false;
				}
				// The cache's hole walk passes over a whole group's span, so nothing else would name these.
				for (const { start, end } of pendingUnended.splice(0)) {
					for (const gap of record?.untold(start, end) ?? []) {
						record?.tell(gap.start, gap.end);
						if (!(await sendHole(gap.start, gap.end, skipHole()))) return false;
					}
				}
				if (pendingDrops.length > 0) {
					for (const { start, end, ended, hole } of pendingDrops.splice(0)) {
						// The rest of the span is told with it, but for the starts told already; the served
						// start keeps its record.
						const untold = record?.untold(start + 1n, end) ?? [];
						for (const gap of untold) record?.tell(gap.start, gap.end);
						const named = [{ start, end: ended || !record ? end : start + 1n }];
						if (!ended) for (const gap of untold) insertRun(named, gap.start, gap.end);
						for (const run of named) if (!(await sendHole(run.start, run.end, hole))) return false;
					}
				}
				// While a range waits for its START, the wait below is armed before `reportStarted` reads
				// what this hop knows, so an answer landing while this pass awaits still wakes it.
				armed?.dispose();
				armed = unstarted.size > 0 ? armSubscription(controls, track, drops) : undefined;
				if (!(await reportStarted(false))) return false;
				// Control before data, matching the Rust publisher: every control decoded while
				// the loop was parked applies to the next pop, never to one already made. This
				// drain is synchronous, so nothing the decoder holds can land between the pop
				// below and its frame range.
				const control = controls.take();
				if (control) {
					switch (control.kind) {
						case "fin":
							peerFin = true;
							// Already finished and waiting for updates or FIN: close cleanly now.
							if (finished) return true;
							continue;
						case "done":
							// The subscriber left. Its queued groups are pointless now, which
							// the finally below acts on since `finished` stays false. On lite-07 it
							// also FINs once it read a finished track's tail, which ends the
							// subscription as finished.
							return finished;
						case "error":
							throw control.error;
						case "update": {
							// An update may reach the finished track's history, so it is served again.
							finished = false;
							const update = control.update;
							if (hasRanges(this.version)) {
								// A range retired before its start resolved is owed no SUBSCRIBE_START.
								for (const id of control.applied.retired) {
									unstarted.delete(id);
									spannedPending.delete(id);
									spannedCovered.delete(id);
								}
								for (const [id, range] of control.applied.added) {
									unstarted.set(id, asked(range));
									if (placedAt(range) !== undefined) spannedPending.add(id);
								}
								for (const id of spannedCovered) spannedPending.add(id);
								spannedCovered.clear();
							}
							console.debug(`subscribe update: broadcast=${broadcast} track=${track.name}`);
							// `cursorFloor` pins an unfloored pre-06 SUBSCRIBE to the latest
							// group, so an update that drops a named floor re-pins there too. On
							// an empty track the next group is the latest, whatever its key.
							// Lite-06 encodes an absent start as no floor, so one that had a floor above
							// 0 drops back to 0: the cursor only rises on its own, and a finished group
							// below the old floor (a quiet catalog) is never served otherwise. One at 0
							// already keeps where delivery started, as the Rust `lower_floor` does.
							const requested = bounds.startGroup;
							// Lite-07 keeps its cursor at zero. Only an answered range lowers delivery.
							const start = hasRanges(this.version)
								? undefined
								: update.startGroup === undefined &&
										requested !== undefined &&
										!resolvesStart(this.version)
									? (hooks.latestKey(track) ?? 0n)
									: (update.startGroup ??
										(resolvesStart(this.version) && requested !== undefined && requested > 0n
											? 0n
											: undefined));
							if (start !== undefined) {
								floor = start;
								// Before SUBSCRIBE_START nothing is owed yet; the start accounts for it.
								// A lowered floor owes the groups it newly asks for, so the end sweep
								// covers them. A raised one sends no early drop: the subscriber already
								// stops owing below its floor, and a later update may lower it again to
								// ask for the groups the wire was told nothing of.
								// A bounded time lookup only owes its own placed span.
								if (
									!hasRanges(this.version) ||
									control.applied.added.length === 0 ||
									control.applied.added.some(
										([, range]) => range.start?.time === undefined || range.end === undefined,
									)
								) {
									lowerFrom(start);
								}
							}
							// An update starts the walk of what is owed over: moving the cursor may leave keys
							// the walk passed untold again. The walk seeks past what is told, so going over it
							// again costs nothing there.
							scanned = { start: 0n, end: 0n };
							// A budget update places a lite-06 join afresh. As at the first START, name only
							// the final run immediately below it. A wider budget can still serve cached groups
							// or reverse stale verdicts, but it cannot undo a DROP on the wire. Leave earlier
							// gaps untold until owed to avoid a drop per timestamp. Mirrors TrackRun::name_history.
							if (
								answer.kind === "started" &&
								resolvesStart(this.version) &&
								update.startGroup === undefined &&
								update.maxDelay !== maxDelay
							) {
								const budget = update.maxDelay ?? NO_MAX_DELAY;
								const cap = update.endGroup === undefined ? undefined : update.endGroup + 1n;
								// Nor at or past the first key a relay's copy has yet to account for, which its
								// upstream may still deliver (`joinStart` stops there).
								const placed = min(
									min(
										hooks.freshStart(track, floor, budget, cap),
										hooks.joinStart(track, floor, budget, true),
									),
									answer.from,
								);
								const vouched = hooks.joinStart(track, floor, NO_MAX_DELAY, true);
								const reach = finalReach(vouched, placed);
								if (reach !== undefined) {
									for (const gap of record?.untold(reach, placed) ?? []) {
										record?.tell(gap.start, gap.end);
										if (!(await sendHole(gap.start, gap.end, dropHole()))) return false;
									}
								}
							}
							maxDelay = update.maxDelay;
							bounds.startGroup = update.startGroup;
							bounds.startFrame = update.startFrame;
							bounds.endGroup = update.endGroup;
							bounds.endFrame = update.endFrame;
							if (hasRanges(this.version)) serving.placeFrames();
							moveCursor();
							// A microtask is too short: decoding one framed update crosses several
							// awaits, each of which can requeue behind the serving continuation. A
							// task boundary usually lets the decoder finish whatever the transport
							// already delivered before the next group pop. It orders nothing: an update
							// decoded later applies from the pop after it. Updates are rare, so groups
							// do not pay this scheduling cost on the normal path.
							await yieldNow();
							continue;
						}
					}
				}

				// One step of what a lowered start owes per pass, after the controls, as the Rust
				// `poll_step` takes it: an update raising the start or moving the end applies before the
				// next step.
				const owedRuns = nameOwed();
				if (owedRuns) {
					for (const run of owedRuns) if (!(await sendHole(run.start, run.end, run))) return false;
					// A long walk over history with nothing to name lets the host's other work run.
					const yielded = replayBudget.poll();
					if (yielded !== undefined) await yielded;
					continue;
				}

				// Exactly-once arrival-order serving. This synchronous package-internal pop
				// and frameRange call are the operation's linearization point.
				// Popping or filtering a group removes the subscriber's view of its edge.
				// A relay can hold just the first group of a backlog its source already
				// answered past, so the source's largest says where the live feed is.
				const held = answer.kind === "waiting" ? answer.first : undefined;
				const largest =
					(answer.kind === "waiting" || answer.kind === "unresolved") && hasLargest(this.version)
						? newer(held?.largest, newest())
						: undefined;
				// Lite-05/06 hold their first group until the source says where its feed starts (below);
				// lite-07 serves its groups meanwhile, so a range waiting on its start holds back no
				// other's, and resolves from the lowest it served once it can.
				if (answer.kind === "unresolved" && answer.served !== undefined) {
					const resolved = await resolveServed(largest);
					if (resolved === false) return false;
					if (resolved) continue;
				}
				const trackStart = trackStartOwed();
				if (trackStart) {
					for (const gap of trackStart) if (!(await forward(gap.start, gap.end, skipHole()))) return false;
					continue;
				}
				// Before the pop below, with no await between, so it bounds the group popped. A stop decides
				// whether a GROUP_END tells the starts inside its group's span.
				if (serving.placeFrames()) {
					for (const id of spannedCovered) spannedPending.add(id);
					spannedCovered.clear();
				}
				const spanned = spannedOwed();
				if (spanned) {
					for (const gap of spanned) if (!(await sendHole(gap.start, gap.end, skipHole()))) return false;
					continue;
				}
				if (spannedOpen.size > 0 && armed) armed.add(spannedOpen);
				// Last before the read below probes the fills, with no await between, so no key goes past
				// its max in between unnamed.
				const old: (Run & Hole)[] = [];
				for (const { start, end, max } of joined) {
					for (const run of hooks.unasked(track, start, end, max)) {
						for (const gap of record?.untold(run.start, run.end) ?? []) {
							record?.tell(gap.start, gap.end);
							old.push({ ...run, ...gap });
						}
					}
				}
				if (old.length > 0) {
					for (const run of old) if (!(await sendHole(run.start, run.end, run))) return false;
					continue;
				}
				joined.length = 0;
				// So that none of the groups read is judged by its max as the latest group alone.
				serving.keepJoined();
				if (answer.kind === "waiting") answer.first = undefined;
				const recv = held
					? ({ kind: "group", group: held.group } as const)
					: hooks.tryRecvGroup(track, emitRange);
				if (answer.kind === "answered" && recv.kind !== "drop" && recv.kind !== "group") requested.release();
				switch (recv.kind) {
					case "error":
						throw recv.error;
					case "drop": {
						// Below where delivery starts, only a final run reaching up to it is named, as at the
						// join: one learned after the start resolved still tells the subscriber the start's
						// group has nothing before it. The rest stays untold until a start lowered to it owes
						// it, a stale one too, which a wider budget may still serve. Mirrors the Rust
						// `TrackRun::poll_forward_drop`.
						const floor = dropFloor();
						let start = recv.start;
						if (floor !== undefined && start < floor && (recv.end < floor || recv.maxAge !== undefined)) {
							record?.untell(start, min(recv.end, floor));
							start = min(floor, recv.end);
						}
						if (start >= recv.end) continue;
						const hole = snapshotHole(recv);
						if (answer.kind === "waiting" || answer.kind === "unresolved")
							holdSkipped(answer.skipped, start, recv.end, { ...hole, start, end: recv.end });
						else if (answer.kind !== "legacy" && !(await forward(start, recv.end, hole))) return false;
						continue;
					}
					case "idle":
						// A lite-07 window whose bounded ranges all resolved empty owes nothing: say so at
						// once, and the subscription ends as covered below. No group would ever answer it.
						if (answer.kind === "unresolved") {
							const end = hooks.servingEnd(track);
							if (end !== undefined && hooks.servingRuns(track, 0n, end).length === 0) {
								if (!(await resolveStart(end, largest))) return false;
								continue;
							}
						}
						// A declared end goes out while lower groups are still being produced.
						if (!endSent && hooks.subscriberEnd(track) !== undefined) {
							if (!(await sendEnd())) return false;
							continue;
						}
						// Lite-07 keeps a covered subscription open for an update. One none of whose groups
						// can be served has no group to resolve its start: answer it now, as the Rust
						// publisher does, and the loop then names what it held back.
						if (answer.kind === "unresolved" && answer.served === undefined) {
							const end = hooks.servingEnd(track);
							const runs = end === undefined ? [] : hooks.servingRuns(track, 0n, end);
							const given: Run[] = [];
							for (const range of answer.skipped.all) insertRun(given, range.start, range.end);
							if (
								runs.length > 0 &&
								runs.every((run) => runGaps(given, run.start, run.end).length === 0)
							) {
								if (!(await resolveStart(runs[0].start, largest))) return false;
								continue;
							}
						}
						if (answer.kind === "unresolved" && answer.served === undefined) {
							const empty = await resolveEmpty();
							if (empty === false) return false;
							if (empty) continue;
						}
						if (
							(answer.kind === "waiting" ||
								(answer.kind === "unresolved" && answer.served === undefined)) &&
							answer.skipped.size > 0
						) {
							const from = heldStart(largest);
							if (from !== undefined) {
								if (!(await resolveStart(from, largest))) return false;
								continue;
							}
						}
						// Lite-07 SUBSCRIBE + FIN: once every bounded range is resolved,
						// accounted for, and every group stream has finished, close cleanly.
						if (
							keepsSubscribeOpen(this.version) &&
							peerFin &&
							requested.end() !== undefined &&
							answer.kind === "answered" &&
							unstarted.size === 0 &&
							groups.size === 0 &&
							pendingDrops.length === 0 &&
							pendingCuts.length === 0 &&
							pendingUnended.length === 0 &&
							record
						) {
							const end = hooks.servingEnd(track);
							if (
								end !== undefined &&
								hooks
									.servingRuns(track, 0n, end)
									.every((run) => record.untold(run.start, run.end).length === 0)
							) {
								finished = true;
								return true;
							}
						}
						await park();
						continue;
					case "boundary":
						// The producer finished but is still holding groups above the cap.
						// Declare the boundary, then wait for an update to release them.
						if (!endSent) {
							if (!(await sendEnd())) return false;
							continue;
						}
						// None of what the range asks for exists, which a start past it says: the subscriber ends
						// a bounded read on that, and an update may still raise the cap to the groups above.
						if (
							answer.kind === "waiting" &&
							bounds.endGroup !== undefined &&
							hooks.sourceStart(track) !== "pending"
						) {
							if (!(await resolveStart(bounds.endGroup + 1n, undefined))) return false;
							continue;
						}
						if (
							keepsSubscribeOpen(this.version) &&
							peerFin &&
							requested.end() !== undefined &&
							answer.kind === "answered" &&
							unstarted.size === 0 &&
							groups.size === 0 &&
							pendingDrops.length === 0 &&
							pendingCuts.length === 0 &&
							pendingUnended.length === 0 &&
							record
						) {
							const end = hooks.servingEnd(track);
							if (
								end !== undefined &&
								hooks
									.servingRuns(track, 0n, end)
									.every((run) => record.untold(run.start, run.end).length === 0)
							) {
								finished = true;
								return true;
							}
						}
						await park();
						continue;
					case "done": {
						// A relay's copy places a range only as its upstream would, so one its upstream has yet
						// to answer may start below every group held: nothing it owes is final until then.
						if (awaitsUpstream()) {
							await park();
							continue;
						}
						// Lite-07 sends no FIN to say nothing was served, so a track that ended before
						// delivery resolved still says where it starts, at or below any group served; the
						// drops below then account for the rest. One that ended before its first group is
						// answered by its SUBSCRIBE_END at 0 alone.
						if (answer.kind === "unresolved") {
							const fin = boundary();
							if (fin === 0n) answerEmpty();
							else {
								const first = hooks.servingRuns(track, 0n, fin)[0]?.start ?? fin;
								const from = answer.served === undefined ? first : min(first, answer.served);
								if (!(await resolveStart(from, largest))) return false;
								continue;
							}
						}
						// Nothing arrives to resolve a range still waiting on the live feed.
						if (!(await reportStarted(true))) return false;
						// Name every key from the start to the end this subscription never
						// got. A cap below the end bounds what the subscriber is owed, as on its side.
						const from = answerFrom(answer);
						if (from !== undefined) {
							// A key the publisher declared skipped went out as a skip already; one
							// it never declared might have existed, so it is not found.
							const unserved = dropHole();
							// Only the groups inside the ranges are owed.
							for (const run of hooks.servingRuns(track, min(from, earliest ?? from), boundary())) {
								if (!(await drop(run.start, run.end, unserved))) return false;
							}
						}
						if (!endSent) {
							if (!(await sendEnd())) return false;
							continue;
						}
						const drain = keepsSubscribeOpen(this.version) ? await drainedOrControl() : await drained();
						if (drain === undefined) continue;
						if (!drain) return false;
						if (pendingDrops.length > 0 || pendingCuts.length > 0 || pendingUnended.length > 0) continue;
						// Lite-07 keeps the stream open past SUBSCRIBE_END until the subscriber FINs
						// (unless the subscriber already FIN'd a bounded SUBSCRIBE).
						if (keepsSubscribeOpen(this.version) && !peerFin) {
							finished = true;
							if (!controls.pending()) await waitForControl(controls);
							continue;
						}
						finished = true;
						return true;
					}
					case "group":
						break;
				}

				const group = recv.group;
				// Never a second stream for a key this subscription already accounted for (served,
				// sent as a datagram, or dropped, stale or not): a subscriber settles every drop for good,
				// and a reader wider than a stale one asks for the group with a request of its own.
				if (record?.told(group.start)) {
					group.close();
					continue;
				}
				const range = frameRange(bounds, group.start);

				if (answer.kind === "waiting") {
					// A group stream can beat the upstream START on its own stream, and resolving
					// from the group alone would give up the backlog that START still promises.
					const source = hooks.sourceStart(track);
					if (source === "pending") {
						answer.first = { group, largest };
						await park();
						continue;
					}
					// A group given up, or held and not servable, cannot be where the feed starts. A
					// lite-06 live join with a bounded budget owes nothing that budget does not still
					// read, so it starts at the lowest group held unread, never where a relay's copy
					// started its feed, which would owe every drop above. An unbounded join reads all
					// the copy vouches for, so the feed start stands. Mirrors the Rust `TrackRun::start`.
					const boundedJoin =
						resolvesStart(this.version) && bounds.startGroup === undefined && maxDelay !== null;
					const from = hooks.deliveryStart(track, {
						first: group.start,
						source: boundedJoin ? undefined : source,
						givenUp: answer.skipped,
					});
					// A later group above an explicit floor is still delivered, so the cursor stays put.
					// A pre-06 subscribe that named no group is the exception: an absent
					// Group Start is the latest group, and this key becomes the floor.
					// Lite-06 encodes a floor of group 0 as 0, so an omitted start is not pinned.
					if (bounds.startGroup === undefined && !resolvesStart(this.version)) raiseFloor(from);
					if (!(await resolveStart(from, largest))) return false;
				} else if (answer.kind === "unresolved") {
					answer.served = answer.served === undefined ? group.start : min(answer.served, group.start);
					// Resolved before the group goes out when the source already answered, so its START
					// leads the group's stream.
					if ((await resolveServed(largest)) === false) return false;
				}
				// A group a wider budget re-offers below the start starts delivery there.
				if (dropFloor() !== undefined) lowerFrom(group.start);
				record?.tell(group.start, group.start + 1n);
				streaming.add(group.start);

				let atReset: { maxAge: number | undefined } | undefined;
				let whole = false;
				const options: RunGroup = {
					sub,
					group,
					givenUp: new GivenUp(group),
					stamp,
					compress,
					meta,
					priority,
					ranking: rankingOf(group),
					carried: meta ? undefined : { track: hooks.subscriberDemand(track), group: group.start },
					unsubscribed,
					start: range.start,
					end: range.end,
					stops: hasRanges(this.version) ? { at: bounds.stops, ended } : undefined,
					// The starts inside a group sent whole are accounted for by its GROUP_END, so the
					// end-of-track scan never drops them.
					ended: (end) => {
						whole = true;
						if (end > group.start + 1n) record?.tell(group.start + 1n, end);
					},
					cut: (start, end) => {
						if (answer.kind === "unresolved" || answer.kind === "withheld")
							holdMaxAge(requested.narrowest());
						pendingCuts.push({ start, end });
						drops.update((revision) => revision + 1);
					},
					unended: (start, end) => {
						pendingUnended.push({ start, end });
						drops.update((revision) => revision + 1);
					},
					resetting: () => {
						atReset ??= { maxAge: requested.narrowest() };
					},
				};
				// The FIN waits for every stream to finish or reset, including one that has not opened yet.
				// A stream reset to make room fails the group like any other reset, so it is dropped,
				// unless a lite-07 reset delivered its header, which accounts for the group.
				const task = (async () => {
					const writer = await this.#openGroup(options);
					let failed: Error | undefined;
					try {
						failed = writer instanceof Error ? writer : await this.#serveGroup(writer, options);
					} finally {
						options.givenUp.close();
						streaming.delete(group.start);
					}
					if (failed && emitRange) {
						const end = max(group.end ?? group.start, group.start + 1n);
						// A group that went stale names the budget it was judged under, a superseded or skipped
						// one says so, and any other failure is dropped for this subscription alone.
						const budget = group.staleUnder;
						const hole = snapshotHole(budget === undefined ? holeOf(failed) : staleHole(budget), atReset);
						pendingDrops.push({ start: group.start, end, ended: whole, hole });
						drops.update((revision) => revision + 1);
					}
				})();
				groups.add(task);
				void task.finally(() => {
					groups.delete(task);
					groupEnded.update((ended) => ended + 1);
					if (groups.size === 0) drops.update((revision) => revision + 1);
				});
			}
		} finally {
			armed?.dispose();
			// A group held for the upstream START has no one left to read it.
			if (answer.kind === "waiting") answer.first?.group.close();
			if (!finished) unsubscribe();
			end();
			// A lite-07 subscriber FINs once it read the finished track's tail, or once it wants
			// nothing more, even while a reply is still being written. Either way the groups still
			// waiting for a slot are cancelled, but an opened stream may be a final group whose FIN
			// is still being acknowledged, so a draining close still waits for it; a reader that
			// wants none of it resets it.
			if (keepsSubscribeOpen(this.version) && groups.size > 0)
				void this.owe(Promise.allSettled(groups).then(() => undefined));
			priority.close();
		}
	}

	/**
	 * Answers a TRACK stream (0x6) with a single TRACK_INFO, then FINs.
	 *
	 * The open stream is interest in the track, held until the requester closes its side,
	 * so demand holds while the requester moves on to SUBSCRIBE. Only the reply is owed.
	 *
	 * @internal
	 */
	async runTrackInfo(msg: TrackMessage, stream: Stream) {
		const hold = new AbortController();
		// Armed before the first check and held until the answer is acknowledged, so a grant
		// that shrinks while the answer is blocked on flow control resets it, never sends it.
		const watch = this.#gate.watch(msg.broadcast, () => {
			console.debug(`track info revoked: broadcast=${msg.broadcast} track=${msg.track}`);
			hold.abort();
			stream.writer.reset(unauthorized(msg.broadcast));
		});
		if (watch.revoked()) {
			watch.dispose();
			hold.abort();
			stream.writer.reset(unauthorized(msg.broadcast));
			return;
		}
		// Watched from the start, so a requester leaving while the reply is still blocked on
		// flow control lets go of the track too.
		void stream.reader.done().then(
			(fin) => {
				hold.abort();
				if (fin) return;
				// TRACK is the requester's only message, so more breaks the session, as in Rust.
				const violation = new ProtocolViolation("data after TRACK");
				closeViolation(this.#quic, violation);
				stream.abort(violation);
			},
			() => hold.abort(),
		);
		try {
			const front = await this.#resolve(msg, hold.signal);

			let info = await this.#resolveTrackInfo(front, msg.track, hold.signal);
			let datagrams: datagram.Consumer | undefined;
			// Lite-05/06: a name with no stream track is answered for its datagram track.
			if (info === undefined) {
				if (!hasDatagrams(this.version) || hasDatagramTracks(this.version)) {
					throw new NotFound(`track ${msg.track}`);
				}
				const asked = front.datagrams(msg.track);
				try {
					info = trackInfoMessage(
						datagramTrackInfo(await untilAborted(asked.info(), hold.signal)),
						this.version,
					);
				} catch (err) {
					asked.close();
					throw err;
				}
				datagrams = asked;
			}
			// Lite-05/06: the name's datagram track, read from this answer on, held for the
			// SUBSCRIBE alongside, beside a stream track too.
			if (hasDatagrams(this.version) && !hasDatagramTracks(this.version)) {
				datagrams ??= wireOf(front).liveDatagrams(msg.track);
			}
			if (datagrams) this.#holdDatagrams(datagrams, hold.signal);
			if (watch.revoked()) throw unauthorized(msg.broadcast);
			await info.encode(stream.writer, this.version);
			console.debug(`track info: broadcast=${msg.broadcast} track=${msg.track}`);
			stream.writer.close();
			await acknowledged(stream.writer);
		} catch (err) {
			hold.abort();
			console.debug(`track unknown: broadcast=${msg.broadcast} track=${msg.track}`);
			stream.writer.reset(servedError(error(err)));
		} finally {
			watch.dispose();
		}
	}

	/**
	 * Answers a TRACKS stream (0x8): the broadcast's listed tracks, SYNCED, then each change,
	 * until the broadcast ends (FIN) or a newer listing of it on this session replaces this one.
	 *
	 * Each listing queues the broadcast's whole listed set, so the session lists each broadcast
	 * once: a newer listing replaces the older rather than being refused, since a subscriber
	 * that stops listing and lists again can open the new stream before we see the old one
	 * close. The requester's FIN or reset cancels it. Not owed: it lasts as long as the broadcast.
	 *
	 * @internal
	 */
	async runTracks(msg: TracksMessage, stream: Stream, peerSetup?: Signal<Setup | undefined>) {
		const cancel = new AbortController();
		const watch = this.#gate.watch(msg.broadcast, () => {
			console.debug(`tracks revoked: broadcast=${msg.broadcast}`);
			cancel.abort(unauthorized(msg.broadcast));
		});
		// TRACKS is the requester's only message: its FIN or reset ends the listing.
		void stream.reader.done().then(
			(fin) => {
				if (fin) {
					cancel.abort(new StreamError(StreamCode.Cancel, { message: "listing cancelled" }));
					return;
				}
				const violation = new ProtocolViolation("data after TRACKS");
				closeViolation(this.#quic, violation);
				cancel.abort(violation);
			},
			(err: unknown) => cancel.abort(error(err)),
		);
		let tracks: broadcast.Tracks | undefined;
		try {
			if (watch.revoked()) throw unauthorized(msg.broadcast);
			const front = await this.#resolve(msg, cancel.signal);

			const resync = await trackResync(peerSetup, cancel.signal);
			tracks = wireOf(front).tracks(this);
			console.debug(`tracks: broadcast=${msg.broadcast}`);
			for (;;) {
				// Pull an event only once the last is written, so a stalled requester's changes
				// collapse in the listing's queue rather than pile up here.
				const event = await untilAborted(
					resync ? hooks.nextTracksUpdate(tracks) : tracks.next(),
					cancel.signal,
				);
				if (!event) break;
				await untilAborted(
					encodeTracksEvent(stream.writer, tracksEvent(event, this.version), this.version),
					cancel.signal,
				);
			}
			stream.writer.close();
		} catch (err) {
			const e = cancel.signal.aborted ? error(cancel.signal.reason) : error(err);
			console.debug(`tracks end: broadcast=${msg.broadcast} error=${reason(e)}`);
			stream.writer.reset(servedError(e));
		} finally {
			tracks?.close();
			watch.dispose();
		}
	}

	// Hold `consumer`'s track from its position for the SUBSCRIBE alongside until `hold`
	// aborts, as a passive observer in place of `consumer`. The track holds each datagram for
	// only 20 ms, so a SUBSCRIBE arriving later skips what expired.
	#holdDatagrams(consumer: datagram.Consumer, hold: AbortSignal) {
		const held = hooks.observeDatagramConsumer(consumer);
		consumer.close();
		this.#heldDatagrams.add(held);
		const release = () => {
			this.#heldDatagrams.delete(held);
			held.close();
		};
		if (hold.aborted) release();
		else hold.addEventListener("abort", release, { once: true });
	}

	// `consumer`, or a clone of the oldest hold of the same track, read from that hold's answer on.
	// Several TRACKs of one track may be open, and the SUBSCRIBE could follow any of them, so it
	// reads from the earliest answer: a replay only duplicates, a later one would lose.
	#adopt(consumer: datagram.Consumer): datagram.Consumer {
		for (const held of this.#heldDatagrams) {
			if (!hooks.datagramSameTrack(held, consumer)) continue;
			consumer.close();
			return held.clone();
		}
		return consumer;
	}

	// Resolve (and cache) a track's immutable TRACK_INFO by asking the application.
	// `resolveTrackInfo` triggers a TrackRequest the app answers with accept(TrackInfo);
	// only the immutable properties are needed (not the groups). Cached because they're
	// fixed for the track's lifetime. Rejects if the track is unavailable, or once `hold`
	// aborts. Each requester holds the lookup until `hold` aborts, and the lookup ends with
	// its last holder, answered or not, so the next requester asks again.
	#resolveTrackInfo(
		front: broadcast.Consumer,
		track: string,
		hold: AbortSignal,
	): Promise<TrackInfoMessage | undefined> {
		hold.throwIfAborted();
		let tracks = this.#trackInfo.get(front);
		if (!tracks) {
			tracks = new Map();
			this.#trackInfo.set(front, tracks);
		}

		let entry = tracks.get(track);
		if (!entry) {
			const release = new AbortController();
			const info = (async () => {
				const found = await wireOf(front).resolveTrackInfo(track, release.signal);
				return found && trackInfoMessage(found, this.version);
			})();

			const created: TrackInfoEntry = { info, holders: 0, release };
			// Don't poison the cache on failure or absence: a later request may succeed.
			info.then(
				(found) => {
					if (found === undefined && tracks.get(track) === created) tracks.delete(track);
				},
				() => {
					if (tracks.get(track) === created) tracks.delete(track);
				},
			);
			tracks.set(track, created);
			entry = created;
		}

		const held = entry;
		held.holders++;
		hold.addEventListener(
			"abort",
			() => {
				if (--held.holders > 0) return;
				if (tracks.get(track) === held) tracks.delete(track);
				held.release.abort();
			},
			{ once: true },
		);
		return untilAborted(held.info, hold);
	}

	/** Serve a lite-07 datagram-track request until its publisher or subscriber ends it. */
	async runDatagrams(msg: Datagrams, stream: Stream): Promise<void> {
		this.#claim(msg.id);
		const cancel = new AbortController();
		let track: datagram.Consumer | undefined;
		const watch = this.#gate.watch(msg.broadcast, () => cancel.abort(unauthorized(msg.broadcast)));
		let updates: Promise<void> | undefined;
		try {
			if (watch.revoked()) throw unauthorized(msg.broadcast);
			if (!this.#datagramWriter) throw new Error("transport does not support datagrams");
			// Read updates from dispatch so a requester leaving releases even an unanswered lookup.
			updates = (async () => {
				let next = msg.priority;
				for (;;) {
					const yielded = datagramBudget.poll();
					if (yielded !== undefined) await yielded;
					const update = await DatagramsUpdate.decodeMaybe(stream.reader, this.version);
					if (!update) return;
					next = update.priority;
					msg.priority = next;
					track?.setPriority(next);
				}
			})();
			void updates.then(
				() => cancel.abort(new StreamError(StreamCode.Cancel)),
				(err) => {
					closeViolation(this.#quic, err);
					cancel.abort(error(err));
				},
			);
			const front = await this.#resolve(msg, cancel.signal);
			track = front.datagrams(msg.track);
			track.setPriority(msg.priority);
			const info = await untilAborted(track.info(), cancel.signal);
			await untilAborted(new DatagramsInfo(info).encode(stream.writer, this.version), cancel.signal);
			await untilAborted(
				this.#runDatagrams(track, { sub: msg.id, stamp: stamping(this.version, info) }),
				cancel.signal,
			);
			stream.writer.close();
			await updates;
		} catch (err) {
			// Only the update reader's own errors close the session, above; the track's end here.
			stream.abort(servedError(error(err)));
		} finally {
			track?.close();
			watch.dispose();
			stream.reader.stop(StreamCode.Cancel);
			await updates?.catch(() => {});
			this.#subscriptions.delete(msg.id);
		}
	}

	// Lite-05/06: a name with no stream track serves its datagram track alone.
	async #serveLegacyDatagrams(
		front: broadcast.Consumer,
		msg: Subscribe,
		stream: Stream,
		signal: AbortSignal,
	): Promise<void> {
		const track = this.#adopt(front.datagrams(msg.track));
		track.setPriority(msg.priority);
		const sent = new DatagramEnd();
		const updates = (async () => {
			for (;;) {
				const yielded = datagramBudget.poll();
				if (yielded !== undefined) await yielded;
				const update = await SubscribeUpdate.decodeMaybe(stream.reader, this.version);
				if (!update) return;
				track.setPriority(update.priority);
			}
		})();
		void updates.then(
			() => track.close(),
			(err) => {
				closeViolation(this.#quic, err);
				track.close(error(err));
			},
		);
		try {
			const info = await untilAborted(track.info(), signal);
			await encodeSubscribeResponse(
				stream.writer,
				{ start: new SubscribeStart({ id: 0n, start: 0n, largest: "unknown" }) },
				this.version,
			);
			await untilAborted(
				this.#runDatagrams(track, { sub: msg.id, stamp: stamping(this.version, info), sent }),
				signal,
			);
			// No stream track holds groups below the end, so every key is dropped, and the subscriber
			// settles without its tail grace.
			const settled = sent.settle(0n);
			if (settled.span) {
				const [from, to] = settled.span;
				const drop = new SubscribeDrop({ start: from, end: to });
				await encodeSubscribeResponse(stream.writer, { drop }, this.version);
			}
			await encodeSubscribeResponse(stream.writer, { end: new SubscribeEnd(settled.end) }, this.version);
			stream.writer.close();
			await updates;
		} finally {
			track.close();
			stream.reader.stop(StreamCode.Cancel);
			await updates.catch(() => {});
		}
	}

	// Shared by dedicated lite-07 requests and the old SUBSCRIBE carry-both mapping.
	async #runDatagrams(
		track: datagram.Consumer,
		options: { sub: bigint; stamp?: Stamp; priority?: Getter<number>; sent?: DatagramEnd },
	): Promise<void> {
		if (!this.#datagramWriter) throw new Error("transport does not support datagrams");
		const info = await track.info();
		const priority = options.priority ?? hooks.datagramPriority(track);
		const rank = () => sendOrder({ priority: priority.peek(), publisher: info.priority });
		const sender = this.#datagramWriter.open(rank());
		const dispose = priority.subscribe(() => sender.setPriority(rank()));
		const left = hooks.datagramClosed(track);
		const { writer } = sender;
		const maxSize = Math.min(DatagramMessage.MAX_SIZE, DatagramStream.maxDatagramSize(this.#quic));
		try {
			for (;;) {
				const next = await hooks.recvDatagramWire(track);
				if (!next) return;
				const { datagram, wire } = next;
				// The key before any rescaling, so datagrams a microsecond apart keep distinct
				// sequences on a version that carries one.
				const sequence = wire ?? BigInt(datagram.timestamp.value);
				// An old subscription uses its stream track's timescale for both kinds. Without one
				// the track is a scale-less lite-07 one, whose timestamp goes out bare.
				const timestamp = wireTime(datagram.timestamp, options.stamp ?? {});
				const body = new DatagramMessage(
					options.sub,
					hasDatagramTracks(this.version) ? undefined : sequence,
					timestamp,
					datagram.payload,
				).encode(this.version);
				if (body.byteLength > maxSize) {
					console.debug(
						`dropping oversize datagram: sub=${options.sub} size=${body.byteLength} max=${maxSize}`,
					);
					continue;
				}
				// The legacy writer is shared, so another request's write can hold back this one:
				// stop waiting once this request ends, and send nothing after it does.
				// Raced directly, so a ready writer drops its close listener rather than keep one per send.
				await race([writer.ready, left]);
				// As recv() does: a clean close ends the request, an error close fails it.
				const reason = left.peek();
				if (reason !== undefined) {
					if (reason) throw reason;
					return;
				}
				if (hooks.datagramExpired(next)) continue;
				// Counted as it is handed over, since the end may settle while the write is pending.
				if (!hasDatagramTracks(this.version)) options.sent?.record(sequence);
				await writer.write(body);
			}
		} finally {
			dispose();
			await sender.close();
		}
	}

	/**
	 * Opens the unidirectional stream for one group, or closes the group and resolves
	 * an error when it cannot get one.
	 *
	 * @internal
	 */
	async #openGroup(options: RunGroup): Promise<Writer | Error> {
		const { group, givenUp, priority, ranking, unsubscribed, start } = options;
		try {
			// The transport drains streams by send order, and opens wait for stream credit in
			// it, so this is what makes a high-priority track (and a newer group within it) win
			// the link and the peer's credit when there isn't room for both. The place ranks the
			// open against the subscription's other groups while it waits.
			// Watch the group while the open waits, and release that watch once it settles.
			const place = priority.reserve(group.start, start, ranking);
			const opened = Promise.withResolvers<void>();
			let failure: Error | undefined;
			const abandoned = givenUp
				.write(() => opened.promise)
				.then((stop) => {
					failure = stop;
				});
			let stream: Writer | undefined;
			try {
				stream = await Writer.tryOpen(this.#quic, {
					version: this.version,
					sendOrder: place.rank,
					cancel: race([unsubscribed, abandoned]),
					group: true,
					carried: options.carried,
				});
			} finally {
				opened.resolve();
				place.release();
			}
			if (!stream) {
				const failed = failure ?? new Error("unsubscribed while waiting for a stream");
				hooks.releaseGroupReader(group, failed);
				return failed;
			}
			return stream;
		} catch (err: unknown) {
			const failed = error(err);
			hooks.releaseGroupReader(group, failed);
			return failed;
		}
	}

	/**
	 * Serves one group on the stream {@link #openGroup} opened for it, resolving the error a
	 * SUBSCRIBE_DROP names it with, or undefined when the stream accounts for the group.
	 *
	 * @internal
	 */
	async #serveGroup(stream: Writer, options: RunGroup) {
		const {
			sub,
			group,
			givenUp,
			stamp,
			compress,
			priority,
			ranking,
			start: startFrame,
			end: endFrame,
			stops,
		} = options;
		// The header names the requested position, so a copy missing it must be refused.
		const msg = new GroupMessage({ subscribe: sub, key: group.start, frameStart: startFrame });
		// The subscription's budget, or an eviction of what is left to read, may give up on the
		// group mid-write, which abandons the stream. A group already given up never starts the write.
		const write = async (op: () => Promise<unknown>) => {
			const stop = await givenUp.write(op);
			if (stop) throw stop;
		};
		// Lite-07: the transport took the whole GROUP header, which every later reset still delivers.
		let held = false;
		// Lite-07: the end of the span a buffered GROUP_END accounted for.
		let spanEnd: bigint | undefined;
		// The stream FINs now: one without GROUP_END ends short of the group on purpose.
		let closing = false;
		// Everything past this point runs inside the cleanup scope, so a failure never leaves
		// a finished group's stream being ranked.
		try {
			if (hooks.groupIndex(group) > startFrame) throw new Error(`group lacks frame ${startFrame}`);
			// A SUBSCRIBE_UPDATE re-ranks the subscription, so a group already on the wire
			// follows it too rather than keeping a stale rank until it finishes.
			priority.add(stream, group.start, startFrame, ranking);

			await write(() => msg.encodeStream(stream, this.version));
			if (hasReliableReset(this.version)) held = stream.hold();

			// Lite-07 omits frame 0's delta, since the group starts at it, counts a later stream's first
			// delta from the group's start, and GROUP_END from the last timestamp sent.
			let prevTs = hasGroupEnd(this.version) ? group.start : 0n;
			let implicit = startFrame === 0;
			// Whether the cursor ever reached the requested start, which decides how the
			// end of the group is read below. A received tail may already begin there.
			let reached = hooks.groupIndex(group) === startFrame;
			// Whether every frame went out, which a finished group's GROUP_END then claims.
			let whole = false;

			// Kept across loop iterations so waking on a Position End change never starts a
			// second concurrent readGroupFrame(), and stream.closed is derived lazily once
			// the first read starts (avoiding unhandled rejections if a cap breaks early).
			let pendingRead: ReturnType<typeof hooks.readGroupFrame> | undefined;
			let closed: Promise<undefined> | undefined;
			const stopWake = Symbol("stop-wake");
			// Track the next unsent frame index separately from `hooks.groupIndex(group)`,
			// which an in-flight `pendingRead` may advance before its frame is consumed.
			let nextUnsent = Math.max(hooks.groupIndex(group), startFrame);

			for (;;) {
				// Lite-07: reaching a Position end closes the stream cleanly without GROUP_END
				// (a slice, not the whole group) instead of parking open. If the group itself
				// already finished at or before `nextUnsent`, let the read below observe EOF so
				// GROUP_END is still sent.
				const stopBefore = stops?.at.peek().get(group.start);
				const settled = hooks.groupSettledFrames(group);
				if (
					((stopBefore !== undefined && nextUnsent >= stopBefore) ||
						(endFrame !== undefined && nextUnsent > endFrame)) &&
					(settled === undefined || settled > nextUnsent)
				) {
					pendingRead?.catch(() => {});
					closed?.catch(() => {});
					break;
				}
				// From the requested start, so a reader its copy shed below it boards from there.
				pendingRead ??= hooks.readGroupFrame(group, compress, startFrame, options.meta);
				closed ??= stream.closed.then(() => undefined);
				let disposeStop: Dispose | undefined;
				let outcome: Awaited<ReturnType<typeof hooks.readGroupFrame>> | undefined | typeof stopWake;
				try {
					if (stops) {
						const moved = new Promise<typeof stopWake>((resolve) => {
							disposeStop = stops.at.changed(() => resolve(stopWake));
						});
						outcome = await race([pendingRead, closed, moved]);
					} else {
						outcome = await race([pendingRead, closed]);
					}
				} finally {
					disposeStop?.();
				}
				if (outcome === stopWake) continue;
				pendingRead = undefined;
				const read = outcome;
				if (!read) {
					// The group ended before the frame the subscriber asked to start
					// at, so this publisher can't serve the range at all. FINning here
					// would claim an empty group under that index; reset so it reads
					// as the gap it is.
					// The read skips the frames below the start itself, so the group's own frame count says
					// whether it got there, whatever a copy that shed its prefix still holds.
					if (!reached && group.frameCount < startFrame)
						throw new Error(`group ended before frame ${startFrame}`);
					whole = true;
					break;
				}

				// A group that ends exactly at the start is a valid, empty range.
				if (read.index + 1 >= startFrame) reached = true;
				// Frames below the requested start were excluded, and the receiver
				// numbers what it gets from `startFrame`.
				if (read.index < startFrame) {
					nextUnsent = Math.max(nextUnsent, read.index + 1);
					continue;
				}
				const stop = stops?.at.peek().get(group.start);
				if ((endFrame !== undefined && read.index > endFrame) || (stop !== undefined && read.index >= stop)) {
					break;
				}
				nextUnsent = read.index + 1;

				let delta: bigint | undefined;
				if (stamp !== undefined) {
					// Convert each frame to the track's wire timescale.
					const ts = wireTime(read.frame.timestamp, stamp);
					delta = ts - prevTs;
					prevTs = ts;
				}

				const header = options.meta
					? frameHeader(stream.version, delta, undefined, read.inflated ?? readSize(read), true, implicit)
					: frameHeader(
							stream.version,
							delta,
							read.inflated,
							readSize(read),
							hasLengthFirst(this.version),
							implicit,
						);
				implicit = false;
				// A metadata FRAME is its header: the frame's bytes are never read, so nothing waits for them.
				const chunks = options.meta ? undefined : read.chunks;
				const payload = options.meta || chunks ? undefined : read.frame.payload;
				// One budget race covers the frame's header and payload.
				await write(async () => {
					await stream.frame(header, payload);
					if (chunks) await sendPayload(chunks, (chunk) => stream.write(chunk), stream.closed);
				});
				if (read.index === 0) stream.markHead();
			}

			// Lite-07 ends a finished group with GROUP_END, after one frame at least on a stream from
			// frame 0, since a group starts at its first frame.
			const end = hasGroupEnd(this.version) && whole && !(implicit && startFrame === 0) ? group.end : undefined;
			if (end !== undefined) {
				options.ended?.(end);
				spanEnd = end;
				await write(() => stream.write(groupEnd(stream.version, end, prevTs)));
			}
			closing = true;
			stream.close();
			group.close();
			// Free stale bytes from the send window unless only the FIN remains. A reset
			// then could turn clean EOF into loss.
			const stop = await givenUp.write(() => stream.closed);
			if (stop) {
				if (!(await stream.acknowledged())) throw stop;
				await stream.closed;
			}
			return undefined;
		} catch (err: unknown) {
			const e = servedError(error(err));
			options.resetting?.();
			stream.reset(e);
			// Failed before any GROUP_END told the starts inside the group's span, which are named once
			// it ends. The reader watches for that end without reading or keeping the group wanted, since
			// releasing it forgets the end. A FIN without one ends the stream short of the group on purpose.
			const unended = hasGroupEnd(this.version) && spanEnd === undefined && !closing;
			if (unended) hooks.groupReads(group, false);
			else hooks.releaseGroupReader(group, e);
			if (!hasReliableReset(this.version) || !(await accounts(stream, held))) {
				if (unended) hooks.releaseGroupReader(group, e);
				return e;
			}
			if (unended) {
				await race([hooks.groupFinished(group), options.unsubscribed]);
				const end = group.end;
				hooks.releaseGroupReader(group, e);
				if (end !== undefined && end > group.start + 1n) options.unended?.(group.start + 1n, end);
			} else if (spanEnd !== undefined && spanEnd > group.start + 1n) {
				// The reset may cut the GROUP_END, so the starts it accounted for are named again.
				options.cut?.(group.start + 1n, spanEnd);
			}
			return undefined;
		} finally {
			priority.remove(stream);
		}
	}

	/**
	 * Handles a probe stream by periodically reporting estimated bitrate.
	 * @param stream - The probe bidi stream
	 *
	 * @internal
	 */
	async runProbe(stream: Stream, ourProbe?: Promise<ProbeLevel>) {
		if (ourProbe !== undefined && (await ourProbe) === ProbeLevel.None) throw unsupported("PROBE");
		const getStats = statsOf(this.#quic);
		if (!getStats) throw unsupported("PROBE");

		let lastSent: Probe | undefined;
		let lastSentTime: Instant | undefined;

		// Whether a metric moved enough to be worth another report. Gaining or
		// losing a value always counts; both unknown never does.
		const moved = (prev?: number, next?: number, threshold = 0): boolean => {
			if (prev === undefined && next === undefined) return false;
			if (prev === undefined || next === undefined) return true;
			if (prev === 0) return next !== 0;
			return Math.abs(next - prev) / prev >= threshold;
		};

		const ended = new Once<Error | null>();
		const end = (reason: Error | null) => {
			if (ended.peek() === undefined) ended.set(reason);
		};
		// A session has one probe: the newest stream replaces the one before it.
		this.#replaceProbe?.();
		const replaced = () => {
			const err = new StreamError(StreamCode.Cancel, { message: "replaced by a newer probe" });
			end(err);
			// Also ends a report the peer gives no credit for.
			stream.abort(err);
		};
		this.#replaceProbe = replaced;
		const reading = (async () => {
			// Report ignores target values, but must consume them to observe the FIN.
			while (await Probe.decodeMaybe(stream.reader, this.version)) {}
		})().then(
			() => end(null),
			(err: unknown) => {
				closeViolation(this.#quic, err);
				end(error(err));
			},
		);

		try {
			for (;;) {
				const timer = new AbortController();
				const timeout = sleep(Duration.millis(PROBE_INTERVAL), { signal: timer.signal }).then(
					() => "timeout" as const,
					() => "timeout" as const,
				);
				let result: "timeout" | Error | null;
				try {
					result = await race([timeout, ended]);
				} finally {
					timer.abort();
				}
				if (result instanceof Error) throw result;
				if (result !== "timeout") break;

				// The two fields are independent on the wire, each using 0 for
				// unknown, so a transport exposing only one still has something to
				// report. Anything this version can't carry is dropped here rather
				// than by the encoder, so it reads as unknown to every check below.
				const stats = await getStats();
				// `smoothedRtt` is a DOMHighResTimeStamp, i.e. a double, but the wire
				// carries whole milliseconds and the varint encoder throws on a
				// fractional value. Round before it ever reaches `Probe`.
				const rtt = stats.smoothedRtt != null ? Math.round(stats.smoothedRtt) : undefined;
				const report = new Probe({
					bitrate: probeBitrate(stats.estimatedSendRate),
					rtt: hasProbeRtt(this.version) ? rtt : undefined,
				});

				// Nothing left to report. Say so once if it retracts a value the peer
				// is still holding, then stay quiet rather than repeating "unknown"
				// every time the max age comes around.
				if (report.bitrate === undefined && report.rtt === undefined) {
					const retracts =
						lastSent !== undefined && (lastSent.bitrate !== undefined || lastSent.rtt !== undefined);
					if (!retracts) continue;
				}

				let shouldSend: boolean;
				if (lastSent === undefined || lastSentTime === undefined) {
					shouldSend = true;
				} else {
					const elapsed = now().since(lastSentTime).asMillis();
					// The bitrate threshold decays to zero as the last report ages: a
					// stale estimate is worth refreshing for a smaller move.
					const t = Math.max(PROBE_INTERVAL, Math.min(PROBE_MAX_AGE, elapsed));
					const range = PROBE_MAX_AGE - PROBE_INTERVAL;
					const threshold = (PROBE_MAX_DELTA * (PROBE_MAX_AGE - t)) / range;
					shouldSend =
						elapsed >= PROBE_MAX_AGE ||
						moved(lastSent.bitrate, report.bitrate, threshold) ||
						moved(lastSent.rtt, report.rtt, PROBE_RTT_DELTA);
				}

				if (shouldSend) {
					await report.encode(stream.writer, this.version);
					lastSent = report;
					lastSentTime = now();
				}
			}
		} catch (err: unknown) {
			closeViolation(this.#quic, err);
			if (this.#isCancel(err)) console.debug("probe stream error", err);
			else console.warn("probe stream error", err);
		} finally {
			if (this.#replaceProbe === replaced) this.#replaceProbe = undefined;
			stream.close();
			await reading;
		}
	}

	/**
	 * Report each broadcast our origin publishes that our grant does not cover;
	 * see {@link enforceGrant}.
	 *
	 * @internal
	 */
	async runEnforce(setupAnswered: Promise<void>, auth?: AuthSession): Promise<void> {
		if (!this.#grant) return;
		await enforceGrant({ quic: this.#quic, advertised: this.#advertised, grant: this.#grant, setupAnswered, auth });
	}

	/**
	 * Owes the peer `task`, a served SUBSCRIBE, DATAGRAMS, or TRACK request, until it ends.
	 *
	 * @internal
	 */
	owe(task: Promise<void>): Promise<void> {
		const tracked = task.finally(() => this.#owed.delete(tracked));
		this.#owed.add(tracked);
		return tracked;
	}

	/**
	 * Withdraws announcements and waits for every owed request to end, including any that
	 * arrive meanwhile. Rejects if a withdrawal failed; an owed request ends either way.
	 *
	 * @internal
	 */
	async drain(): Promise<void> {
		const [withdrawn] = await Promise.allSettled([
			// Lite-07: the stream finishes once every route on it is ended, which says this side is leaving.
			this.#withdrawal.close().then(async () => {
				if (hasRoutes(this.version)) await AnnounceStream.of(this.#quic, this.version).finish();
			}),
		]);
		// Only after the withdrawals, so a request that arrived while they were in flight is
		// waited for too. Owed requests run on their own meanwhile, so this adds no delay.
		while (this.#owed.size > 0) await Promise.allSettled(this.#owed);
		if (withdrawn.status === "rejected") throw withdrawn.reason;
	}

	close() {
		// The broadcasts belong to the origin, which outlives this session; closing here
		// only drops the borrow. The peer sees the unannounce when the streams die.
		this.#answer?.close();

		// Release the datagram writer's lock so the stream can be torn down.
		this.#datagramWriter?.close();
		this.#datagramWriter = undefined;
	}
}
