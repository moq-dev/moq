/**
 * Group role handles: an ordered stream of frames within a track, delivered over one QUIC stream.
 *
 * @module
 */
import { type Instant, now } from "@moq/clock";
import { Derived, type Dispose, type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import type { Charge, Shed } from "./cache.ts";
import { FrameTooLarge, ProtocolViolation, StreamCode, StreamError, TimestampMismatch } from "./error.ts";
import type { Flying } from "./fill.ts";
import { acceptable, Compression, stored } from "./flate/group.ts";
import {
	Chunked,
	EMPTY,
	evicted,
	type Consumer as FrameConsumer,
	type Info as FrameInfo,
	type Producer as FrameProducer,
	type Resume as FrameResume,
	makeConsumer as makeFrameConsumer,
	makeProducer as makeFrameProducer,
	payloadBytes,
} from "./frame.ts";
import { timestampObjectId } from "./ietf/timestamp.ts";
import {
	type Expiry,
	type Flights,
	type GroupRecover,
	type GroupSpans,
	hooks,
	type ReadGroupFrame,
	type RecoverCause,
	type Replacement,
} from "./internal.ts";
import { Queue } from "./queue.ts";
import { rescaleIn } from "./rescale.ts";
import { floorAt, type Timescale, type Timestamp } from "./time.ts";
import type { Info as TrackInfo } from "./track.ts";
import { checkKey, RESERVED } from "./util/key.ts";
import { MAX_FRAME_BYTES } from "./util/limits.ts";
import { watchVia } from "./util/watch.ts";

// A live tail budget, including a conservative charge for each frame's object and queue slot.
const TAIL_BYTES = 32 * 1024 * 1024;
// The budget in force, which only a test lowers, through `hooks.limitTail`.
let tailBytes = TAIL_BYTES;
const FRAME_BYTES = 256;

function frameBytes(frame: Frame): number {
	if (frame instanceof Chunked) return FRAME_BYTES + frame.retained;
	const slice = stored(frame);
	return FRAME_BYTES + (slice ? slice.payload.length + slice.inflated : frame.payload.byteLength);
}

/**
 * A frame buffered in a group: its presentation {@link Timestamp} and payload bytes.
 *
 * The timestamp carries its own scale, so a track can pick its units; the wire layer
 * converts it into the track's negotiated timescale.
 */
export interface Frame {
	/** The plain payload, shared across readers even when the track stores compressed bytes. */
	payload: Uint8Array;
	/**
	 * Presentation timestamp at the track's timescale. A scale-less track has no time, so its
	 * frame carries {@link Timestamp.unscaled} at its group's key instead. A write that
	 * disagrees with its track, or names another group's key, is refused with
	 * {@link TimestampMismatch}.
	 */
	timestamp: Timestamp;
	/**
	 * When the frame landed in this node's group, on the installed clock.
	 *
	 * Every frame a group returns carries the instant it was written, received, or fetched
	 * into it, so a reader judges lateness on that rather than on when it got around to
	 * reading. A write ignores it and stamps its own.
	 */
	created?: Instant;
}

// Whether a frame's head was shed, so it can no longer be read from its start.
function headShed(frame: Frame | undefined): boolean {
	return frame instanceof Chunked && frame.base > 0;
}

/** Options for an index-aware frame read. */
export interface ReadOptions {
	/**
	 * The lowest frame index the caller wants; defaults to the whole group.
	 *
	 * Frames below it are discarded instead of returned. The group still starts at frame 0,
	 * so this is a reader filter, not a missing prefix.
	 */
	from?: number;
}

/** Immutable group metadata. */
export interface Info {
	/** Where this group starts, in its track's timescale: its key on the track. */
	start: bigint;
}

type OpenFrame = { kind: "plain"; frame: Chunked } | { kind: "deflate"; index: number; info: FrameInfo };

/** Reactive backing state shared by the group producer and one consumer. */
class GroupState {
	readonly start: bigint;
	frames = new Signal(new Queue<Frame>());
	closed = new Once<Error | null>();
	// Where the group ends, in its track's timescale, once its producer finished it whole: set
	// before a clean `closed`, and undefined when it only closed.
	end?: bigint;
	// Counts frames after they enter the queue. An open DEFLATE frame enters on commit.
	total = new Signal<number>(0);
	// Mirrors share the source's open frame without holding its producer handle.
	open = new Signal<OpenFrame | undefined>(undefined);

	// Index of the frame at the front of `frames`, advanced by a read: the index the next
	// read returns.
	index = 0;
	// The wire offset this copy began at; unlike `start`, reads never advance it.
	offset = 0;

	cacheBytes = 0;
	// Every payload byte ever written to a plain group, sheds included: what `overRefresh`
	// weighs against frame 0, so a shed behind a kept head never undercounts the group.
	written = 0;
	// The source copy's access record in its track's cache, while cached. A mirror shares its
	// source's, so its reads count as accesses.
	charge?: Charge;
	// The budget in milliseconds of the fill that delivered the source copy, infinite for one that
	// asked under none, or false for the live feed's: undefined for a group no track has taken.
	// Mirrors the Rust `Alive::filled`.
	filled?: number | false;
	compressed?: boolean;
	flate?: Compression;
	// The owning track's info, which every frame's timestamp must `rescaleIn` to: a timed track's
	// frames carry a timestamp its scale holds, a scale-less track's the unscaled group key.
	// Undefined for a group no track has claimed yet, which takes either.
	track?: TrackInfo;
	// The first frame's timestamp, retained after reads. Media time only: a scale-less group
	// never has one, so it says nothing about whether a frame was written.
	timestamp?: Timestamp;
	// The highest frame timestamp, which is the last one.
	latest?: Timestamp;
	// Accepted below the track's eviction watermark, where nothing proves where it starts,
	// so this mirror drives no media-time expiry.
	unverified = false;
	// When the group joined the track this mirror belongs to, at this hop: the wall clock a
	// superseded predecessor ages from. Per track, since one group can join several. A group
	// no track holds arrived when it was created.
	created = now();
	// Called with the frame count on every write, synchronously: a track's largest must not
	// trail a write that already returned, as a batched `total` notification would.
	progress = new Set<(total: number) => void>();
	// The copy this mirror reads shed the frame it reads next, which a flight may still bring.
	shed = false;
	// Whether its reader last read stored slices, so nothing is inflated on its behalf.
	raw = false;
	// Tells the group this copy was mirrored from whether its reader will still read it, so a
	// copy buffered for a reader that passed it stops keeping the group wanted.
	reads?: (reads: boolean) => void;
	// Stops the group teeing into this mirror from watching it close.
	unwatch?: () => void;
	// The first frame the group teeing into this mirror wrote here. A copy that took over a failed
	// one tees from where that one stopped, so the frames below came from the failed copy.
	from = 0;
	// The last frame whose moq-timestamp Object ID was derived from frame 0, with that ID, so a
	// join's Largest Object resumes the derivation instead of redoing it (see `timedId`). Shared
	// with every mirror, which holds the same frame objects at the same indices, so each join's
	// fresh mirror resumes it too. Valid while that frame object still sits at its index: a
	// mirror can drop a frame cut short. Weak, so a frame shed from the tail frees its payload.
	timedLast: { current?: { timescale: Timescale; index: number; frame: WeakRef<Frame>; id: bigint } } = {};

	// How many frames it had counted once it ended with one still arriving, that one included.
	ended = 0;

	constructor(start: bigint) {
		this.start = start;
	}

	/**
	 * How many frames this copy shows the group holds, if past `at`, where another copy closed it, to
	 * a reader at `index`: it started past the reader, or wrote a frame at or past `at`, even one
	 * still arriving or let go since. Starting where the reader asked shows nothing. Mirrors the Rust
	 * `GroupState::shown_past`.
	 */
	shownPast(at: number, index: number): number | undefined {
		const shown = Math.max(this.frameCount, this.ended);
		return this.offset > index || shown > Math.max(at, this.offset) ? shown : undefined;
	}

	discard(): void {
		this.cacheBytes = 0;
		this.flate = undefined;
		this.frames.set(new Queue());
	}

	get pendingHeader() {
		if (!this.flate || this.closed.peek() !== undefined) return undefined;
		const open = this.open.peek();
		return open?.kind === "deflate" && open.index === this.total.peek() ? open : undefined;
	}

	get frameCount(): number {
		return this.total.peek() + Number(this.pendingHeader !== undefined);
	}

	get firstTimestamp(): Timestamp | undefined {
		const stamp = this.pendingHeader?.info.timestamp;
		return this.timestamp ?? (stamp?.scale !== undefined ? stamp : undefined);
	}

	get latestTimestamp(): Timestamp | undefined {
		const header = this.pendingHeader;
		if (!header) return this.latest;
		const stamp = header.info.timestamp;
		return stamp.scale === undefined ? undefined : stamp;
	}
}

// A written frame and when it landed. It keeps the writer's frame rather than copying it, so a
// lazy payload is read only when a reader takes it.
class Landed implements Frame {
	readonly created: Instant;
	#frame: Frame;
	constructor(frame: Frame, created: Instant) {
		this.#frame = frame;
		this.created = created;
	}
	get payload(): Uint8Array {
		return this.#frame.payload;
	}
	get timestamp(): Timestamp {
		return this.#frame.timestamp;
	}
}

// A metadata copy's frame: its header alone, an empty payload with the declared plain size
// beside it, as a metadata subscription delivers it.
class Header implements Frame {
	readonly payload = EMPTY;
	readonly timestamp: Timestamp;
	readonly size: number;
	readonly created: Instant;
	constructor(timestamp: Timestamp, size: number, created: Instant) {
		this.timestamp = timestamp;
		this.size = size;
		this.created = created;
	}
}

// Refuse a frame whose timestamp the track's timeline refuses, or that names another group's key.
function checkTimed(track: TrackInfo | undefined, start: bigint, frame: Frame) {
	if (track) rescaleIn(track, frame.timestamp, start);
}

/**
 * The moq-timestamp Object IDs (draft-lcurley-moq-timestamp) of the frames `state` holds, in order
 * from frame 0, with each timestamp in `timescale`: undefined when it no longer holds frame 0, so
 * nothing proves them. Mirrors the Rust `GroupState::timed_ids`.
 */
function timedIds(state: GroupState, timescale: Timescale): bigint[] | undefined {
	if (state.index !== 0) return undefined;
	const ids: bigint[] = [];
	let prior: bigint | undefined;
	for (const frame of state.frames.peek()) {
		if (frame.timestamp.scale === undefined) return undefined;
		prior = timestampObjectId(state.start, prior, BigInt(floorAt(frame.timestamp, timescale))).id;
		ids.push(prior);
	}
	const header = state.pendingHeader;
	if (header) {
		const stamp = header.info.timestamp;
		if (stamp.scale === undefined) return undefined;
		ids.push(timestampObjectId(state.start, prior, BigInt(floorAt(stamp, timescale))).id);
	}
	return ids;
}

/**
 * The moq-timestamp Object ID of frame `index`, as `timedIds` derives it, resumed from the last
 * one derived. Mirrors the Rust `GroupState::timed_id`.
 */
function timedId(state: GroupState, timescale: Timescale, index: number): bigint | undefined {
	if (state.index !== 0 || index < 0) return undefined;
	const frames = state.frames.peek();
	const memo = state.timedLast.current;
	const held = memo?.frame.deref();
	const resume =
		memo !== undefined &&
		held !== undefined &&
		memo.timescale === timescale &&
		memo.index <= index &&
		frames.at(memo.index) === held;
	let prior = resume ? memo.id : undefined;
	// The last queued frame derived, published once the scan ends: one weak reference per lookup.
	let last: { index: number; frame: Frame; id: bigint } | undefined;
	for (let at = resume ? memo.index + 1 : 0; at <= index; at++) {
		const frame = frames.at(at);
		// The open DEFLATE frame's header counts at its index before the frame enters the queue.
		const header = at === frames.length ? state.pendingHeader : undefined;
		const stamp = frame?.timestamp ?? header?.info.timestamp;
		if (stamp?.scale === undefined) return undefined;
		prior = timestampObjectId(state.start, prior, BigInt(floorAt(stamp, timescale))).id;
		if (frame) last = { index: at, frame, id: prior };
	}
	if (last) state.timedLast.current = { timescale, index: last.index, frame: new WeakRef(last.frame), id: last.id };
	return prior;
}

function timedFrame(state: GroupState, id: bigint, timescale: Timescale): number | undefined {
	const ids = timedIds(state, timescale);
	if (!ids) return undefined;
	const index = ids.findIndex((timed) => timed >= id);
	return index === -1 ? state.frameCount : index;
}

function appendFrame(state: GroupState, frame: Frame) {
	if (state.closed.peek() !== undefined) throw new Error("group is closed");

	// Media time only: a scale-less frame's key says nothing about when it presents.
	const timed = frame.timestamp.scale === undefined ? undefined : frame.timestamp;
	state.timestamp ??= timed;
	if (timed === undefined) state.latest = undefined;
	else if (state.latest === undefined || state.latest.isBefore(timed)) state.latest = timed;
	const index = state.total.peek();
	// A metadata reader that took the open frame's header has already passed this index.
	if (index >= state.index) {
		state.frames.mutate((frames) => {
			frames.push(frame);
		});
	}

	state.total.set(index + 1);
	for (const fn of state.progress) fn(index + 1);
}

let makeDemand: (start: bigint, wanted: Getter<boolean>, state: GroupState) => Demand;
// Whether copy `group` admits a reader at frame `from`; see `Producer.#boards`.
let admits: (group: Producer, from: number, compressed: boolean) => boolean;
// A mirror of copy `group` holding what it still buffers, for a reader at frame `from`; see
// `Producer.#mirrorAt`.
let mirrorAt: (group: Producer, from: number, compressed: boolean) => GroupState | undefined;
// How many frames copy `group` has held: how far along it is.
let committed: (group: Producer) => number;

/**
 * A watch-only view of a group's mirror readers, including coalesced fetches.
 *
 * @internal The sessions' own fetch coalescing is its only consumer.
 */
export class Demand {
	/** The start of the group this handle watches. */
	readonly start: bigint;
	#wanted: Getter<boolean>;
	#state: GroupState;

	private constructor(start: bigint, wanted: Getter<boolean>, state: GroupState) {
		this.start = start;
		this.#wanted = wanted;
		this.#state = state;
	}

	static {
		makeDemand = (start, wanted, state) => new Demand(start, wanted, state);
	}

	/**
	 * Whether a reader will still read the group: a mirror handed out or fetched, or one a track
	 * buffers for a reader that has yet to reach it. Mirrors the Rust fill's held runs plus its
	 * group consumers.
	 */
	get wanted(): Getter<boolean> {
		return this.#wanted;
	}

	/** The group's clean close or abort error. */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}
}

/**
 * A group its producer finished: every frame is written, and it can still be read, but not
 * written to. {@link Producer.finish} returns it, mirroring the Rust `group::Finished`; the
 * producer itself still refuses a write after the finish.
 *
 * @public
 */
export interface Finished {
	/** Where this group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;
	/** Settles once the group closes: `null` on a clean close, or the abort {@link Error}. */
	readonly closed: GetPromise<Error | null>;
	/** A read handle for this group. */
	consume(): Consumer;
}

/**
 * The write side of an ordered stream of frames within a track.
 *
 * @example
 * ```ts
 * import * as Moq from "@moq/net";
 * const timescale = Moq.Time.Timescale.MILLI;
 * const track = new Moq.Track.Producer("data", { timescale });
 * const last = Moq.Time.Timestamp.fromInstant(Moq.Clock.now());
 * const group = track.appendGroup({ payload: new Uint8Array([1]), timestamp: last });
 * // This sample spans one tick. `last` is already in the track's timescale.
 * group.finishAt(BigInt(Math.floor(last.value)) + 1n);
 * track.finish();
 * track.close();
 * ```
 *
 * @public
 */
export class Producer {
	/** Where this group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;

	#state: GroupState;
	// Each open mirror, with whether its reader will still read it.
	#mirrors?: Map<GroupState, boolean>;
	// How many open mirrors a reader will still read.
	#readers = 0;

	// Whether a reader will still read it (see {@link Demand.wanted}). Fetch coalescing watches it to
	// cancel an abandoned download; a group can stay open indefinitely (a catalog or JSON stream),
	// so this is what stops a reader-less fetch instead of the stream ending on its own.
	#wanted = new Signal<boolean>(false);
	#demand: Demand;

	// Exclusive cap on the frame count, set when the track ends inside this group: a write
	// past the track's end is refused rather than served as content that does not exist.
	#limit?: number;

	// The spans of each track this group joined, which check its frames and end against its
	// neighbors' (see `hooks.spanGroup`).
	#spans?: GroupSpans[];
	// Whether frame 0 fit between its neighbors, so each later frame stays below the start
	// above and raises the group's span. A copy started past frame 0 never checks its frames: a
	// start read off a later frame is not where the group began. Mirrors the Rust `Origin`.
	#checked = false;

	// Called as the group aborts, before any signal subscriber runs (see `hooks.onGroupAbort`).
	#aborted?: ((error: Error) => void)[];

	// Duplicates waiting on this received copy (see `hooks.holdGroup`). Failing while held, it
	// keeps its mirrors open for the duplicate that takes over to tee into.
	#holds = 0;

	// Whether a timed frame 0 must sit at the group's key (see `hooks.keyGroup`).
	#keyed = false;
	// The bytes ever charged to the tail, and where each buffered frame's began, in step with the
	// buffered frames, so a reader's distance behind the newest write is known at once (see
	// `#boards`).
	#appended = 0;
	#starts = new Queue<number>();
	// A metadata copy, holding each frame's header alone (see `hooks.metaGroup`).
	#meta = false;

	constructor(start: bigint) {
		if (checkKey(start) >= RESERVED) throw new RangeError(`group start out of range: ${start}`);
		this.#state = new GroupState(start);
		this.start = start;
		this.#demand = makeDemand(start, this.#wanted, this.#state);
	}

	static {
		hooks.bindGroupCompression = (group, compressed) => {
			// A metadata copy holds no payload to compress, whatever its track declares.
			if (group.#meta) return;
			const state = group.#state;
			if (state.compressed === compressed) return;
			if (state.compressed !== undefined)
				throw new ProtocolViolation("group compression disagrees with its track");
			if (compressed && state.index !== 0) throw new ProtocolViolation("compressed group lacks its prefix");
			if (compressed && Array.from(state.frames.peek()).some((frame) => frame instanceof Chunked))
				throw new ProtocolViolation("compressed group holds a streamed frame");
			state.compressed = compressed;
			if (!compressed) return;
			const flate = new Compression();
			flate.failed = (error) => group.#end(error);
			state.flate = flate;
			const frames = Array.from(state.frames.peek(), (frame) => flate.push(frame));
			state.frames.set(new Queue(frames));
			state.cacheBytes = frames.reduce((bytes, frame) => bytes + frameBytes(frame), 0);
			group.#appended = 0;
			group.#starts = new Queue();
			for (const frame of frames) {
				group.#starts.push(group.#appended);
				group.#appended += frameBytes(frame);
			}
			for (const mirror of group.#mirrors?.keys() ?? []) {
				mirror.frames.set(new Queue(frames.slice(mirror.index - state.index)));
				mirror.flate = flate;
				mirror.compressed = true;
			}
			group.#trim();
			if (state.closed.peek() !== undefined) flate.finish();
		};
		hooks.limitTail = (bytes = TAIL_BYTES) => {
			tailBytes = bytes;
		};
		hooks.groupOffset = (group) => group.#state.offset;
		admits = (group, from, compressed) => group.#boards(from, compressed);
		mirrorAt = (group, from, compressed) => group.#mirrorAt(from, compressed);
		committed = (group) => group.#state.frameCount;
		hooks.groupWholeEnd = (group) => (group.#state.closed.peek() === null ? group.#state.end : undefined);
		hooks.groupSpan = (group) => {
			const state = group.#state;
			const closed = state.closed.peek();
			return {
				started: state.frameCount > state.offset || closed !== undefined,
				failed: closed instanceof Error,
				first: state.unverified ? undefined : state.firstTimestamp,
				latest: state.unverified ? undefined : state.latestTimestamp,
			};
		};
		hooks.groupUnplacedFrom = (group) =>
			group.#state.closed.peek() === null ? undefined : group.#highest(group.#state.latestTimestamp);
		hooks.groupWrites = (group) => {
			const state = group.#state;
			return state.flate ? new Derived([state.total, state.open], () => state.frameCount) : state.total;
		};
		hooks.holdsReset = (group, index) => group.#resets(index);
		hooks.resetReader = (group, index) => {
			const state = group.#resets(index)
				? group.#mirrorAt(index, group.#state.compressed === true, true)
				: undefined;
			return state && makeConsumer(state);
		};
		hooks.groupHeadless = (group) => group.#state.index > 0 || headShed(group.#state.frames.peek().first);
		hooks.holdGroup = (group) => {
			group.#holds++;
			let held = true;
			return () => {
				if (!held) return;
				held = false;
				if (--group.#holds === 0) group.#failHeld();
			};
		};
		hooks.succeedGroup = (next, failed) => {
			const error = failed.#state.closed.peek();
			if (!(error instanceof Error)) throw new Error("group has not failed");
			const state = next.#state;
			for (const [mirror, reads] of failed.#mirrors ?? []) {
				failed.#unmirror(mirror);
				// The successor continues a mirror from the frame it reached, so it must hold that
				// frame from its start. Compression binds a group to its prefix, so a compressed
				// successor starts at 0.
				if (mirror.closed.peek() !== undefined) continue;
				const lost = state.index === mirror.total.peek() && headShed(state.frames.peek().first);
				if (state.closed.peek() !== undefined || state.index > mirror.total.peek() || lost) {
					mirror.closed.set(error);
					continue;
				}
				// Its unread frames count against the tail it continues in, as they would on one copy, so a
				// chain of takeovers cannot grow a stalled reader's buffer: past the tail, it is behind it.
				let unread = 0;
				for (const frame of mirror.frames.peek()) unread += frameBytes(frame);
				if (unread > tailBytes) {
					mirror.frames.set(new Queue());
					mirror.cacheBytes = 0;
					mirror.flate = undefined;
					mirror.shed = true;
					mirror.closed.set(evicted());
					continue;
				}
				mirror.from = mirror.total.peek();
				mirror.charge = state.charge;
				mirror.filled = state.filled;
				if (state.compressed) {
					mirror.flate = state.flate;
					mirror.open = state.open;
					// A reader may still be watching the replaced copy's open-frame signal.
					mirror.frames.mutate(() => {});
				}
				let index = state.index;
				for (const frame of state.frames.peek()) if (index++ >= mirror.from) appendFrame(mirror, frame);
				next.#attach(mirror, reads);
			}
		};
		hooks.startGroup = (group, start) => {
			if (!Number.isSafeInteger(start) || start < 0) throw new RangeError("invalid group frame start");
			const state = group.#state;
			if (state.total.peek() !== 0 || state.closed.peek() !== undefined || group.#mirrors?.size)
				throw new Error("group already started");
			if (start !== 0 && state.compressed) throw new ProtocolViolation("compressed group lacks its prefix");
			state.index = state.offset = start;
			state.total.set(start);
		};
		hooks.writeGroupFrame = (group, frame, inflated) => group.#writeFrame(frame, inflated);
		hooks.metaGroup = (group) => {
			const state = group.#state;
			if (state.total.peek() !== 0 || state.closed.peek() !== undefined || state.compressed !== undefined)
				throw new Error("group already started");
			group.#meta = true;
		};
		hooks.groupMeta = (group) => group.#meta;
		hooks.keyGroup = (group) => {
			group.#keyed = true;
		};
		hooks.writeGroupHeader = (group, timestamp, size) => group.#writeHeader(timestamp, size);
		hooks.groupCacheBytes = (group) => group.#state.flate?.bytes ?? group.#state.cacheBytes;
		hooks.groupFrameCount = (group) => group.#state.frameCount;
		hooks.groupLastTimedId = (group, timescale) => {
			const state = group.#state;
			const last = state.frameCount - 1;
			const end = hooks.groupWholeEnd(group);
			if (last < 0) return end === undefined ? undefined : end - state.start;
			const id = hooks.groupSourceTimedId(group, last, timescale);
			if (id !== undefined) return id;
			// Without frame 0 the timestamp offset is a lower bound on the last Object ID.
			if (end !== undefined) return end - state.start;
			const latest = state.latestTimestamp;
			if (latest === undefined) return undefined;
			const offset = BigInt(floorAt(latest, timescale)) - state.start;
			return offset > 0n ? offset : 0n;
		};
		hooks.groupSourceTimedId = (group, index, timescale) => {
			const state = group.#state;
			const id = timedId(state, timescale, index);
			const end = hooks.groupWholeEnd(group);
			return id !== undefined && index === state.frameCount - 1 && end !== undefined
				? timestampObjectId(state.start, id, end).id
				: id;
		};
		hooks.groupTimedFrame = (group, id, timescale) => timedFrame(group.#state, id, timescale);
		hooks.groupProgress = (group, fn) => {
			const state = group.#state;
			fn(state.frameCount);
			state.progress.add(fn);
			return () => state.progress.delete(fn);
		};
		hooks.bindGroupTimed = (group, track) => {
			const state = group.#state;
			const timed = track.timescale != null;
			if (state.track !== undefined && (state.track.timescale != null) === timed) return;
			// Another track already holds it to the opposite timedness, empty or not.
			if (state.track !== undefined) throw new TimestampMismatch();
			for (const frame of state.frames.peek()) checkTimed(track, state.start, frame);
			state.track = track;
		};
		hooks.spanGroup = (group, spans) => {
			group.#spans ??= [];
			group.#spans.push(spans);
		};
		hooks.onGroupAbort = (group, fn) => {
			group.#aborted ??= [];
			group.#aborted.push(fn);
		};
		hooks.abortGroup = (group, error) => group.#end(error);
		hooks.overRefresh = (group, ratio) => {
			const state = group.#state;
			if (state.offset !== 0) return false;
			const first = state.frames.peek().first;
			// A shed front, whole frames or the first frame's head, cannot be replayed.
			if (state.index > 0 || headShed(first)) return true;
			if (first === undefined) return false;
			const head = payloadBytes(first);
			// A compressed group sheds only from its front, which the branch above covers.
			const bytes = state.flate?.stored ?? state.written;
			return bytes - head > head * ratio;
		};
		hooks.chargeGroup = (group, charge) => {
			group.#state.charge = charge;
			charge?.resize(group.#state.cacheBytes);
		};
		hooks.shedGroup = (group, options) => group.#shed(options);
		hooks.groupHeld = (group) => group.#state.index;
		hooks.groupShownPast = (group, at, index) => group.#state.shownPast(at, index);
		hooks.markFilled = (group, filled) => {
			group.#state.filled = filled;
		};
		hooks.limitGroup = (group, frames) => {
			// A closed group takes no more frames, but one already past the cap still
			// contradicts the end.
			if (group.#state.frameCount > frames) {
				throw new ProtocolViolation(`group ${group.start} already holds a frame past the track's end`);
			}
			group.#limit = frames;
		};
	}

	/**
	 * Settles once the group closes: `null` on a clean close, or the abort {@link Error}.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#state.closed;
	}

	/** A read handle for this group. */
	consume(): Consumer {
		return this.mirror();
	}

	/**
	 * Create an independent read handle that receives every frame written here.
	 *
	 * Frames written so far are replayed synchronously; later writes and close are teed
	 * in as they happen.
	 *
	 * Without `frames`, a finished group's handle carries its metadata alone, for a timeline that
	 * never reads it.
	 *
	 * @internal Track fan-out and fetch coalescing only. Use {@link consume} instead.
	 */
	mirror({ frames = true }: { frames?: boolean } = {}): Consumer {
		const dst = new GroupState(this.start);
		dst.timestamp = this.#state.timestamp;
		dst.latest = this.#state.latest;
		dst.end = this.#state.end;
		dst.timedLast = this.#state.timedLast;
		dst.flate = this.#state.flate;
		dst.open = this.#state.open;
		dst.compressed = this.#state.compressed;
		dst.charge = this.#state.charge;
		dst.filled = this.#state.filled;
		dst.ended = this.#state.ended;
		// A track restamps its own mirror with when the group joined it.
		dst.created = this.#state.created;
		if (this.#state.index === this.#state.offset && !headShed(this.#state.frames.peek().first)) {
			if (frames) for (const frame of this.#state.frames.peek()) appendFrame(dst, frame);
		} else {
			dst.flate = undefined;
			const closed = this.#state.closed.peek();
			dst.shed = !(closed instanceof Error);
			dst.closed.set(closed instanceof Error ? closed : evicted());
		}
		dst.index = dst.closed.peek() instanceof Error ? this.#state.offset : this.#state.index;
		dst.offset = this.#state.offset;
		// The replay only covers what is still buffered, so the count has to come from the
		// source: it is what names a frame's absolute index, and what a publisher reads
		// to resolve the live edge.
		dst.total.set(this.#state.total.peek());

		if (dst.closed.peek() !== undefined) return makeConsumer(dst);
		const closed = this.#state.closed.peek();
		if (closed !== undefined) {
			dst.end = this.#state.end;
			dst.closed.set(closed);
			return makeConsumer(dst);
		}

		this.#attach(dst, true);
		return makeConsumer(dst);
	}

	/** @internal Read the source's metadata without attaching a reader or copying frames. */
	observe(created: Instant): Consumer {
		return makeConsumer(this.#state, { created, unverified: false });
	}

	// Whether a reader at frame `from` may board this copy: it still holds the frame whole, from
	// frame 0 for a `compressed` rider, which inflates its way there, and the frame is within half
	// the tail of the newest write, or yet to be written, so the reader keeps up unless it falls
	// the other half behind. Mirrors the Rust `group::Handle::admits`, whose `group::admit` is about
	// this for an ingest copy paced at `pace::AHEAD`.
	#boards(from: number, compressed: boolean): boolean {
		const state = this.#state;
		if (state.closed.peek() instanceof Error) return false;
		const frames = state.frames.peek();
		const first = compressed ? 0 : from;
		if (state.index > first || (state.index === first && headShed(frames.first))) return false;
		const start = this.#starts.at(from - state.index);
		if (start === undefined) return true;
		return this.#appended - start <= tailBytes / 2;
	}

	// Whether this copy was reset short while it still holds frame `index` whole, rather than shed or
	// cut short, so a reader there gets at least that frame before it fails.
	#resets(index: number): boolean {
		const { closed, frames, index: held } = this.#state;
		const frame = frames.peek().at(index - held);
		if (!(closed.peek() instanceof Error) || frame === undefined || headShed(frame)) return false;
		return !(frame instanceof Chunked) || frame.done.peek() === null;
	}

	// A mirror holding what this copy still buffers from frame `from`, teeing in later writes, for a
	// reader boarding there. It never buffers the frames before it, so a copy written from below
	// sheds the reader only once it sheds the reader's own frame. A `compressed` copy must still hold
	// frame 0, since its decoder inflates every frame as it is written. Undefined once the copy no
	// longer holds what the reader needs whole, or failed: only a read continuing a group takes one
	// `reset`, and fails with it once it read what is held.
	#mirrorAt(from: number, compressed: boolean, reset = false): GroupState | undefined {
		const state = this.#state;
		const closed = state.closed.peek();
		if (closed instanceof Error && !reset) return undefined;
		const first = compressed ? 0 : from;
		if (state.index > first || (state.index === first && headShed(state.frames.peek().first))) return undefined;
		const dst = new GroupState(this.start);
		dst.timestamp = state.timestamp;
		dst.latest = state.latest;
		dst.end = state.end;
		dst.timedLast = state.timedLast;
		dst.flate = state.flate;
		dst.open = state.open;
		dst.compressed = state.compressed;
		dst.charge = state.charge;
		dst.filled = state.filled;
		dst.ended = state.ended;
		dst.track = state.track;
		dst.created = state.created;
		dst.offset = state.index;
		dst.index = Math.max(state.index, from);
		dst.total.set(state.index);
		for (const frame of state.frames.peek()) appendFrame(dst, frame);
		dst.total.set(state.total.peek());
		if (closed !== undefined) dst.closed.set(closed);
		else this.#attach(dst, true);
		return dst;
	}

	// Tee later writes into `dst`, counting its reader if it `reads`.
	#attach(dst: GroupState, reads: boolean): void {
		this.#mirrors ??= new Map();
		const mirrors = this.#mirrors;
		mirrors.set(dst, reads);
		if (reads) this.#readers++;
		this.#wanted.set(this.#readers > 0);
		dst.reads = (reads) => {
			const was = mirrors.get(dst);
			if (was === undefined || was === reads) return;
			mirrors.set(dst, reads);
			this.#readers += reads ? 1 : -1;
			this.#wanted.set(this.#readers > 0);
		};

		// Track this mirror's close eagerly (not just lazily on the next write) so demand drops the
		// moment the last reader leaves, letting an abandoned fetch cancel even with no more frames.
		dst.unwatch = dst.closed.subscribe((c) => {
			if (c !== undefined) this.#unmirror(dst);
		});
	}

	/**
	 * Watch the mirror readers attached to this group.
	 *
	 * @internal The sessions' own fetch coalescing is its only consumer.
	 */
	demand(): Demand {
		return this.#demand;
	}

	// Stop teeing into `mirror`, which closed, and stop counting its reader.
	#unmirror(mirror: GroupState): void {
		const reads = this.#mirrors?.get(mirror);
		if (reads === undefined) return;
		this.#mirrors?.delete(mirror);
		// A consumer that outlives the group must not pin it, and its buffers, through this.
		mirror.reads = undefined;
		mirror.unwatch?.();
		mirror.unwatch = undefined;
		if (reads) this.#readers--;
		this.#wanted.set(this.#readers > 0);
	}

	/** Writes a frame to the group. */
	writeFrame(frame: Frame) {
		this.#writeFrame(frame);
	}

	/**
	 * Start a frame of `info.size` bytes, written in pieces, as Rust's `create_frame`.
	 *
	 * Readers can stream it as it is written (see {@link Consumer.nextFrame}), so a frame
	 * of any size is held only within the group's retained tail. No other frame can be
	 * written until this one finishes.
	 */
	createFrame(info: FrameInfo): FrameProducer {
		if (this.#meta) throw new Error("a metadata group holds no payload");
		const { size, timestamp } = info;
		if (!Number.isSafeInteger(size) || size < 0) throw new RangeError("invalid frame size");
		const frame = { payload: EMPTY, timestamp };
		const flate = this.#state.flate;
		if (flate) {
			const scaled = this.#rescale(frame);
			const commits = this.#admit(scaled);
			const pending: OpenFrame = {
				kind: "deflate",
				index: this.#state.total.peek(),
				info: { size, timestamp: scaled.timestamp },
			};
			const payload = new Uint8Array(size);
			let written = 0;
			const open = makeFrameProducer(info, {
				written: () => written,
				write: (chunk) => {
					if (this.#state.open.peek() !== pending) throw new Error("group is closed");
					payload.set(chunk, written);
					written += chunk.byteLength;
				},
				finish: () => {
					if (this.#state.open.peek() !== pending) throw new Error("group is closed");
					const slice = flate.push(new Landed({ payload, timestamp: scaled.timestamp }, now()));
					this.#state.open.set(undefined);
					this.#append(slice, undefined);
					return this;
				},
				abort: (error) => this.#end(error),
			});
			this.#state.open.set(pending);
			this.#recordAdmission(commits);
			for (const fn of this.#state.progress) fn(pending.index + 1);
			return open;
		}

		const commits = this.#admit(frame);
		const entry = new Chunked(info);
		const pending: OpenFrame = { kind: "plain", frame: entry };
		this.#append(entry, commits);
		const open = makeFrameProducer(info, {
			written: () => entry.written.peek(),
			write: (chunk) => {
				if (this.#state.open.peek() !== pending) throw new Error("group is closed");
				const bytes = entry.write(chunk);
				this.#state.cacheBytes += bytes;
				this.#state.written += chunk.byteLength;
				this.#appended += bytes;
				this.#state.charge?.touch();
				this.#trim();
				this.#state.charge?.settle();
			},
			finish: () => {
				if (this.#state.open.peek() !== pending) throw new Error("group is closed");
				this.#state.open.set(undefined);
				entry.created = now();
				this.#state.charge?.touch();
				entry.done.set(null);
				// Wake whole-frame readers waiting for it to complete.
				this.#state.frames.mutate(() => {});
				for (const mirror of this.#mirrors?.keys() ?? []) mirror.frames.mutate(() => {});
				return this;
			},
			abort: (error) => this.#end(error),
		});
		this.#state.open.set(pending);
		return open;
	}

	#writeFrame(frame: Frame, inflated?: number) {
		if (this.#meta) throw new Error("a metadata group holds no payload");
		// A frame written whole is the writer's own buffer, at any size, compressed or not. A
		// received slice is held to what its declared plain size allows.
		if (inflated !== undefined && (!this.#state.flate || !Number.isSafeInteger(inflated) || inflated < 0))
			throw new ProtocolViolation("unexpected inflated frame size");
		if (inflated !== undefined && !acceptable(frame.payload.byteLength, inflated)) throw new FrameTooLarge();
		frame = this.#rescale(frame);
		const commits = this.#admit(frame);

		const created = now();
		frame = new Landed(frame, created);
		if (this.#state.flate) {
			frame = this.#state.flate.push(frame, inflated);
		}
		this.#append(frame, commits);
	}

	/** Write the next frame's timestamp and exact plain byte length to a metadata copy. */
	writeHeader(info: FrameInfo): void {
		checkHeaderSize(info.size);
		this.#writeHeader(info.timestamp, info.size);
	}

	// Write the header of a frame of `size` plain bytes into a metadata copy: no payload, so it
	// costs the cache only its slot.
	#writeHeader(timestamp: Timestamp, size: number) {
		if (!this.#meta) throw new Error("a payload group takes no header alone");
		const frame = this.#rescale({ payload: EMPTY, timestamp });
		const commits = this.#admit(frame);
		this.#append(new Header(frame.timestamp, size, now()), commits);
	}

	// `frame` held in the track's timescale, rounded down, as Rust's `write_frame` holds it: two
	// starts within one unit tie, as they do once on the wire.
	#rescale(frame: Frame): Frame {
		const track = this.#state.track;
		if (!track) return frame;
		const rescaled = rescaleIn(track, frame.timestamp, this.#state.start);
		const moved = rescaled.scale !== frame.timestamp.scale || rescaled.value !== frame.timestamp.value;
		return moved ? { payload: frame.payload, timestamp: rescaled } : frame;
	}

	// Check that the next frame may be written, returning what records its admission.
	#admit(frame: Frame): (() => void)[] | undefined {
		// Refuse further writes before inspecting or changing committed content.
		if (this.#state.closed.peek() !== undefined) throw new Error("group is closed");
		if (this.#state.open.peek()) throw new Error("a frame is still being written");
		if (this.#state.total.peek() === Number.MAX_SAFE_INTEGER)
			throw new ProtocolViolation("group frame index exceeds the safe integer range");
		checkTimed(this.#state.track, this.#state.start, frame);
		// A group's timestamps never decrease, so lite-07 carries them as unsigned deltas and a
		// moq-transport Object ID as their offset from the start.
		const { latest, track } = this.#state;
		if (latest !== undefined && frame.timestamp.scale !== undefined) {
			// Compared as the wire carries them, at the track's timescale rounded down.
			const below =
				track?.timescale == null
					? frame.timestamp.isBefore(latest)
					: floorAt(frame.timestamp, track.timescale) < floorAt(latest, track.timescale);
			if (below) throw new TimestampMismatch();
		}
		if (this.#limit !== undefined && this.#state.total.peek() >= this.#limit) {
			throw new Error(`frame ${this.#state.total.peek()} is past the track's end`);
		}
		// A keyed group's timed frame 0 sits at its key, which names the group, or lite-07 could
		// not carry it.
		if (
			this.#keyed &&
			this.#state.total.peek() === 0 &&
			track?.timescale != null &&
			frame.timestamp.scale !== undefined &&
			BigInt(floorAt(frame.timestamp, track.timescale)) !== this.#state.start
		)
			throw new TimestampMismatch();
		// Each frame must fit between its neighbors in every track it joined, checked before any
		// of them records it, so a refusal leaves the group and its tracks as they were.
		const spans = this.#spans;
		if (!spans) return undefined;
		const at = this.#raw(frame.timestamp);
		if (at === undefined) return undefined;
		if (this.#state.total.peek() === 0) {
			const commits = spans.map((span) => span.admit(at));
			commits.push(() => {
				this.#checked = true;
			});
			return commits;
		}
		return this.#checked ? spans.map((span) => span.reach(at)) : undefined;
	}

	// `timestamp` as a raw count in the track's timescale, or a scale-less track's key: undefined
	// before the track says which timescale it is in.
	#raw(timestamp: Timestamp): bigint | undefined {
		if (timestamp.scale === undefined) return BigInt(timestamp.value);
		const timescale = this.#state.track?.timescale;
		// A streamed frame keeps the timestamp it was created with, in any scale.
		return timescale == null ? undefined : BigInt(floorAt(timestamp, timescale));
	}

	#append(frame: Frame, commits: (() => void)[] | undefined) {
		const bytes = frameBytes(frame);
		this.#state.cacheBytes += bytes;
		this.#state.written += bytes - FRAME_BYTES;
		this.#starts.push(this.#appended);
		this.#appended += bytes;
		this.#state.charge?.touch();
		appendFrame(this.#state, frame);
		this.#recordAdmission(commits);

		const index = this.#state.total.peek() - 1;
		for (const mirror of this.#mirrors?.keys() ?? []) {
			if (mirror.closed.peek() !== undefined) this.#unmirror(mirror);
			// A mirror taken over from a failed copy already holds the frames that copy wrote.
			else if (index >= mirror.total.peek()) appendFrame(mirror, frame);
		}
		this.#trim();
		// Past the frame's own bookkeeping: the track's idle scan may evict other groups.
		this.#state.charge?.settle();
	}

	#recordAdmission(commits: (() => void)[] | undefined) {
		for (const commit of commits ?? []) commit();
	}

	// Shed the front past the live tail budget.
	#trim(): void {
		this.#shedFront(tailBytes, 1);
	}

	// Shed the front for the session's live-edge budget. A frame still arriving always stays.
	#shed({ excess, end, newest = false }: Shed): void {
		const state = this.#state;
		const open = newest ? state.closed.peek() === undefined : state.open.peek()?.kind === "plain";
		this.#shedFront(excess === undefined ? 0 : Math.max(0, state.cacheBytes - excess), open ? 1 : 0, end);
	}

	// Shed frames below index `end` off the front until at most `target` bytes are held, never the
	// newest `keep` frames, of which a chunked one gives up all but its newest segment.
	#shedFront(target: number, keep: number, end = Number.POSITIVE_INFINITY): void {
		const state = this.#state;
		const frames = state.frames.peek();
		const bytes = state.cacheBytes;
		while (state.cacheBytes > target && state.index < end) {
			const front = frames.first;
			if (!front) break;
			// A chunked front frame sheds its sealed segments first, keeping only its newest.
			const freed = front instanceof Chunked ? front.shed() : 0;
			if (freed > 0) {
				state.cacheBytes -= freed;
				continue;
			}
			// The newest frame stays readable: its writer holds it whole anyway.
			if (frames.length <= keep) break;
			this.#shift();
		}
		this.#shedMirrors(bytes);
		state.charge?.resize(state.cacheBytes);
	}

	// Drop the front frame.
	#shift(): void {
		const state = this.#state;
		const front = state.frames.peek().shift() as Frame;
		this.#starts.shift();
		state.cacheBytes -= frameBytes(front);
		if (front instanceof Chunked) front.release();
		state.index++;
	}

	// Release what the front shed since it held `bytes`, and end the mirrors that can no longer
	// read from their start.
	#shedMirrors(bytes: number): void {
		const state = this.#state;
		const frames = state.frames.peek();
		if (state.cacheBytes === bytes) return;
		// Whether a plain reader past what went still inflates its way through it. A finished group
		// no longer knows its readers, so any may read what is left.
		let wanted = state.closed.peek() === null && frames.length > 0;
		const lost = headShed(frames.first);
		for (const mirror of this.#mirrors?.keys() ?? []) {
			// A mirror that has not taken the front frame can no longer read it from its start.
			if (mirror.closed.peek() !== undefined) continue;
			const front = Math.max(mirror.index, mirror.from);
			if (front > state.index || (front === state.index && !lost)) {
				wanted ||= !mirror.raw;
				continue;
			}
			mirror.discard();
			mirror.shed = true;
			mirror.closed.set(evicted());
			this.#unmirror(mirror);
		}
		state.flate?.shed(state.index, wanted);
	}

	/**
	 * Ends the group without saying where it ends, returning it as {@link Finished}: every frame
	 * written reaches its readers, but they can't tell the group is whole. Idempotent, as the
	 * Rust `group::Producer::finish`.
	 * @deprecated Use {@link finishAt} with the end: `start + 1n` on an untimed track, the next
	 * group's start for an earlier timed group, or the final frame's presentation end for the last
	 * timed group. The last frame's timestamp is an accepted fallback, but a time seek can skip
	 * content at that exact timestamp.
	 */
	finish(): Finished {
		this.#end(null);
		return this;
	}

	/**
	 * Ends the group whole at `end`, the exclusive end of its presentation in the track's
	 * timescale, returning it as {@link Finished}, as the Rust `group::Producer::finish_at`. An
	 * `end` below the group's start, below its highest frame timestamp, or past the start of the
	 * next group its track holds throws {@link TimestampMismatch}; one equal to any of them is
	 * accepted.
	 *
	 * For the final timed group, use the end of the last frame's presentation. For a
	 * one-tick frame whose timestamp is already in the track's timescale, use
	 * `group.finishAt(BigInt(Math.floor(last.value)) + 1n)`. Ending at the timestamp
	 * itself is allowed but can exclude that frame from time seeks. On an untimed track
	 * use `group.finishAt(group.start + 1n)`. For earlier groups pass the next group's start.
	 */
	finishAt(end: bigint): Finished {
		if (end < this.start || end < this.#highest(this.#state.latest)) throw new TimestampMismatch();
		if (this.#state.closed.peek() !== undefined) return this;
		// Checked even on a copy started past frame 0: the end it declares is the whole group's.
		// A whole empty group has no frame 0 to bind its start. A partial copy starts past zero.
		const commits = this.#state.total.peek() === 0 ? this.#spans?.map((span) => span.admit(this.start)) : undefined;
		const ends = this.#spans?.map((span) => span.finish(end));
		this.#state.end = end;
		this.#end(null);
		// A frame still being written fails the group instead, which then reaches nothing.
		if (this.#state.closed.peek() === null) {
			this.#recordAdmission(commits);
			this.#recordAdmission(ends);
		}
		return this;
	}

	// The highest frame timestamp in the track's timescale, or the start when there is none to
	// compare: no frame is timed, or no track says which timescale `end` is in.
	#highest(latest: Timestamp | undefined): bigint {
		const track = this.#state.track;
		if (latest === undefined || track?.timescale == null) return this.start;
		// A streamed frame keeps the timestamp it was created with, in any scale.
		return BigInt(floorAt(latest, track.timescale));
	}

	/**
	 * Gives the group up for now. The track withholds it from readers that haven't taken it yet.
	 * Readers already holding it can drain buffered frames before they end with `StreamCode.Cancel`.
	 * A declared end above it settles cleanly only once the group is recreated whole, skipped, or
	 * dropped. A no-op once the group finished, aborted, or skipped. Mirrors Rust's `group::Producer::abort`.
	 */
	abort(): void {
		this.#end(new StreamError(StreamCode.Cancel, { message: "group aborted" }));
	}

	/**
	 * Declares that the group will never exist. Unread frames are discarded, readers end with
	 * `StreamCode.Skip`, and its track records the key while the bounded admission window lasts, refusing to create it
	 * again until fresh Max Age and retired skip history are forgotten. Once both indexes forget it,
	 * an old group may be admitted again. Keep a sufficiently long history handler authoritative
	 * for retired read verdicts and preserve skipped keys across replay. A no-op once the group
	 * finished, aborted, or skipped. Mirrors the Rust
	 * `group::Producer::skip`.
	 */
	skip(): void {
		this.#end(new StreamError(StreamCode.Skip, { message: "group skipped" }));
	}

	#end(outcome: Error | null) {
		if (this.#state.closed.peek() !== undefined) return;
		// A frame cut short leaves the group incomplete, so even a clean end fails it.
		let cut: Chunked | undefined;
		const open = this.#state.open.peek();
		if (open) {
			const ended = this.#state.frameCount;
			for (const state of [this.#state, ...(this.#mirrors?.keys() ?? [])]) state.ended = ended;
			this.#state.open.set(undefined);
			outcome ??= new Error("group finished while a frame was being written");
			if (open.kind === "plain") cut = open.frame;
		}
		const skipped = outcome instanceof StreamError && outcome.code === StreamCode.Skip;
		const held = !skipped && outcome !== null && this.#holds > 0;
		// A held copy's duplicate continues each mirror from the frame it reached, so a mirror
		// drops the frame cut short before its reader takes it. One whose reader took it lost it.
		if (held && cut) {
			const index = this.#state.total.peek() - 1;
			for (const mirror of this.#mirrors?.keys() ?? []) {
				// A mirror taken over past the cut frame never got it from this copy.
				if (index < mirror.from) continue;
				if (mirror.frames.peek().last === cut) {
					mirror.frames.mutate((frames) => frames.pop());
					mirror.total.update((total) => total - 1);
				} else if (mirror.closed.peek() === undefined) mirror.closed.set(outcome);
			}
		}
		cut?.done.set(outcome);
		this.#state.flate?.finish();
		if (skipped) {
			// A skip retracts the prefix too, including on a copy held for recovery.
			this.#starts = new Queue();
			this.#state.discard();
			for (const mirror of this.#mirrors?.keys() ?? []) mirror.discard();
		}
		this.#state.closed.set(outcome);

		if (!held) this.#failHeld();
		if (outcome) for (const fn of this.#aborted ?? []) fn(outcome);
		this.#aborted = undefined;
	}

	// End the open mirrors, once this copy closed and no duplicate held for it can take over.
	#failHeld(): void {
		const outcome = this.#state.closed.peek();
		if (outcome === undefined) return;
		for (const mirror of this.#mirrors?.keys() ?? []) {
			if (mirror.closed.peek() === undefined) {
				if (outcome === null) mirror.end = this.#state.end;
				mirror.closed.set(outcome);
			}
			this.#unmirror(mirror);
		}
	}
}

// Each track dates and verifies the same source independently.
type Observation = Pick<GroupState, "created" | "unverified">;

let makeConsumer: (state: GroupState, observer?: Observation) => Consumer;

// A replacement copy asked for on behalf of one consumer, settled or still out.
interface FrameAttempt {
	frame: Chunked;
	revision: unknown;
	ready: Once<ReadGroupFrame | Error>;
	candidate?: Consumer;
	route?: Replacement;
	stop(adopted?: boolean): void;
}

interface Attempt {
	/** Why it was asked for. */
	cause: RecoverCause["kind"];
	abort: AbortController;
	result: Promise<void>;
	outcome?: { kind: "short" } | { kind: "settled"; replacement?: Replacement };
}

// What a wait on `expiry` giving its group up watches.
function staleWaits(expiry: Expiry | undefined): readonly Getter<unknown>[] {
	return expiry?.stale ? [expiry.stale] : (expiry?.changed ?? []);
}

// `Consumer.expired`: judges the drift budget only while something listens, so racing it once
// per write leaks nothing, and a group nobody watches pays nothing. The verdict latches.
class Expired implements GetPromise<Error> {
	#judge: () => Error | undefined;
	#changed: () => readonly Getter<unknown>[];
	#listeners = new Set<(value: Error | undefined) => void>();
	// The drift inputs watched while anything listens.
	#unwatch?: Dispose[];

	constructor(judge: () => Error | undefined, changed: () => readonly Getter<unknown>[]) {
		this.#judge = judge;
		this.#changed = changed;
	}

	peek(): Error | undefined {
		return this.#judge();
	}

	subscribe(fn: (value: Error | undefined) => void): Dispose {
		this.#listeners.add(fn);
		this.#watch();
		return () => {
			this.#listeners.delete(fn);
			if (this.#listeners.size === 0) this.#stop();
		};
	}

	watch(fn: (value: Error | undefined) => void): Dispose {
		return watchVia(this, fn);
	}

	changed(): Promise<Error | undefined>;
	changed(fn: (value: Error | undefined) => void): Dispose;
	changed(fn?: (value: Error | undefined) => void): Promise<Error | undefined> | Dispose {
		if (!fn) return new Promise((resolve) => this.changed(resolve));
		const dispose = this.subscribe((value) => {
			dispose();
			fn(value);
		});
		return dispose;
	}

	// biome-ignore lint/suspicious/noThenProperty: Expired is intentionally awaitable.
	then<R1 = Error, R2 = never>(
		onFulfilled?: ((value: Error) => R1 | PromiseLike<R1>) | null,
		onRejected?: ((reason: unknown) => R2 | PromiseLike<R2>) | null,
	): PromiseLike<R1 | R2> {
		return new Promise<Error>((resolve) => {
			const value = this.peek();
			if (value) resolve(value);
			else this.changed((value) => value && resolve(value));
		}).then(onFulfilled, onRejected);
	}

	// Watch the current drift inputs again, since an adopted copy brings its own.
	refresh(): void {
		if (!this.#unwatch) return;
		this.#stop();
		this.#watch();
	}

	#watch(): void {
		if (this.#unwatch) return;
		this.#unwatch = this.#changed().map((changed) => changed.subscribe(() => this.#check()));
		// Judging arms the wall-clock wakeup; a verdict already reached notifies after `subscribe`
		// returns, as a signal would.
		if (this.peek()) queueMicrotask(() => this.#check());
	}

	#check(): void {
		const value = this.peek();
		if (!value) return;
		this.#stop();
		const listeners = [...this.#listeners];
		this.#listeners.clear();
		for (const fn of listeners) fn(value);
	}

	#stop(): void {
		for (const dispose of this.#unwatch ?? []) dispose();
		this.#unwatch = undefined;
	}
}

type ReadMode = "collect" | "stream" | "header" | "finish";

// What became of a copy's clean close that named no end, once a read looked past it. Mirrors the
// Rust `Closed`.
type Close =
	// Closed after `at` frames. It gives way once the copy read shows one past them.
	| { kind: "pending"; at: number }
	// Another copy showed `shown` frames, so a close below them ends nothing.
	| { kind: "outrun"; shown: number }
	// No route read on past it, so every later read ends there.
	| { kind: "final" };

// A consumer can finish from its own verdict or from the shared group state. Keep one stable
// public handle while letting peek() observe either source synchronously, before signal
// subscribers run in the next microtask. The source is re-read on every check, since a
// recovered group moves to another copy's state, and `final` says whether its value ends the
// consumer: a failure recovery can still continue does not, so it never reaches a caller. Built
// on first read, which only a caller holding the group makes: a reader attaches its recovery
// (`hooks.recoverGroup`) before handing the group out, and the track's own scans read
// `hooks.groupFailed` instead. A front serving another front is the exception: the inner front
// holds the handle before the outer attaches its recovery, so attaching rebuilds a handle that
// latched a failure, and the inner front alone keeps the failure it saw.
//
// `final` may judge a short close (see `Consumer.#continues`) when told to `look`: a handle that
// `looks` does whenever its caller peeks or awaits it, as a read would, and an internal watcher's
// never does, leaving the judgment to the reader.
class CombinedClosed implements GetPromise<Error | null> {
	#preferred: Once<Error>;
	#source: () => Once<Error | null>;
	#final: (value: Error | null, look: boolean) => boolean;
	#looks: boolean;
	// Callers watching it now, so a change they wake for is a look: one per live subscription,
	// and one for good per awaited promise, which waits until the handle settles.
	#watchers = 0;
	#value = new Once<Error | null>();
	#watched?: Once<Error | null>;
	// The watcher on `#watched`, replaced when a recovery moves to another copy's state.
	#unwatch?: Dispose;
	#dispose: Dispose[] = [];

	constructor(
		preferred: Once<Error>,
		source: () => Once<Error | null>,
		final: (value: Error | null, look: boolean) => boolean,
		looks: boolean,
	) {
		this.#preferred = preferred;
		this.#source = source;
		this.#final = final;
		this.#looks = looks;
		if (this.#sync(false)) return;
		this.#dispose.push(preferred.changed(() => this.#sync(this.#watchers > 0)));
	}

	#sync(look: boolean): boolean {
		if (this.#value.peek() !== undefined) return true;
		const preferred = this.#preferred.peek();
		const source = this.#source();
		const current = source.peek();
		const value =
			preferred !== undefined
				? preferred
				: current !== undefined && this.#final(current, look && this.#looks)
					? current
					: undefined;
		// Judging a short close final refreshes this handle, which may have settled it already.
		if (this.#value.peek() !== undefined) return true;
		// Or left a copy that failed for the close before it, on a handle still being built.
		if (this.#source() !== source) return this.#sync(look);
		if (value === undefined) {
			if (this.#watched !== source) {
				this.#unwatch?.();
				this.#watched = source;
				this.#unwatch = source.changed(() => this.#sync(this.#watchers > 0));
			}
			return false;
		}

		this.#value.set(value);
		for (const dispose of this.#dispose) dispose();
		this.#dispose = [];
		this.#unwatch?.();
		this.#unwatch = undefined;
		this.#watched = undefined;
		return true;
	}

	refresh() {
		this.#sync(this.#watchers > 0);
	}

	// The value it settled with, without looking again.
	latched(): Error | null | undefined {
		return this.#value.peek();
	}

	peek(): Error | null | undefined {
		this.#sync(true);
		return this.#value.peek();
	}

	changed(): Promise<Error | null | undefined>;
	changed(fn: (value: Error | null | undefined) => void): Dispose;
	changed(fn?: (value: Error | null | undefined) => void): Promise<Error | null | undefined> | Dispose {
		if (!fn) {
			this.#watchers++;
			this.#sync(true);
			return this.#value.changed();
		}
		return this.#watch(() => this.#value.changed(fn));
	}

	subscribe(fn: (value: Error | null | undefined) => void): Dispose {
		return this.#watch(() => this.#value.subscribe(fn));
	}

	watch(fn: (value: Error | null | undefined) => void): Dispose {
		return this.#watch(() => this.#value.watch(fn));
	}

	// Counts a subscription as watching until its caller disposes it, as a race does once decided.
	#watch(subscribe: () => Dispose): Dispose {
		this.#watchers++;
		this.#sync(true);
		const dispose = subscribe();
		let live = true;
		return () => {
			if (live) {
				live = false;
				this.#watchers--;
			}
			dispose();
		};
	}

	// biome-ignore lint/suspicious/noThenProperty: CombinedClosed is intentionally awaitable.
	then<R1 = Error | null, R2 = never>(
		onFulfilled?: ((value: Error | null) => R1 | PromiseLike<R1>) | null,
		onRejected?: ((reason: unknown) => R2 | PromiseLike<R2>) | null,
	): PromiseLike<R1 | R2> {
		this.#watchers++;
		this.#sync(true);
		return this.#value.then(onFulfilled, onRejected);
	}
}

/**
 * The read side of an ordered stream of frames within a track.
 *
 * Created internally: obtain one from {@link Producer.consume} or a track subscriber's
 * group reads.
 *
 * @public
 */
export class Consumer {
	/** Where this group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;

	#state: GroupState;
	readonly #observer?: Observation;
	// The copy it was mirrored from, which that copy's cache evicts.
	readonly #mirrored: GroupState;
	#expiry?: Expiry;
	// The budget in milliseconds the group was judged stale under, once it was.
	#staleUnder?: number;
	// Carries the group across its logical track's route changes; see `resume.ts`.
	#recover?: GroupRecover;
	// Judges a short close the recovery left open again once its route changes, which may leave
	// the close standing, so a caller awaiting `closed` without reading sees that too.
	#rejudge?: Dispose;
	// A replacement asked for while the copy being read stalls, raced against that copy.
	#attempt?: Attempt;
	// A stalled frame can make progress while a single replacement request stays out.
	#frameAttempt?: FrameAttempt;
	// The frame a replacement copy resumes at: frames below it were read from an earlier copy.
	#skip = 0;
	// Completion may move to a shorter copy before the metadata reader takes these.
	#headers?: Queue<ReadGroupFrame>;
	// One past the last frame handed to this reader's caller: frames a filtered read discarded
	// below its `from` were never delivered.
	#delivered = 0;
	// This reader's own failure, set once, including a budget that gave up on the group: it
	// ends the consumer whatever its copy does. See `#fail`.
	#verdict = new Once<Error>();
	#closed?: CombinedClosed;
	// Settles as `#closed` does, for internal watchers, which never judge a short close.
	#quiet?: CombinedClosed;
	// Settles once {@link done}: its reader read or released everything it holds.
	#finished?: CombinedClosed;
	#expired?: Expired;
	// Closed by its reader, which ends it whatever is left unread.
	#released = false;
	// Where its reads end cleanly, for a fetch of the group's first frames alone (see `#reach`).
	#cap?: number;
	// The clean close of the group this read looked past, or ended at (see `#continues`).
	#close?: Close;
	// Frame reads still out, which end the group at a close that stands once the budget gives up.
	#reading = 0;
	// Settles once this reader is released, made only when something waits on it.
	#releasing?: PromiseWithResolvers<void>;
	// The arrival of the copy first read, kept once a replacement copy is adopted.
	#created?: Instant;
	// The last frame handed out to stream before it completed. Hold its flight until the frame settles.
	#streamed?: Chunked;
	// What this reader boards once the copy it reads shed the frame it reads next, given by the
	// track that handed it out. See `#board`.
	#flights?: Flights;
	// The copy it boarded, once it did: a flight when `#aboard`, which it hands over from to a copy
	// further along (see `#handOver`).
	#copy?: Producer;
	#aboard = false;
	// The frame it boarded its flight at, until it hands over off a flight: a flight that fails
	// before this reader reads past it brought it nothing (see `#refused`).
	#boardedAt?: number;
	// The flight it waits on, once nothing held its frame.
	#flying?: Flying;
	// Nothing could board it past the shed of the copy it reads, which then stands.
	#grounded = false;
	// Wakes boarding on release and metadata completion when the last header drains.
	#wake = new Signal(0);

	private constructor(state: GroupState, observer?: Observation) {
		this.#observer = observer;
		this.#state = state;
		this.#mirrored = state;
		this.start = state.start;
	}

	/**
	 * When the group joined its track at this hop, before its first frame, on the installed
	 * clock: its header was received, or it was fetched or created here.
	 *
	 * A reader that gets to the group late still measures from when it landed, as
	 * {@link Frame.created} does for each frame. A consumer resumed onto a replacement copy
	 * keeps the original group's arrival.
	 */
	get created(): Instant {
		return this.#created ?? this.#state.created;
	}

	/**
	 * Where the group ends in its track's timescale, once its producer finished it whole with
	 * {@link Producer.finishAt}'s `end`: undefined while it is open, or when it ended without one.
	 */
	get end(): bigint | undefined {
		return this.#state.closed.peek() === null ? this.#state.end : undefined;
	}

	/**
	 * Settles when this consumer reaches a terminal state: `null` after a clean close has no
	 * unread or in-flight frames, or the terminal {@link Error}.
	 * Peek it synchronously (`undefined` while open), observe it reactively, or `await` it.
	 */
	get closed(): GetPromise<Error | null> {
		this.#closed ??= this.#makeClosed(true);
		return this.#closed;
	}

	#makeClosed(looks: boolean): CombinedClosed {
		return new CombinedClosed(
			this.#verdict,
			() => this.#state.closed,
			(value, look) =>
				value instanceof Error
					? !this.#recovers(value) && !this.#closes()
					: (this.#released || this.#bufferedFrames().length === 0) && !this.#continues(look),
			looks,
		);
	}

	// Settles with its terminal state once {@link done}, unlike {@link closed}, which a failure
	// settles while frames are still unread. Internal, so it never judges a short close itself.
	#done(): GetPromise<Error | null> {
		this.#finished ??= new CombinedClosed(
			this.#verdict,
			() => this.#state.closed,
			(value) =>
				(value instanceof Error ? !this.#recovers(value) && !this.#closes() : !this.#continues(false)) &&
				(this.#released || this.#bufferedFrames().length === 0),
			false,
		);
		return this.#finished;
	}

	#refresh(): void {
		this.#closed?.refresh();
		this.#quiet?.refresh();
		this.#finished?.refresh();
	}

	/**
	 * Settles with a `StreamError` of code `Old` once the subscription's live max gives up
	 * on this group, even after every frame was read or the group closed: a publisher still
	 * writing or draining it races its writes against this, and against {@link closed}
	 * settling with an error, and abandons the stream once either does. Peek it synchronously
	 * (`undefined` while within budget), or race it, which stops watching the budget once the
	 * race ends.
	 *
	 * @internal Wire publishers only.
	 */
	get expired(): GetPromise<Error> {
		this.#expired ??= new Expired(
			() => {
				// The read still out takes the clean end, as the Rust publishers poll it first.
				if (this.#reading > 0 && this.#stands()) return undefined;
				if (!(this.#state.closed.peek() instanceof Error)) this.#stale();
				const verdict = this.#verdict.peek();
				return verdict instanceof StreamError && verdict.code === StreamCode.Old ? verdict : undefined;
			},
			() => staleWaits(this.#expiry),
		);
		return this.#expired;
	}

	/**
	 * The budget in milliseconds this group was judged stale under, `NO_MAX_DELAY` for the
	 * publisher's max age, or undefined while it was not, or by a budget it does not know.
	 *
	 * @internal Wire publishers only.
	 */
	get staleUnder(): number | undefined {
		return this.#staleUnder;
	}

	// The failure that ends this reader, as `closed` would settle with it, without building that
	// handle: a track's scans read this, so none latches a failure before a reader attaches the
	// recovery that continues past it.
	#failed(): Error | undefined {
		const verdict = this.#verdict.peek();
		if (verdict) return verdict;
		const closed = this.#state.closed.peek();
		if (!(closed instanceof Error) || this.#recovers(closed) || this.#stands()) return undefined;
		return this.#refused(closed)?.error ?? closed;
	}

	// Whether a failure of the copy being read may still be continued: on a flight past a shed
	// front, or from another route.
	#recovers(failed: Error): boolean {
		// A shed no handler can fly is a failure, as the Rust `board` finds nothing without handlers.
		const flies = this.#flying !== undefined || this.#flights?.flies() === true;
		return (
			(this.#boards() && flies) ||
			(!this.#verdict.peek() && this.#recover?.wants({ kind: "failed", error: failed }) === true)
		);
	}

	// Whether this reader may still board past a shed of the copy it reads (see `#board`).
	#boards(): boolean {
		return (
			this.#state.shed &&
			this.#flights !== undefined &&
			!this.#grounded &&
			!this.#released &&
			!this.#verdict.peek()
		);
	}

	// The copy of the group a reader at frame `index` rides, furthest along of those that admit it,
	// other than the one it reads; with `past`, only one holding more frames. Mirrors the Rust
	// `TrackState::ride`.
	#rideable(index: number, past?: number): { group: Producer; flight: boolean } | undefined {
		const flights = this.#flights;
		if (!flights) return undefined;
		const compressed = this.#state.compressed === true;
		let best: { group: Producer; flight: boolean; committed: number } | undefined;
		for (const { group, flight } of flights.copies()) {
			if (group === this.#copy) continue;
			const along = committed(group);
			if (past !== undefined && along <= past) continue;
			if (best && along <= best.committed) continue;
			if (admits(group, index, compressed)) best = { group, flight, committed: along };
		}
		return best;
	}

	// Read on from copy `group`, a flight when `flight`, from frame `index`. Returns whether it
	// still held the frame. The copy left behind stops teeing into the state read so far.
	#ride(group: Producer, flight: boolean, index: number): boolean {
		const next = mirrorAt(group, index, this.#state.compressed === true);
		if (!next) return false;
		const left = this.#state;
		this.#outlive();
		this.#created ??= left.created;
		next.raw = left.raw;
		this.#state = next;
		this.#copy = group;
		this.#aboard = flight;
		this.#boardedAt = flight ? index : undefined;
		this.#grounded = false;
		this.#skip = Math.max(this.#skip, index);
		// Drop the frames before it now, so the copy shedding them never sheds this reader.
		this.#bufferedFrames();
		if (left.closed.peek() === undefined) left.closed.set(null);
		this.#refresh();
		this.#expired?.refresh();
		return true;
	}

	// While riding a flight, at a frame boundary, move onto a copy further along that admits this
	// reader: the live copy once within reach, or a faster flight. The flight left behind ends once
	// its last rider leaves. Mirrors the Rust `track::hand_over`.
	#handOver(): void {
		const copy = this.#copy;
		if (!copy || this.#verdict.peek() || this.#released) return;
		// A frame still streaming from the flight is read from it whole.
		if (this.#streamed && this.#streamed.done.peek() === undefined) return;
		const index = this.#index();
		const ahead = this.#rideable(index, committed(copy));
		if (ahead) this.#ride(ahead.group, ahead.flight, index);
	}

	// Board a copy holding the frame this reader reads next, which the copy it read shed: one that
	// admits it, else a flight the track's handlers bring, as the Rust `group::Consumer::board`
	// does. Returns whether to look again; false once nothing serves it, so the shed stands and the
	// track's publisher is asked for a new group. `read` records a board this read already made: the
	// copy just boarded shed the frame before the reader took it, so boarding again fares no better.
	async #board(read: { boarded: boolean }, from = 0): Promise<boolean> {
		if (!this.#boards()) return false;
		const flights = this.#flights as Flights;
		let flying = this.#flying;
		// The copy read shows no stall the budget can judge, so it judges the wait for a flight itself,
		// as the Rust `poll_boarding` does.
		if (this.#lapse()) {
			this.#flying = undefined;
			flying?.leave();
			this.#refresh();
			return true;
		}
		if (!flying) {
			if (read.boarded) {
				this.#ground();
				return false;
			}
			read.boarded = true;
			// A filtered read wants nothing below `from`, so no flight brings it.
			const index = Math.max(this.#index(), from);
			const ride = this.#rideable(index);
			if (ride && this.#ride(ride.group, ride.flight, index)) return true;
			// A compressed group's later frames build on the ones before, so its flight starts at frame 0.
			flying = flights.fly(this.#state.compressed ? 0 : index, (group) => {
				if (this.#flying === flying) this.#ride(group, true, index);
			});
			if (!flying) {
				this.#ground();
				return false;
			}
			this.#flying = flying;
		}
		while (this.#flying === flying && !flying.done()) {
			if (this.#lapse()) {
				this.#flying = undefined;
				flying.leave();
				this.#refresh();
				return true;
			}
			await Signal.race(flying.changed, this.#wake, ...staleWaits(this.#expiry));
		}
		// Given up meanwhile: look again.
		if (this.#flying !== flying) return true;
		this.#flying = undefined;
		const answer = flying.answer();
		if (answer?.kind === "flight") return true;
		if (this.#closes()) return true;
		// Nothing flew: a group its handler judged too old is stale, else the shed stands.
		flights.shed();
		const stale =
			answer?.kind === "refused" && answer.error instanceof StreamError && answer.error.code === StreamCode.Old;
		this.#fail(
			stale ? new StreamError(StreamCode.Old, { message: `group ${this.start} is too old to fly` }) : evicted(),
		);
		this.#refresh();
		return true;
	}

	// Nothing boards this reader past the shed, which stands: ask the track for a new group.
	#ground(): void {
		this.#grounded = true;
		this.#flights?.shed();
		this.#refresh();
	}

	// How the flight this reader is aboard failing with `closed` ends it, when it failed before
	// bringing the reader's frame: as a refusal, since a relay accepts a flight before its upstream
	// answers. `Old` stands, anything else leaves the shed, as the Rust `flight_failed` maps it.
	#refused(closed: Error): { error: Error; stale: boolean } | undefined {
		if (!this.#aboard || this.#state.shed || this.#boardedAt !== this.#index()) return undefined;
		const stale = closed instanceof StreamError && closed.code === StreamCode.Old;
		return { error: stale ? closed : evicted(), stale };
	}

	// End this reader as its flight's refusal, `refused`, says, asking for a new group unless stale.
	#refuse(refused: { error: Error; stale: boolean }): void {
		if (this.#closes()) return;
		if (!refused.stale) this.#flights?.shed();
		this.#fail(refused.error);
		this.#refresh();
	}

	// Whether the read may go on past a close of the copy being read that names no end (a FIN
	// without GROUP_END), with every frame it delivered read: the group may hold more, which the
	// route that replaced the copy reads on from. A read that reaches the close (`decide`) judges
	// it, once: recovery decides whether a newer route can continue it, and otherwise the read ends
	// there for good, so every later look agrees. Until then it may go on, so the end is not yet final.
	#continues(decide: boolean, finishing = false): boolean {
		if (this.#close?.kind === "final" || this.#released || !this.#recover || this.#verdict.peek()) return false;
		const state = this.#state;
		if (
			state.closed.peek() !== null ||
			state.end !== undefined ||
			(!finishing && this.#bufferedFrames().length > 0)
		)
			return false;
		if (!decide) return true;
		if (this.#recover.wants({ kind: "closed" })) {
			this.#rejudge ??= this.#recover.changed.changed(() => {
				this.#rejudge = undefined;
				this.#refresh();
			});
			return true;
		}
		this.#end();
		return false;
	}

	// Where a copy closed the group with the copy read since showing no frame past it.
	#standing(): number | undefined {
		const close = this.#close;
		if (close?.kind !== "pending") return undefined;
		return this.#state.shownPast(close.at, this.#index()) === undefined ? close.at : undefined;
	}

	// As `#standing`, else where the copy read closed it short itself, unless below a frame this
	// reader was delivered or another copy showed.
	#closedAt(): number | undefined {
		const standing = this.#standing();
		if (standing !== undefined) return standing;
		const { closed, end, total } = this.#state;
		if (closed.peek() !== null || end !== undefined) return undefined;
		const shown = this.#close?.kind === "outrun" ? this.#close.shown : 0;
		return Math.max(this.#delivered, shown) <= total.peek() ? total.peek() : undefined;
	}

	// Whether an earlier copy's close ends the group once the copy read gives out: no copy shows a
	// frame past it, so nothing says the group holds more than this reader has.
	#stands(): boolean {
		if (this.#close?.kind === "final") return true;
		const at = this.#standing();
		return at !== undefined && this.#recover?.shownPast?.(at, this.#index()) === undefined;
	}

	// End the group at an earlier copy's close that stands, instead of as the copy read since gave
	// out. Returns whether it did.
	#closes(): boolean {
		if (!this.#stands()) return false;
		if (this.#close?.kind !== "final") this.#endClosed();
		return true;
	}

	// End the group for good where a copy closed it, or where this read stops `short` of the frames
	// its copy still holds.
	#endClosed(short = false): void {
		this.#close = { kind: "final" };
		const left = this.#state;
		if (short || left.closed.peek() !== null || left.total.peek() < this.#index()) {
			// The copy read since did not end there.
			this.#state = this.#after();
			this.#state.closed.set(null);
			if (left.closed.peek() === undefined) left.closed.set(null);
		}
		this.#abandon();
		this.#refresh();
	}

	// Overrule the close the group would end at if a copy this reader has yet to move to shows it
	// runs past it, so ending there would pass a prefix off as whole. Kept, since that copy may not be.
	#overrule(): void {
		const at = this.#closedAt();
		const shown = at === undefined ? undefined : this.#recover?.shownPast?.(at, this.#index());
		if (shown !== undefined) this.#close = { kind: "outrun", shown };
	}

	// What the copy being left showed of the group outlives it.
	#outlive(): void {
		if (this.#close?.kind !== "pending") return;
		const shown = this.#state.shownPast(this.#close.at, this.#index());
		if (shown !== undefined) this.#close = { kind: "outrun", shown };
	}

	// The state of this read past every frame it took, for a copy that holds no more.
	#after(): GroupState {
		const state = this.#state;
		const next = new GroupState(this.start);
		next.index = next.offset = this.#index();
		next.total.set(next.index);
		next.compressed = state.compressed;
		next.track = state.track;
		next.timestamp = state.timestamp;
		next.latest = state.latest;
		next.timedLast = state.timedLast;
		next.created = state.created;
		this.#created ??= state.created;
		return next;
	}

	// Judge a short close final. One below a frame an earlier copy delivered or showed is no end of
	// this read, since no route said the group ends there, so it fails the reader instead: with
	// the error a recovery that found nothing `failed` with, Old once its budget gave up, or
	// NotFound.
	#end(expired = false, failed?: unknown): void {
		if (this.#closedAt() !== undefined) {
			this.#endClosed();
			return;
		}
		this.#fail(
			failed ??
				new StreamError(expired ? StreamCode.Old : StreamCode.NotFound, {
					message: `group ${this.start} closed short at frame ${this.#state.total.peek()}`,
				}),
		);
		this.#refresh();
	}

	// Read on past a short close (see `#continues`) from the route that replaced the copy, within
	// the reader's budget, which ends the group there as it would a stall. Returns whether to look
	// again. Unless it may `decide`, a close no route took over yet is left for the next read to
	// judge, as a wait for readability is no read.
	async #readOn(decide: boolean, finishing = false): Promise<boolean> {
		if (
			!this.#continues(false, finishing) ||
			(!decide && !this.#recover?.wants({ kind: "closed" })) ||
			!this.#continues(true, finishing)
		)
			return false;
		this.#overrule();
		if (this.#expiry?.expired()) {
			if (!finishing || decide) this.#end(true);
			return false;
		}
		return this.#resume({ kind: "closed" }, finishing ? "finish" : "collect");
	}

	static {
		makeConsumer = (state, observer) => new Consumer(state, observer);
		hooks.releaseGroupReader = (group, abort) => group.#release(abort);
		hooks.groupDone = (group) => group.#done();
		hooks.groupFinished = (group) => group.#state.closed;
		hooks.groupEndedShort = (group) => group.#close?.kind === "final";
		hooks.finishGroupRead = async (group) => {
			await group.#readFrame(0, false, "finish");
		};
		hooks.groupClosed = (group) => {
			group.#quiet ??= group.#makeClosed(false);
			return group.#quiet;
		};
		hooks.groupReleased = (group) => {
			if (group.#released) return Promise.resolve();
			group.#releasing ??= Promise.withResolvers<void>();
			return group.#releasing.promise;
		};
		hooks.readsMirrored = (group) => group.#state === group.#mirrored;
		hooks.groupReads = (group, reads) => group.#mirrored.reads?.(reads);
		hooks.groupTimestamp = (group) =>
			(group.#observer ?? group.#state).unverified || group.#state.offset !== 0
				? undefined
				: group.#state.firstTimestamp;
		// Frame timestamps never decrease. A tail bounds earlier groups without placing frame zero.
		hooks.groupMinimum = (group) =>
			(group.#observer ?? group.#state).unverified ? undefined : group.#state.firstTimestamp;
		hooks.groupLatest = (group) =>
			(group.#observer ?? group.#state).unverified ? undefined : group.#state.latestTimestamp;
		hooks.unverifyGroup = (group) => {
			(group.#observer ?? group.#state).unverified = true;
		};
		hooks.groupArrived = (group) => (group.#observer ?? group.#state).created;
		hooks.skipGroupFrames = (group) => {
			while (!group.#verdict.peek() && group.#readBufferedFrame(false, "stream")) {}
		};
		hooks.groupIndex = (group) => group.#index();
		hooks.groupTimedId = (group, index, timescale) => timedId(group.#state, timescale, index);
		hooks.readerTimedFrame = (group, id, timescale) => timedFrame(group.#state, id, timescale);
		hooks.readerChanged = (group) => group.#changed("header");
		hooks.groupSettledFrames = (group) =>
			group.#state.closed.peek() === null ? group.#state.total.peek() : undefined;
		hooks.groupFirstFrame = (group) => group.#state.offset;
		hooks.groupStarted = (group) =>
			group.#state.frameCount > group.#state.offset || group.#state.closed.peek() !== undefined;
		hooks.groupFate = (group) => {
			const fate = group.#state.closed;
			return () => {
				const closed = fate.peek();
				return closed instanceof Error ? closed : undefined;
			};
		};
		hooks.arriveGroup = (group, at) => {
			group.#state.created = at;
		};
		hooks.expireGroup = (group, expiry) => {
			group.#expiry = expiry;
		};
		hooks.groupExpiry = (group) => group.#expiry;
		hooks.groupFilled = (group) => group.#state.filled;
		hooks.groupFailed = (group) => group.#failed();
		hooks.groupShed = (group) => group.#state.shed;
		hooks.capGroup = (group, end) => {
			group.#cap = end;
			group.#reach();
		};
		hooks.recoverGroup = (group, recover) => {
			group.#recover = recover;
			// A front serving another front attaches its recovery after the inner one handed the
			// group out, whose reads may have latched a failure this recovery continues past.
			if (group.#verdict.peek() === undefined) {
				if (group.#closed?.latched() instanceof Error) group.#closed = undefined;
				if (group.#quiet?.latched() instanceof Error) group.#quiet = undefined;
			}
		};
		hooks.readGroupFrame = (group, compressed, from = 0, header = false) =>
			group.#readFrame(from, compressed, header ? "header" : "stream");
		hooks.evictGroup = (group, lost, copy) => group.#evict(lost, copy);
		hooks.cutGroup = (group, copy) => {
			if (group.#index() < hooks.groupHeld(copy)) group.#evict(evicted(), copy, true);
		};
		hooks.refreshGroup = (group) => group.#state.charge?.touch();
		hooks.flyGroup = (group, flights) => {
			group.#flights = flights;
			group.#refresh();
		};
	}

	// Evaluate the drift budget for a read that has nothing buffered and is about to
	// wait. A group with frames in hand is always drained: the budget bounds a group
	// that has stalled while the live edge moved on, not a reader slower than the wire.
	// Returns true if a verdict was just reached, so the caller re-checks.
	//
	// A reader that took every frame still fails with Old: the producer never finished
	// the group, so a clean end would pass the prefix off as the whole group. Unless a copy
	// closed it there and none showed more since.
	#expire(): boolean {
		if (this.#state.closed.peek() instanceof Error) return false;
		return this.#lapse();
	}

	// End this reader once its budget gave up on the group: where a copy closed it, if that stands,
	// else as `#stale`. Returns true if it did.
	#lapse(): boolean {
		if (this.#verdict.peek() || !this.#expiry?.expired()) return false;
		return this.#closes() || this.#stale();
	}

	// Fail this reader `Old` once its budget gave up on the group. Returns true if it just did.
	#stale(expiry = this.#expiry): boolean {
		if (this.#verdict.peek()) return false;
		if (!expiry?.expired()) return false;

		this.#staleUnder = expiry.budget?.();
		this.#fail(
			new StreamError(StreamCode.Old, {
				message: "group exceeded the subscription max delay budget",
			}),
		);
		return true;
	}

	// Whether it read every frame below its cap, so nothing past it is read. Headers a finished
	// metadata read kept back still count as unread.
	#capped(): boolean {
		return this.#cap !== undefined && (this.#headers?.first?.index ?? this.#index()) >= this.#cap;
	}

	// Let go of the group once every frame below the cap arrived, as if it finished there: what
	// follows is not this reader's, so its failure, or an end it never declares, changes nothing.
	#reach(): void {
		if (!this.#capped() || this.#verdict.peek() || this.#released) return;
		// The last frame is still arriving on this copy, or on the one that continues it.
		const streamed = this.#streamed;
		if (streamed && streamed.done.peek() !== null) {
			streamed.done.changed(() => this.#reach());
			return;
		}
		this.#endClosed(this.#bufferedFrames().length > 0);
	}

	// Fail this reader with `error`, unless it already failed: the first verdict stands.
	#fail(error: unknown): Error {
		if (this.#verdict.peek() === undefined)
			this.#verdict.set(error instanceof Error ? error : new Error(String(error)));
		return this.#verdict.peek() as Error;
	}

	// The cache reclaims `copy`, which this reader was handed out of, failing what it has left to
	// read with `lost`. A `cut` only sheds a copy that stays cached, so a reader not handed out yet,
	// whose flights come with that, is left shed to board one then.
	#evict(lost: Error, copy: Producer, cut = false): boolean {
		// A group read on from another copy is that copy's to reclaim, unless it rode back onto this one.
		if (this.#state !== this.#mirrored && (this.#copy !== copy || this.#aboard)) return false;
		const frames = this.#bufferedFrames();
		const state = this.#state;
		const closed = state.closed.peek();
		// A reader still owed frames reads them from a flight instead, as from a shed front, while a
		// handler can serve one: the group is open, which the eviction itself just aborted, or
		// finished with frames unread. One its publisher failed stays failed.
		const owed = closed === undefined || closed === lost || (closed === null && frames.length > 0);
		// The budget giving up first is the more specific reason, so no flight is asked for it.
		if (owed && this.#lapse() && !this.#verdict.peek()) return true;
		const flies = this.#flights ? this.#flights.flies() : cut;
		if (owed && flies && !this.#released && !this.#verdict.peek()) {
			state.cacheBytes = 0;
			state.flate = undefined;
			state.frames.set(new Queue());
			if (closed === null) {
				// A finished copy's clean close stands, so read on from a shed one past the frames read.
				this.#outlive();
				const next = this.#after();
				next.end = state.end;
				next.shed = true;
				next.closed.set(evicted());
				this.#state = next;
			} else {
				state.shed = true;
				if (closed === undefined) state.closed.set(evicted());
			}
			this.#refresh();
			return false;
		}
		if (frames.length > 0) {
			// Unread content is going away either way. If the budget had already given up
			// on this group that is the more specific reason, so ask it first; otherwise
			// the cache reclaimed it before the reader got to it.
			this.#expire();
			this.#fail(lost);
		}
		if (frames.length > 0) {
			this.#state.index += frames.length;
		}
		this.#state.cacheBytes = 0;
		this.#state.flate = undefined;
		this.#state.frames.set(new Queue());
		// A failed copy holds nothing more to reclaim, and its recovery may still continue the group.
		const failed = this.#state.closed.peek();
		return !(failed instanceof Error && this.#recovers(failed));
	}

	// The next change a parked read waits for.
	#changed(mode?: ReadMode): GetPromise<unknown> {
		const changed: Getter<unknown>[] = [this.#state.frames, this.#state.closed];
		if (mode === "header" && this.#state.flate) changed.push(this.#state.open);
		if (mode === "finish") changed.push(this.#wake);
		changed.push(...staleWaits(this.#expiry));
		if (this.#recover) changed.push(this.#recover.changed);
		return Signal.race(...changed);
	}

	// Continue from the serving route's copy once the one being read looks past itself for
	// `cause`. Returns whether the read should look again; throws the error that ends the group
	// once nothing can continue it, except past a short close, which then ends where it closed.
	async #resume(cause: RecoverCause, mode: ReadMode = "collect"): Promise<boolean> {
		const recover = this.#recover;
		if (!recover?.wants(cause)) return false;
		this.#overrule();
		// A stall's attempt learns nothing of a failure or close since: ask again with it.
		if (cause.kind !== "stalled" && this.#attempt && this.#attempt.cause !== cause.kind) this.#abandon();
		let attempt = this.#attempt;
		if (!attempt) {
			const abort = new AbortController();
			const started: Attempt = { cause: cause.kind, abort, result: Promise.resolve() };
			started.result = recover.replace(this.#index(), cause, abort.signal).then(
				(replacement) => {
					// Abandoned while it was out: nobody reads it.
					if (abort.signal.aborted) replacement.discard();
					else started.outcome = { kind: "settled", replacement };
				},
				(err: unknown) => {
					if (abort.signal.aborted) return;
					started.outcome = { kind: "settled" };
					this.#overrule();
					if (cause.kind !== "closed") {
						if (!this.#closes()) this.#fail(err);
					} else if (mode === "finish" && this.#hasHeaders()) started.outcome = { kind: "short" };
					else this.#end(false, err);
				},
			);
			attempt = started;
			this.#attempt = attempt;
		}
		// A failed copy never delivers again. A stalled one may first, and a short close waits on the
		// reader's budget too.
		if (cause.kind === "failed") await attempt.result;
		else await race([attempt.result, this.#changed(mode)]);
		// The copy being read moved first: look again, keeping the attempt out.
		const outcome = attempt.outcome;
		if (!outcome) return true;
		if (this.#attempt === attempt) this.#attempt = undefined;
		// A refusal answers completion now, but the header reader may reach a newer route.
		if (outcome.kind === "short") return mode !== "finish";
		// Taken once: a concurrent read awaiting the same attempt looks again instead.
		const replacement = outcome.replacement;
		outcome.replacement = undefined;
		if (!replacement) return true;
		if (
			cause.kind === "stalled" &&
			((mode !== "finish" && this.#bufferedFrames().length > 0) ||
				(mode === "header" && this.#pendingHeader()) ||
				this.#state.closed.peek() !== undefined)
		) {
			// The copy being read delivered or ended meanwhile; keep reading it.
			replacement.discard();
			return true;
		}
		this.#adopt(replacement.group, mode, replacement);
		return true;
	}

	// The next frame this consumer reads: past what it read, and what a copy it adopted repeats.
	#index(): number {
		return Math.max(this.#state.index, this.#skip);
	}

	// Give up a replacement still being asked for, or one nobody adopted: the group ended without it.
	#abandon(): void {
		const attempt = this.#attempt;
		if (!attempt) return;
		this.#attempt = undefined;
		attempt.abort.abort();
		if (attempt.outcome?.kind === "settled") attempt.outcome.replacement?.discard();
	}

	// Read the rest of the group from `replacement`, from the frame this one reached.
	#adopt(reader: Consumer, mode: ReadMode, route?: Replacement): void {
		const next = reader.#state;
		let index = this.#index();
		if (next.index > index) {
			if (route) route.discard();
			else reader.close();
			this.#fail(new Error(`group ${this.start} cannot resume at frame ${index}`));
			return;
		}
		this.#outlive();
		const at = this.#closedAt();
		if (at !== undefined) this.#close = { kind: "pending", at };
		if (mode === "finish") {
			// Keep only the plain headers. The replacement repeats the prefix, so skip it.
			const keep = ({ timestamp, size }: FrameInfo) => {
				this.#headers ??= new Queue();
				this.#headers.push({
					index: index++,
					frame: { timestamp, payload: EMPTY },
					inflated: size,
				});
			};
			for (const frame of this.#bufferedFrames()) {
				const size =
					frame instanceof Chunked || frame instanceof Header
						? frame.size
						: (stored(frame)?.inflated ?? frame.payload.byteLength);
				keep({ timestamp: frame.timestamp, size });
			}
			const pending = this.#state.pendingHeader;
			if (pending?.index === index) keep(pending.info);
		}
		route?.adopt();
		// The copy left behind stops teeing into the state this consumer read.
		if (this.#state.closed.peek() === undefined) this.#state.closed.set(null);
		this.#created ??= this.#state.created;
		next.raw = this.#state.raw;
		this.#state = next;
		this.#copy = reader.#copy;
		this.#aboard = reader.#aboard;
		this.#boardedAt = reader.#boardedAt;
		this.#flights = reader.#flights ?? this.#flights;
		this.#grounded = false;
		this.#expiry = route?.expiry ?? reader.#expiry;
		this.#skip = index;
		this.#refresh();
		this.#expired?.refresh();
	}

	// The unread frames. Every look at the buffer goes through here, so readiness, reads and
	// `done` agree on what is left.
	#bufferedFrames(): Queue<Frame> {
		const frames = this.#state.frames.peek();
		// A resumed copy repeats the frames an earlier one already delivered.
		while (this.#state.index < this.#skip && frames.length > 0) {
			frames.shift();
			this.#state.index++;
		}
		return frames;
	}

	// Whether the next frame can be read whole without waiting.
	#ready(): boolean {
		const front = this.#bufferedFrames().first;
		if (!(front instanceof Chunked)) return front !== undefined;
		const done = front.done.peek();
		return done === null || (done instanceof Error && !this.#recovers(done));
	}

	#hasHeaders(): boolean {
		return !!this.#headers?.length || this.#bufferedFrames().length > 0 || this.#pendingHeader() !== undefined;
	}

	#pendingHeader() {
		const pending = this.#state.pendingHeader;
		return pending?.index === this.#index() ? pending : undefined;
	}

	// Take the next frame whole, or as chunks when it is a chunked frame `streaming` reads, or
	// one still being written that a `collect` read gathers itself. A `header` read takes a chunked
	// frame without its payload, so no payload is in flight for a failure to tear. A plain whole
	// read leaves an incomplete frame buffered.
	#readBufferedFrame(
		compressed = false,
		take: "whole" | "collect" | "stream" | "header" = "whole",
	): ReadGroupFrame | undefined {
		if (this.#capped()) return undefined;
		if (take === "header" && this.#headers?.length) {
			const header = this.#headers.shift();
			this.#reach();
			return header;
		}
		if (this.#aboard) this.#handOver();
		this.#state.raw = compressed;
		const frames = this.#bufferedFrames();
		const front = frames.first;
		if (!front) {
			// A shed nothing can fly stands at once, even for a read that never waits.
			if (this.#state.shed && !this.#flying && this.#boards() && !this.#flights?.flies()) this.#ground();
			const pending = take === "header" ? this.#pendingHeader() : undefined;
			if (!pending) return undefined;
			this.#state.index = this.#delivered = pending.index + 1;
			this.#refresh();
			this.#state.charge?.touch();
			this.#reach();
			const { timestamp, size } = pending.info;
			return { index: pending.index, frame: { timestamp, payload: EMPTY }, inflated: size };
		}
		if (front instanceof Chunked) {
			if (take === "stream" || take === "header" || (take === "collect" && front.done.peek() !== null)) {
				frames.shift();
				const index = this.#state.index++;
				this.#delivered = index + 1;
				if (take !== "header") this.#streamed = front;
				this.#refresh();
				// Still streaming to the reader, so only the frames before it are taken.
				this.#state.charge?.took(index);
				const resume =
					take !== "header" &&
					(take === "collect" || this.#recover || this.#flights) &&
					front.done.peek() !== null
						? (frame: Chunked, offset: number, closed?: Promise<void>) =>
								this.#waitFrame({
									index,
									compressed,
									frame,
									offset,
									closed,
									joining: take === "collect",
								})
						: undefined;
				this.#reach();
				return { index, frame: front, chunks: makeFrameConsumer(index, front, resume) };
			}
			if (!this.#ready()) return undefined;
		}
		const buffered = frames.shift() as Frame;

		const slice = compressed ? stored(buffered) : undefined;
		let frame: Frame;
		try {
			frame = {
				payload: slice?.payload ?? buffered.payload,
				timestamp: buffered.timestamp,
				created: buffered.created,
			};
		} catch (error) {
			const verdict = this.#fail(error);
			this.#refresh();
			throw verdict;
		}
		if (frames.length === 0 && this.#state.closed.peek() !== undefined) this.#state.flate = undefined;
		const index = this.#state.index++;
		this.#delivered = index + 1;
		this.#refresh();
		this.#state.charge?.took(index + 1);
		this.#reach();
		return { index, frame, inflated: buffered instanceof Header ? buffered.size : slice?.inflated };
	}

	/** True once no further frames can be read: this handle or the group has closed, and every buffered frame is read. */
	get done(): boolean {
		return (
			this.#verdict.peek() !== undefined ||
			this.#capped() ||
			(this.#bufferedFrames().length === 0 && (this.#released || this.#settled()))
		);
	}

	// Whether the copy being read ended, for good: a failure recovery may continue is not an end,
	// nor a short close the read goes on past.
	#settled(): boolean {
		const closed = this.#state.closed.peek();
		if (closed === null) return !this.#continues(true);
		return closed !== undefined && !this.#recovers(closed);
	}

	/**
	 * How many frames the group has held, including any already read.
	 *
	 * It is also the next frame's index, so `frameCount - 1` names the newest
	 * frame written so far. A publisher snapshots it to resolve the track's live edge.
	 */
	get frameCount(): number {
		return this.#state.frameCount;
	}

	/**
	 * Reads the next already-buffered frame without blocking.
	 * Treat the returned frame bytes as read-only; they are shared with other consumers.
	 *
	 * Returns `undefined` when nothing is buffered right now. That is not by itself
	 * end-of-group: check {@link done} to tell "no frame buffered yet" from "finished".
	 */
	tryReadFrame(): Frame | undefined {
		if (this.#verdict.peek()) return undefined;
		return this.#readBufferedFrame()?.frame;
	}

	/** Like {@link tryReadFrame} but also reports the frame's index within the group. */
	tryReadFrameIndex():
		| ({
				/** The frame's position within the group, from 0. */
				index: number;
		  } & Frame)
		| undefined {
		if (this.#verdict.peek()) return undefined;
		const read = this.#readBufferedFrame();
		if (!read) return undefined;
		return { index: read.index, ...read.frame };
	}

	/** Resolves once {@link readFrame} would not block. */
	async readable(): Promise<void> {
		const read = { boarded: false };
		for (;;) {
			if (this.#verdict.peek()) {
				this.#abandon();
				return;
			}
			if (this.#capped()) return;
			if (this.#aboard) this.#handOver();
			if (this.#ready()) return;
			const closed = this.#state.closed.peek();
			if (closed instanceof Error && this.#state.shed && (await this.#board(read))) continue;
			const refused = closed instanceof Error ? this.#refused(closed) : undefined;
			if (refused) {
				this.#refuse(refused);
				continue;
			}
			if (closed instanceof Error && (await this.#resume({ kind: "failed", error: closed }))) continue;
			if (closed === null && (await this.#readOn(false))) continue;
			if (closed !== undefined) {
				this.#abandon();
				this.#refresh();
				return;
			}
			if (this.#released || this.#expire()) return;
			if (this.#recover?.wants({ kind: "stalled" })) {
				await this.#resume({ kind: "stalled" });
				continue;
			}
			await this.#changed();
		}
	}

	/**
	 * Reads the next frame from the group.
	 * Treat the returned frame bytes as read-only; they are shared with other consumers.
	 */
	async readFrame(): Promise<Frame | undefined> {
		return (await this.#readFrame(0))?.frame;
	}

	/**
	 * Reads the next frame along with its index within the group.
	 * Treat the returned frame bytes as read-only; they are shared with other consumers.
	 */
	async readFrameIndex(options?: ReadOptions): Promise<
		| ({
				/** The frame's position within the group, from 0. */
				index: number;
		  } & Frame)
		| undefined
	> {
		const read = await this.#readFrame(options?.from ?? 0);
		if (!read) return undefined;
		return { index: read.index, ...read.frame };
	}

	/**
	 * Reads the next frame as it arrives, as Rust's `next_frame`: resolves once its header is
	 * buffered, without waiting for its payload. Use it for a frame too large to hold whole.
	 */
	async nextFrame(): Promise<FrameConsumer | undefined> {
		const read = await this.#readFrame(0, false, "stream");
		if (!read) return undefined;
		return read.chunks ?? makeFrameConsumer(read.index, read.frame);
	}

	async #readFrame(from: number, compressed = false, mode?: ReadMode): Promise<ReadGroupFrame | undefined> {
		// Completion leaves the header reader's end to it.
		if (mode === "finish") return this.#nextFrame(from, compressed, mode);
		this.#reading++;
		try {
			return await this.#nextFrame(from, compressed, mode);
		} finally {
			this.#reading--;
		}
	}

	async #nextFrame(
		from: number,
		compressed: boolean,
		mode: ReadMode = "collect",
	): Promise<ReadGroupFrame | undefined> {
		const boarding = { boarded: false };
		for (;;) {
			const verdict = this.#verdict.peek();
			if (verdict) {
				this.#abandon();
				throw verdict;
			}
			if (this.#capped()) return undefined;

			// A whole read streams a frame still being written into its own buffer, rather
			// than waiting for it whole while the group sheds its head.
			const delivered = this.#delivered;
			// Completion follows the same recovery path, but resumes at the first unread header.
			const read = mode === "finish" ? undefined : this.#readBufferedFrame(compressed, mode);
			if (read) {
				if (read.index < from) {
					if (read.chunks) this.#streamed = undefined;
					this.#delivered = delivered;
					continue;
				}
				if (mode === "header" && !this.#hasHeaders()) this.#wake.update((wake) => wake + 1);
				if (read.chunks && mode === "collect") return this.#join(read.index, read.chunks);
				return read;
			}

			// Completion can follow a replacement while the header reader still has work.
			// Only a drained reader can give up on a stall or make a short close final.
			const buffered = mode === "finish" && this.#hasHeaders();
			const closed = this.#state.closed.peek();
			if (closed instanceof Error) {
				if (this.#state.shed && (await this.#board(boarding, from))) {
					// Closed while it waited on a flight: it ends there, as a reader closed mid-wait does.
					if (this.#released && this.#state.shed) return undefined;
					continue;
				}
				const refused = this.#refused(closed);
				if (refused) {
					this.#refuse(refused);
					continue;
				}
				if (await this.#resume({ kind: "failed", error: closed }, mode)) continue;
				if (this.#closes()) continue;
				this.#abandon();
				throw closed;
			}
			if (closed !== undefined) {
				// Closed short after a newer route took over, which may hold more. A close that
				// failed the reader throws above.
				if ((await this.#readOn(!buffered, mode === "finish")) || this.#verdict.peek()) continue;
				// The copy finished the group: a replacement asked for meanwhile is moot.
				this.#abandon();
				this.#refresh();
				return;
			}

			// The drift budget bounds a stall only once the reader runs out of headers or frames.
			if (!buffered && this.#expire()) continue;
			// A stall while a newer route serves looks there too.
			if (this.#recover?.wants({ kind: "stalled" })) {
				await this.#resume({ kind: "stalled" }, mode);
				continue;
			}
			await this.#changed(mode);
		}
	}

	// A frame has its own cursor. Acquire the replacement through a separate reader so a
	// concurrent nextFrame cannot consume the replay or rewind the group.
	async #waitFrame({
		index,
		compressed,
		frame,
		offset,
		closed,
		joining,
	}: {
		index: number;
		compressed: boolean;
		frame: Chunked;
		offset: number;
		closed?: Promise<void>;
		joining: boolean;
	}): Promise<Frame | undefined> {
		const failed = frame.done.peek();
		const lost = offset < frame.base || (failed instanceof Error && this.#state.shed);

		const cause: RecoverCause =
			failed instanceof Error && !lost ? { kind: "failed", error: failed } : { kind: "stalled" };
		const recover = this.#recover;
		const resume: FrameResume =
			!(lost && recover?.servesCopy?.()) && recover?.wants(cause)
				? { kind: "route", recover, cause }
				: lost && this.#flights?.flies() && !this.#released
					? { kind: "flight", flights: this.#flights }
					: { kind: "arriving" };
		const verdict = this.#verdict.peek();
		if (verdict) throw verdict;
		if (this.#released && joining) {
			const end = this.#state.closed.peek();
			if (end instanceof Error) throw end;
			return undefined;
		}
		if (resume.kind === "arriving" && (failed || lost)) throw failed ?? evicted();
		if (this.#stale()) throw this.#verdict.peek();
		const waits: Getter<unknown>[] = [
			frame.written,
			frame.done,
			this.#wake,
			this.#verdict,
			...staleWaits(this.#expiry),
		];
		if (recover) waits.push(recover.changed);
		const previous = this.#frameAttempt;
		if (
			previous &&
			(previous.frame !== frame || previous.revision !== recover?.changed.peek() || resume.kind === "arriving")
		)
			previous.stop();
		if (resume.kind === "arriving") {
			const changed = Signal.race(...waits);
			if (closed && (await race([changed, closed])) === undefined) return undefined;
			if (!closed) await changed;
			return frame;
		}
		const attempt = this.#frameAttempt ?? this.#replaceFrame(frame, index, compressed, resume);
		const written = frame.written.peek();
		const speculative = !lost && !failed;
		let keep = false;
		try {
			for (;;) {
				const result = attempt.ready.peek();
				// A refusal from a prospective route says nothing about a still-live copy.
				// Remember it until the route changes, so each chunk doesn't spend a fetch.
				if (
					result instanceof Error &&
					(!speculative || (result instanceof StreamError && result.code === StreamCode.Old))
				)
					throw result;
				if (result && !(result instanceof Error)) {
					const next = result.frame;
					// Only plain frames stream, so a stored slice cannot supply the suffix.
					if (result.index !== index || payloadBytes(next) !== frame.size || result.inflated !== undefined)
						throw new ProtocolViolation("replacement changed the frame size or inflated length");
					if (
						resume.kind === "flight" &&
						next instanceof Chunked &&
						(next.base > offset || next.done.peek() instanceof Error)
					)
						throw evicted();
					if (this.#streamed !== frame || this.#index() !== index + 1) {
						// A concurrent group read already moved on. Keep the payload's own lease until commit.
						if (next instanceof Chunked && next.done.peek() === undefined) {
							keep = true;
							this.#frameAttempt = undefined;
							next.done.changed(() => attempt.stop());
						}
						return next;
					}
					this.#streamed = next instanceof Chunked ? next : undefined;
					this.#abandon();
					this.#adopt(attempt.candidate as Consumer, "stream", attempt.route);
					attempt.stop(true);
					keep = true;
					this.#reach();
					return next;
				}
				// A refused replay no longer has a header reader watching its delay budget.
				const expiry = result && attempt.route?.expiry;
				if (this.#stale() || (expiry && this.#stale(expiry))) throw this.#verdict.peek();
				const changed = Signal.race(...waits, ...staleWaits(expiry || undefined));
				const pending = result ? [changed] : [attempt.ready, changed];
				if (closed && (await race([...pending, closed])) === undefined) return undefined;
				if (!closed) await race(pending);
				if (
					this.#released ||
					this.#verdict.peek() ||
					frame.done.peek() !== failed ||
					this.#frameAttempt !== attempt
				)
					return frame;
				if (attempt.route?.superseded?.() || attempt.revision !== recover?.changed.peek()) return frame;
				if (frame.written.peek() !== written) {
					keep = true;
					return frame;
				}
			}
		} catch (error) {
			throw this.#fail(error);
		} finally {
			if (!keep) attempt.stop();
		}
	}

	#replaceFrame(
		frame: Chunked,
		index: number,
		compressed: boolean,
		resume: Exclude<FrameResume, { kind: "arriving" }>,
	): FrameAttempt {
		const abort = new AbortController();
		const attempt: FrameAttempt = {
			frame,
			revision: this.#recover?.changed.peek(),
			ready: new Once(),
			stop: (adopted = false) => {
				if (abort.signal.aborted) return;
				unwatch();
				if (this.#frameAttempt === attempt) this.#frameAttempt = undefined;
				if (adopted) return;
				abort.abort();
				if (attempt.route) attempt.route.discard();
				else attempt.candidate?.close();
			},
		};
		this.#frameAttempt = attempt;
		const unwatch = frame.done.changed(() => attempt.stop());
		const replace = async () => {
			if (resume.kind === "flight") {
				const state = new GroupState(this.start);
				state.index = state.offset = index;
				state.total.set(index);
				state.shed = true;
				state.closed.set(evicted());
				const candidate = new Consumer(state);
				candidate.#flights = resume.flights;
				candidate.#expiry = this.#expiry;
				attempt.candidate = candidate;
			} else {
				const route = await resume.recover.replace(index, resume.cause, abort.signal);
				if (abort.signal.aborted) {
					route.discard();
					return;
				}
				attempt.route = route;
				attempt.candidate = route.group;
				route.group.#expiry = route.expiry;
			}
			const read = await attempt.candidate.#readFrame(index, compressed, "stream");
			if (!read)
				throw new StreamError(StreamCode.NotFound, {
					message: "replacement ended before the interrupted frame",
				});
			return read;
		};
		void replace().then(
			(read) => {
				if (read) attempt.ready.set(read);
			},
			(err) => attempt.ready.set(err instanceof Error ? err : new Error(String(err))),
		);
		return attempt;
	}

	async #join(index: number, chunks: FrameConsumer): Promise<ReadGroupFrame | undefined> {
		try {
			const payload = await chunks.readAll();
			if (payload.length !== chunks.size) return undefined;
			return { index, frame: { payload, timestamp: chunks.timestamp, created: chunks.created } };
		} catch (error) {
			const verdict = this.#fail(error);
			this.#refresh();
			throw verdict;
		}
	}

	/**
	 * Release this handle, like dropping a Rust consumer. Never changes the group for other
	 * readers or the producer. It drains what it buffered and then ends. Idempotent.
	 */
	close(): void {
		this.#release(undefined);
	}

	// Release this reader, failing it with `abort` if given. Every reader owns its mirrored
	// state, so closing that state drops its demand without touching the producer.
	#release(abort: Error | undefined): void {
		// A timeline owns no reader and must never close the source.
		if (this.#observer) return;
		// A copy failure recovery was continuing past ends with the abort instead.
		if (abort && this.#recover && this.#state.closed.peek() instanceof Error) {
			this.#fail(abort);
		}
		this.#abandon();
		this.#frameAttempt?.stop();
		const flying = this.#flying;
		this.#flying = undefined;
		flying?.leave();
		this.#wake.update((wake) => wake + 1);
		this.#rejudge?.();
		this.#rejudge = undefined;
		this.#recover?.close?.();
		this.#recover = undefined;
		// Closing is terminal for this reader, even with frames still unread.
		this.#released = true;
		this.#releasing?.resolve();
		if (this.#state.closed.peek() === undefined) this.#state.closed.set(abort ?? null);
		this.#refresh();
	}
}

/** The same frame size limit as the Rust publisher. @internal */
export function checkHeaderSize(size: number): void {
	if (!Number.isSafeInteger(size) || size < 0 || size > MAX_FRAME_BYTES) throw new RangeError("invalid frame size");
}
