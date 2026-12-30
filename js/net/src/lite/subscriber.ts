import { Duration, yieldNow } from "@moq/clock";
import { type Dispose, Effect, type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import * as announce from "../announced.ts";
import type { Grant } from "../auth.ts";
import type { AuthSession } from "../auth_session.ts";
import { changes, members } from "../auth_tally.ts";
import * as broadcast from "../broadcast.ts";
import { Edges } from "../cache.ts";
import type { Goaway as Received } from "../connection/goaway.ts";
import { draining, type Liveness } from "../connection/liveness.ts";
import type { Probe as ProbeStats } from "../connection/stats.ts";
import type { WebTransportLike } from "../connection/transport.ts";
import { BroadcastCache } from "../consume.ts";
import type * as datagram from "../datagram.ts";
import * as DatagramStream from "../datagram_stream.ts";
import { samePlaced } from "../demand.ts";
import {
	closeError,
	error,
	fromTransport,
	NotFound,
	ProtocolViolation,
	reason,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	sessionCause,
	unauthorized,
} from "../error.ts";
import { isFlight } from "../fill.ts";
import * as netGroup from "../group.ts";
import { Cost, type Hop, MAX_HOPS, routesEqual, UNKNOWN_HOP, type WireRoute, withDraining } from "../hop.ts";
import * as Identity from "../identity.ts";
import {
	type Arriving,
	hiddenBelow,
	hooks,
	type Latest,
	LegacyDrop,
	mergeRuns,
	NO_MAX_DELAY,
	type Oldest,
	type Run,
	runGaps,
	staleHole,
} from "../internal.ts";
import { GRACE, MAX_RUNS } from "../ledger.ts";
import type { Kind, Lister } from "../listing.ts";
import * as Mint from "../mint.ts";
import * as Path from "../path.ts";
import { sendOrder } from "../priority.ts";
import { Proofs, type Share } from "../proofs.ts";
import { type OpenOptions, type Reader, Stream, Writer } from "../stream.ts";
import { Tail } from "../tail.ts";
import * as Time from "../time.ts";
import type * as track from "../track.ts";
import { raceAborted, untilAborted } from "../util/abort.ts";
import { closeUnwanted } from "../util/announce.ts";
import { toNumber } from "../util/bigint.ts";
import { Count } from "../util/count.ts";
import { Deadline } from "../util/deadline.ts";
import { isAbandoned, unwanted } from "../util/demand.ts";
import { max, min, RESERVED, UNBOUNDED } from "../util/key.ts";
import { LIMITS, type Limits, SlotMap, Slots } from "../util/limits.ts";
import { Sorted } from "../util/sorted.ts";
import { Budget } from "../util/yield.ts";
import {
	AT_KEYS,
	EMPTY,
	isLive,
	latestAt,
	type Policy,
	placedAsTimes,
	rangesPolicy,
	rangesStart,
	sameRanges,
	span,
	Window,
	widest,
	wireHeld,
	wireRanges,
	wireSpan,
} from "../window.ts";
import { type FetchOptions, overrideBroadcastWire, wireOf } from "../wire.ts";
import {
	type AnnounceBroadcast,
	AnnounceHistory,
	AnnounceInit,
	AnnounceOk,
	AnnounceRequest,
	decodeAnnounceBroadcastMaybe,
} from "./announce.ts";
import { AnnounceStream } from "./announce_stream.ts";
import { Datagram as DatagramMessage, Datagrams, DatagramsInfo, DatagramsUpdate } from "./datagram.ts";
import { closeViolation } from "./error.ts";
import {
	dropped,
	passing,
	RangeFills,
	type RecoveryHandle,
	type Refusal,
	type Refused,
	recoveryGaps,
	refuseRun,
	Stall,
	scoped,
	stale,
} from "./fills.ts";
import * as Fit from "./fit.ts";
import { type Group as GroupMessage, readFrames } from "./group.ts";
import { Probe } from "./probe.ts";
import { Routed } from "./routed.ts";
import { ProbeLevel, type Setup, trackResync } from "./setup.ts";
import { StreamId } from "./stream.ts";
import {
	decodeSubscribeResponse,
	decodeSubscribeResponseMaybe,
	EMPTY_RANGE,
	inclusiveGroupEnd,
	LiveRanges,
	type RangeKind,
	type Retune,
	requestedRange,
	Subscribe,
	type SubscribeResponse,
	type SubscribeStart,
	SubscribeUpdate,
	startBuffered,
	toWireRanges,
	verdictBuffered,
	type WireAnchor,
	type WireRange,
	withPolicy,
} from "./subscribe.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { decodeTracksEventMaybe, Tracks as TracksMessage } from "./tracks.ts";
import {
	fillsFromStart,
	hasAnnounceId,
	hasAnnounceOk,
	hasDatagrams,
	hasDatagramTracks,
	hasGroupEnd,
	hasIdentity,
	hasLengthFirst,
	hasMeta,
	hasOrder,
	hasProbeRtt,
	hasRanges,
	hasRefresh,
	hasRouteCost,
	hasRoutes,
	hasSetupStream,
	hasSkip,
	hasSynced,
	hasTrackStream,
	hasTracks,
	keepsSubscribeOpen,
	resolvesStart,
	updateSupported,
	Version,
	waitsForSubscriberFin,
	wireTimescale,
} from "./version.ts";

// A peer's buffered TRACKS events decode without reaching a task boundary, and a flood of adds
// and removals of one name never reaches the tracks cap: yield so it cannot starve the host.
const listingBudget = new Budget();
const datagramBudget = new Budget();
// The datagrams held for unanswered subscriptions at once, as many as a Rust pass holds: past it,
// one is dropped and counted rather than stalling the receive queue, which would hold up other
// tracks' datagrams behind their ends.
const HELD_DATAGRAMS = 32;

/** Our price and rank for a session's link. */
export interface Link {
	/** What crossing it costs, winning over the peer's SETUP price; unset takes the peer's. */
	cost?: Cost;
	/** Its rank, which every route through it carries at most. */
	priority: number;
}

// A subscription awaiting its TRACK_INFO, and the group streams that beat it.
interface Pending {
	entry: Promise<SubscribeEntry | FetchEntry | undefined>;
	// Group streams that waited on `entry`; none leaves before it settles.
	waiting: number;
	// Fails the subscription, settling `entry` with `undefined` at once.
	fail: (err: Error) => void;
}

// What a subscription has set up so far, so a revocation (or abandonment) can reach it at
// any stage.
interface SubscribeSetup {
	consumer?: broadcast.Consumer;
	consumedId?: number;
	legacyKey?: string;
	stream?: Stream;
	track?: Stream;
	producer?: track.Producer;
	// Ends a setup still running once it failed, nobody wants it, or the grant was revoked.
	cancel: AbortController;
	// Set once our grant stops covering the broadcast.
	revoked?: Error;
}

/**
 * What a consumed broadcast captured when it was opened: the identity it pins, and its own id.
 * Fetches are shared only within one consume, so a fresh consume for a replaced stream never
 * reads a fetch the old one opened.
 */
interface Consumed {
	readonly direct?: boolean;
	readonly identity?: Identity.Valid;
	readonly id?: number;
	readonly valid?: AbortSignal;
	// Aborted once another stream takes the path, which may answer a request without an identity
	// still unanswered. A withdrawal alone leaves the peer to answer it.
	readonly answering?: AbortSignal;
}

// What a request names to pin it: the serving identity, and on lite-07 its publisher node and the
// depth of the route's prefix.
interface Pin {
	readonly direct?: boolean;
	readonly identity?: Identity.Valid;
	readonly node?: bigint;
	readonly depth?: number;
}

interface DatagramEntry {
	producer: datagram.Producer;
	timescale?: Time.Timescale;
	// Set once the publisher ended the track, while the datagrams received with the end route:
	// a session close meanwhile finishes it rather than cutting it off.
	ended?: boolean;
}

/** The ranges a SUBSCRIBE asks for and the live joins placed among them; see `wireHeld`. */
interface Asked {
	ranges: readonly track.Range[];
	placed: ReadonlyMap<number, bigint>;
}

interface SubscribeEntry {
	// Lite-07: what the tails of the copy's subscriptions, its recoveries included, hold of the
	// session's budget. A recovery cut alone would leave its readers passing groups the route still
	// holds, so the copy ends as one.
	share?: Share;
	datagrams?: DatagramEntry;
	/** Release the stream demand held by readers of the legacy datagram track. */
	datagramDemand?: Dispose;
	legacyKey?: string;
	// The write side: incoming GROUP streams are routed here. The application reads
	// the matching track.Subscriber it got from broadcast.Consumer.subscribe.
	track: track.Producer;
	// Whether it fills the track's metadata copy, asking with a metadata subscription for each
	// frame's header alone.
	meta: boolean;
	compress: boolean;
	// Per-frame timestamp scale (0 = none), resolved before this entry is registered.
	timescale: number;
	// The track's timescale as its model declares it, which a time anchor counts in.
	scale?: Time.Timescale;
	// The group streams received, so the subscription can wait for the ones still owed
	// after the publisher ends it.
	tail: Tail;
	// Only open legacy group streams, bounded by stream credit and removed in runGroup's finally.
	writers?: Set<netGroup.Producer>;
	// An untyped drop can cross an update. Keep the narrowest finite max ever asked.
	dropBudget?: number;
	// The original lite-05+ feed may close while the copy still serves recoveries.
	feedEnded?: Once<"ended">;
	// The first group the SUBSCRIBE asked for, if any.
	requested?: bigint;
	// Pre-07: an update had the publisher place its join afresh, which its START predates.
	restated?: boolean;
	// Whether the current pre-lite-07 SUBSCRIBE span has a finite end.
	legacyBounded: boolean;
	// Whether a fresh pre-lite-07 SUBSCRIBE carries a live join, whose START names the edge.
	legacyLive: boolean;
	// The first group the publisher serves, once SUBSCRIBE_START says: null when it starts no
	// range. And the track's exclusive end, once SUBSCRIBE_END declares it.
	start?: bigint | null;
	end?: bigint;
	// The ranges on the wire by Range ID (lite-07), which each update edits.
	live: LiveRanges;
	// Where each live range's SUBSCRIBE_START says it starts on lite-07, by Range
	// ID, undefined for one with nothing to deliver.
	starts: Map<bigint, bigint | undefined>;
	// The newest of the demand's ranges a SUBSCRIBE_START answered, even one retired since.
	answered?: bigint;
	// The greatest intervening group known for each unanswered Time start, by Range ID.
	timeFloors?: Map<bigint, bigint>;
	// Bumped on each SUBSCRIBE_START, so a refresh held for a join's answer goes out once it lands.
	startsChanged: Signal<number>;
	// The first group the ranges last sent ask for, which a lite-07 declaration answers.
	floor?: bigint;
	// What `#declareFeed` last declared, so an unchanged one is not declared again.
	declared?: { start?: bigint | null; requested?: bigint; feed: readonly Run[]; unplaced: readonly Run[] };
	// Before lite-07, the exclusive group end the SUBSCRIBE and each SUBSCRIBE_UPDATE asked, undefined
	// once one followed the live edge or two ended apart: the cap a stale drop is recorded within, so
	// a reader capped alike settles on it. The wire does not say which update a drop crossed, so a cap
	// that ever varied settles no capped reader. A lite-07 publisher judges against every group it
	// holds, so its drops have none.
	staleCap: bigint | undefined;
	// The subscribe stream, from the setup that registered this entry to its end.
	stream: SubscribeStream;
	// How many SUBSCRIBE_UPDATEs went out, so a tail settling past SUBSCRIBE_END waits a fresh
	// grace for what one sent meanwhile asks for.
	sent: number;
	// The ranges the SUBSCRIBE asked for, as `wireRanges` gives them, and the group each live join
	// among them was placed at, by index (see `wireHeld`).
	asked: track.Range[];
	askedPlaced: ReadonlyMap<number, bigint>;
	// A recovery's own subscription. A time probe holds its group until it can place the reader
	// that wants it.
	filling?: "range" | "probe";
	// The budget in milliseconds that recovery asks under, infinite for none.
	fillBudget?: number;
	// Lite-07: the copy's fills of more than one group, which ask through this subscription.
	fills?: RangeFills;
	// The Range IDs of the fills' live ranges; with the probes', the rest are the demand's, which
	// alone say where the live feed starts.
	fillIds: Set<bigint>;
	// The Range IDs of the probes' live ranges: a range of its own from each time start the copy's
	// readers wait on, asking only where the publisher starts it, and one for each live join they
	// wait on that no unanswered range asks. Like a fill's, it says nothing of where the live feed is.
	probeIds: Set<bigint>;
	// The `hooks.dropsRevision` each live range an update added was asked at, by Range ID: the SUBSCRIBE's
	// go out before the copy holds anything. Mirrors the Rust `SubStream::asked`.
	askedAt: Map<bigint, number>;
	// The Range IDs whose SUBSCRIBE_START named a group the publisher skipped since they were asked, so it
	// places no time (see `withdraw`). Mirrors the Rust `SubStream::withdrawn`.
	withdrawn: Set<bigint>;
	doubts: Doubts;
	// The groups the fills' ranges ask for, as last sent: widened with the demand's ranges until
	// they fit, so a run may cover more than the fills ask.
	fillGroups: readonly Run[];
	// Bumped as what the fills ask changes, for the update loop.
	fillsChanged: Signal<number>;
	// Until the SUBSCRIBE's first response (lite-05+); see `Unanswered`.
	unanswered?: Unanswered;
	// Lite-07 reads belong to this subscription, even when several feed the same copy.
	// Once the publisher's half closes (null), no more verdicts can arrive.
	reading?: Set<GroupRead> | null;
	// Active subscription identity for D2 fetchGroup deduplication.
	broadcast?: Path.Valid;
	consumedId?: number;
}

// A standalone lite-07 fetch delivers directly into a group, without a track subscription.
interface FetchEntry extends Pick<SubscribeEntry, "compress" | "timescale" | "tail" | "stream"> {
	fillGroup: FetchTarget;
}

type GroupRead =
	{ key: bigint; stop: (cause: Error) => void } | { key: bigint; producer: netGroup.Producer; lost: Error };

// The group a lite-07 one-shot fetch delivers into.
interface FetchTarget {
	producer: netGroup.Producer;
	taken: boolean;
	arrived: () => void;
	// How its stream failed without a code, as Firefox reports a reset that lost one: the drop the
	// publisher names the group in says why, which a reader needs to ask again after TOO_FAR_BEHIND.
	lost?: Error;
	// Why the publisher dropped the group, once it said: a stream for it arriving later is one whose
	// reset may never land, as Chromium loses one, so it is not taken.
	dropped?: Error;
}

// A subscribe stream's phases. Every SUBSCRIBE_UPDATE and our FIN go out on it.
type SubscribeStream =
	// Being set up: its responses are not read yet.
	| { kind: "setup" }
	// Its responses are read until the publisher's FIN or reset, which Subscriber.drain waits on.
	| { kind: "reading"; responses: Promise<void> }
	// Our side is FINned too, which lite-05+ does once the tail settles past the publisher's end.
	| { kind: "fin"; responses: Promise<void> }
	// The publisher's FIN finished the track, as only it does before lite-05, where our side
	// never FINs.
	| { kind: "finished"; responses: Promise<void> };

interface TimeProbe {
	recovery: RecoveryHandle & { arrived(): boolean };
	start: Once<{ group: bigint | undefined }>;
	done: Once<Refused[]>;
}

// A lite-05+ SUBSCRIBE waiting for its first response.
interface Unanswered {
	// The TRACK stream that answered, held open as interest in the track, so the publisher's
	// demand never lapses between the two.
	held: Stream;
	// Aborted at the first response. Until then a SUBSCRIBE without an identity may be answered
	// by whichever stream won the path, so a replacement refuses it.
	answered: AbortController;
}

/**
 * The identity a session minted for each path a peer advertises without one (every version
 * before lite-07), shared by its announce streams: a peer serves one broadcast at a path at a
 * time, so the path advertised on two streams at once is one stream. The peer ending it on any
 * stream retires its identity, so the next advertisement is a new stream with a fresh one, even
 * while a lagging stream still holds the old: holders alone cannot tell a replacement from
 * continuity. A stream closing only lets go of it. Mirrors `Minted` in rs/moq-net.
 * @internal
 */
export class Minted {
	#paths = new Map<Path.Valid, { identity: Identity.Valid; holders: number }>();

	acquire(path: Path.Valid): Identity.Valid {
		let entry = this.#paths.get(path);
		if (!entry) {
			entry = { identity: Mint.fresh(), holders: 0 };
			this.#paths.set(path, entry);
		}
		entry.holders += 1;
		return entry.identity;
	}

	/**
	 * Let go of `identity`, retiring it if the peer `ended` its advertisement. A no-op once
	 * another stream's end retired it.
	 */
	release(path: Path.Valid, identity: Identity.Valid, ended: boolean) {
		const entry = this.#paths.get(path);
		if (entry?.identity !== identity) return;
		entry.holders -= 1;
		if (ended || entry.holders === 0) this.#paths.delete(path);
	}
}

// An announced suffix beneath its interest prefix. Each fits the limits alone, but together they
// can pass them, which the draft makes a violation.
function joinAnnounced(prefix: Path.Valid, suffix: Path.Valid): Path.Valid {
	const path = (prefix === "" ? suffix : suffix === "" ? prefix : `${prefix}/${suffix}`) as Path.Valid;
	// The wire's own count, which bounds every `/` and so the segments `Path.join` checks too.
	const error = Path.check(path);
	if (error) throw new ProtocolViolation(error);
	return path;
}

/** How many runs the passes over a copy's fills cover before letting the host run. */
const FILL_WORK = 1024;

/** A SUBSCRIBE_DROP or SUBSCRIBE_OLD. */
type Dropped = Extract<SubscribeResponse, { drop: unknown } | { old: unknown }>;

/** What a publisher says it will not deliver: a {@link Dropped}, or a SUBSCRIBE_SKIP. */
type Verdict = Dropped | Extract<SubscribeResponse, { skip: unknown }>;

/** The groups a fill's range asks for: the start carries a live bound when all readers have one. */
function fillRun(range: WireRange): Run | undefined {
	const start = range.start?.absolute ?? range.start?.joined?.absolute;
	const end = range.end?.absolute;
	return start === undefined || end === undefined ? undefined : { start, end };
}

// Whether two lists hold the same items in order: values by identity, flat records field by field.
function sameList<T>(a: readonly T[], b: readonly T[], same: (x: T, y: T) => boolean = Object.is): boolean {
	return a.length === b.length && a.every((x, i) => same(x, b[i]));
}

const sameRun = (x: Run, y: Run) => x.start === y.start && x.end === y.end;

/** Subscribe to the peer and own its receive-side protocol tasks.
 * @internal
 */
export class Subscriber {
	#quic: WebTransportLike;
	// Advertisements the peer holds live across every announce stream on this session.
	#announces: Slots;
	// Tracks the peer's TRACKS listings hold live across every broadcast on this session.
	#tracks: Slots;
	// The identities minted for the paths the peer advertises without one, shared by every
	// announce stream on this session.
	#minted = new Minted();

	// The version of the connection.
	readonly version: Version;

	// Shared with the Publisher so reflected announces can be dropped on receipt.
	readonly hop: Hop;

	// Registered only after immutable TRACK_INFO or the older drafts' defaults resolve,
	// so every incoming group and datagram already knows its timestamp framing.
	#subscribes = new Map<bigint, SubscribeEntry | FetchEntry>();
	// Lite-07: what the tails of the subscriptions above hold together.
	#proofs: Proofs;
	#datagrams = new Map<bigint, DatagramEntry>();
	#legacyDatagrams = new Map<string, DatagramEntry>();
	#legacyRequests = new Map<string, datagram.Request>();
	// Lite-07 datagram requests sent and not yet answered.
	#unanswered = new Set<bigint>();
	// Datagrams for a subscription still awaiting its answer, in arrival order, routed a host task
	// later while the rest go on.
	#held: { subscribe: bigint; payload: Uint8Array }[] = [];
	#heldRouted?: Promise<void>;
	// Set while the receive loop yields to its budget, which may leave datagrams queued.
	#receiveYield?: Promise<void>;
	/** Datagrams received for a subscription with no datagram track; see `Stats.datagramsUnrouted`. */
	datagramsUnrouted = 0;
	// A SUBSCRIBE sent alongside its TRACK, until its TRACK_INFO lands: settles with the
	// entry, or `undefined` if it never does.
	#pending = new Map<bigint, Pending>();
	#subscribeNext = 0n;

	// Lite-07: the claims the peer sends, shared by every `wireRoutes()` reader.
	#routed?: Routed;
	// Dedup consumed broadcasts per path: repeat consume() calls share one subscription.
	#consumes = new BroadcastCache();
	// What the live edges of every track received on the session may hold.
	#edges: Edges;
	#consumeNext = 0;

	// Dedup in-flight one-shot fetches, keyed by [consume, broadcast, identity, track, key].
	// Concurrent (or repeat, while still open) fetchGroup() calls for the same group of one consume
	// share one SUBSCRIBE and each get an independent mirror; the entry is evicted once the
	// group closes.
	#fetches = new Map<string, { group: netGroup.Producer; accepted: Promise<void> }>();

	// The peer's PROBE estimates, written as they arrive (Lite03+ only).
	#probe?: Signal<ProbeStats>;

	// The peer's SETUP (lite-05+), undefined until it arrives. Gates opening the PROBE
	// stream on the peer having advertised Probe >= Report.
	#peerSetup?: Signal<Setup | undefined>;

	// Settles when the session departs (the peer's GOAWAY or our leaving), after which no PROBE opens.
	#goaway?: GetPromise<Received>;
	// Whether this session's routes rank last: the session departs or its peer went stale.
	#draining: Getter<boolean>;
	// The session's subscriptions and fetches, which the ones this side asks for join.
	#work: Count;
	// The announce requests whose initial set the peer has yet to deliver.
	#announcing: Count;

	// Our price and rank for this link; see {@link Link}.
	#link: Link;
	// What crossing this link adds to a route's cost, settled once known.
	#linkCost?: Promise<Cost>;

	// Distinguishes failures from streams torn down by Subscriber.close().
	#closed = new AbortController();
	// Shared signal set once `#quic.closed` settles so per-fetch waits can subscribe and dispose
	// without retaining closures on the session-lifetime promise.
	#quicClosed = new Signal(false);

	// Our grant: a subscription it stops covering is cancelled. Undefined until the peer
	// answers, and forever on a version without AUTH, which allows everything.
	#grant?: Getter<Grant | undefined>;
	#auth?: AuthSession;

	/**
	 * Creates a new Subscriber instance.
	 * @param quic - The WebTransport session to use
	 * @param version - The protocol version
	 * @param origin - Hop id shared with the Publisher
	 * @param probe - Optional sink for the peer's PROBE estimates
	 * @param peerSetup - Optional peer SETUP slot for capability gating (lite-05+)
	 * @param goaway - Settles when the session departs: the peer sends GOAWAY, or we leave
	 * @param grant - The union of our tokens' grants, which bounds what we subscribe to
	 * @param limits - What the peer may make the session hold
	 * @param link - Our price and rank for this link
	 * @param liveness - The peer's liveness, on a transport that probes it: stale ranks routes last
	 * @param work - The session's subscriptions and fetches, which the ones this side asks for join
	 * @param announcing - The announce requests whose initial set the peer has yet to deliver
	 *
	 * @internal
	 */
	constructor(
		quic: WebTransportLike,
		version: Version,
		hop: Hop,
		probe?: Signal<ProbeStats>,
		peerSetup?: Signal<Setup | undefined>,
		goaway?: GetPromise<Received>,
		grant?: Getter<Grant | undefined>,
		limits: Limits = LIMITS,
		auth?: AuthSession,
		link: Link = { cost: Cost.link, priority: 0 },
		liveness?: Getter<Liveness>,
		work?: Count,
		announcing?: Count,
	) {
		this.#quic = quic;
		this.#link = link;
		this.#work = work ?? new Count();
		this.#announcing = announcing ?? new Count();
		void quic?.closed?.then(
			() => this.#quicClosed.set(true),
			() => this.#quicClosed.set(true),
		);
		this.#announces = new Slots(limits.announces, { quic, reason: "too many announcements" });
		this.#tracks = new Slots(limits.tracks, { quic, reason: "too many listed tracks" });
		this.#edges = new Edges(limits.liveEdges);
		this.#proofs = new Proofs(limits.provenRuns);
		const bytes = new Slots(limits.announceBytes, { quic, reason: "too many announced path bytes" });
		this.version = version;
		this.hop = hop;
		this.#probe = probe;
		this.#peerSetup = peerSetup;
		this.#goaway = goaway;
		this.#draining = draining(goaway, liveness);
		this.#grant = grant;
		this.#auth = auth;
		if (hasRoutes(version)) {
			const stream = AnnounceStream.of(quic, version);
			this.#routed = new Routed({
				quic,
				version,
				consumes: this.#consumes,
				slots: this.#announces,
				bytes,
				cost: () => this.#cost(),
				priority: link.priority,
				draining: this.#draining,
				grant,
				answered: auth?.answered,
				announcing: this.#announcing,
				send: (msg) => stream.send(msg),
			});
		}
	}

	// What crossing this link adds to a route's cost: our own price, else the one the peer's
	// SETUP declares, else 1. A version whose announcements carry no cost charges nothing.
	// Waits for the peer's SETUP only when we set no price. Mirrors `poll_link_cost` in rs/moq-net.
	#cost(): Promise<Cost> {
		this.#linkCost ??= (async () => {
			if (!hasRouteCost(this.version)) return Cost.zero;
			if (this.#link.cost !== undefined) return this.#link.cost;
			const peerSetup = this.#peerSetup;
			if (!peerSetup) throw new Error("no peer SETUP to price the link");
			// A transport that closes before the SETUP arrives ends the wait too, so a claim handler
			// waiting on it never holds up the session's teardown.
			let setup = peerSetup.peek();
			while (setup === undefined) {
				if (this.#quicClosed.peek()) throw new Error("session closed before the peer's SETUP");
				await untilAborted(Promise.resolve(Signal.race(peerSetup, this.#quicClosed)), this.#closed.signal);
				setup = peerSetup.peek();
			}
			return setup.cost ?? Cost.link;
		})();
		return this.#linkCost;
	}

	// Whether the session departs: the peer sent GOAWAY, or we left for a replacement. Requests
	// keep opening here until a replacement session's route outranks this one.
	#goingAway(): boolean {
		return this.#goaway?.peek() !== undefined;
	}

	// Whether our grant no longer lets us subscribe to `broadcast`.
	#denied(broadcast: Path.Valid, source: Consumed): boolean {
		// A direct name may be authorized by its source, known only to the peer.
		return !source.direct && members(this.#grant, "subscribe")?.matches(broadcast) === false;
	}

	/**
	 * Subscribe to broadcast announcements at or beneath `prefix`. Paths are relative
	 * to the session, not the prefix.
	 *
	 * Reflected announces (those whose hop chain already includes this
	 * connection) are always dropped: moq-lite-06 has none to keep, and older
	 * versions stay consistent with that.
	 *
	 * Hidden routes (a `.`-prefixed segment below the prefix) are left out unless
	 * `options.hidden` opts in. The opt-in rides the request on lite-07+; an older peer
	 * never hides anything, so the rule is also applied here.
	 *
	 * Only routes at or beneath `prefix` are reported, unless `options.covering` also asks for
	 * those above it. A lite-07 stream reports the best claim at each path, or each identity's
	 * with `options.claims`.
	 */
	wireRoutes(prefix: Path.Valid = Path.empty(), options?: announce.RouteOptions): announce.WireRoutes {
		// Refuse a prefix no request can carry before any reader registers for it.
		Path.Prefix.parse(prefix);
		Path.encode(prefix);
		const announced = new announce.Producer(this.#routed ? options : { announcing: options?.announcing });
		// The wire speaks announce interest by prefix, and echoes suffixes beneath it.
		const consumer = announced.consume();
		// The last reader leaving ends the stream, which cancels the request.
		closeUnwanted(announced);
		const hidden = options?.hidden ?? false;
		const covering = options?.covering ?? false;
		if (this.#routed) {
			// Lite-07: every reader shares the session's one Announce Stream.
			this.#routed.attach(announced, { prefix, hidden, covering, claims: options?.claims ?? false });
		} else {
			void this.#runAnnounced(announced, prefix, hidden);
		}
		return consumer;
	}

	async #runAnnounced(announced: announce.Producer, prefix: Path.Valid, hidden: boolean): Promise<void> {
		console.debug(`announced: prefix=${prefix}`);
		// Lite04/05: send our own session-level Hop ID so the peer can skip announces
		// whose hop chain already passed through us. Encoding drops it on every other
		// version, where we drop the reflected announce on receipt instead. Matches the
		// Rust subscriber's `exclude_hop: self.self_origin.id` in `run_announce_prefix`.
		const msg = new AnnounceRequest(prefix, this.hop);
		// Every path the peer sends lies beneath the prefix, so only hiding and a `*`, which no
		// origin accepts, filter it.
		const visible = (path: Path.Valid) => !path.includes("*") && (hidden || !hiddenBelow(prefix, path));

		// Opened outside the try so the catch can reach it: a protocol violation below has
		// to reset the stream, not just close our side of it.
		let stream: Stream;
		try {
			// The consumer leaving gives up the wait for a slot, so the next open takes it.
			const left = new AbortController();
			void race([announced.closed]).then(() => left.abort());
			const opened = await Stream.tryOpen(this.#quic, { version: this.version, signal: left.signal });
			// Handed a stream as the consumer left: give the slot back unused.
			if (!opened || announced.closed.peek() !== undefined) {
				opened?.close();
				return;
			}
			stream = opened;
		} catch (err: unknown) {
			announced.close(error(err));
			return;
		}

		// Every advertisement the peer currently has live, keyed by suffix (at most one
		// per path is current, and every announce on this stream shares `prefix`).
		//
		// An advertisement skipped locally as a reflected loop is recorded with
		// `live: false`: the peer numbered it and will retract it regardless of what we
		// made of it, so its path is not free. Dropping it from the map instead would let
		// a later announce take the path, and the skipped one's `endedId` would then
		// retract that one's state.
		type Advertisement = {
			live: boolean;
			route: WireRoute;
		};
		// Each holds one of the session's announce slots, reflected and hidden ones included.
		const advertised = new SlotMap<Path.Valid, Advertisement>(this.#announces);
		// The paths this stream holds a session-minted identity for: a version before lite-07
		// names none, so each advertisement stands for one stream until it ends.
		const minted = new Map<Path.Valid, Identity.Valid>();
		const mint = (path: Path.Valid): Identity.Valid => {
			let identity = minted.get(path);
			if (identity === undefined) {
				identity = this.#minted.acquire(path);
				minted.set(path, identity);
			}
			return identity;
		};
		// The peer ended the advertisement, which retires its identity.
		const unmint = (path: Path.Valid) => {
			const identity = minted.get(path);
			if (identity === undefined) return;
			minted.delete(path);
			this.#minted.release(path, identity, true);
		};

		// The drain state this stream's routes carry: what a new route takes and what a change is
		// compared against, so a flip between the two never strands a route. A draining peer
		// usually stops announcing and a stale one says nothing, so the session's state moves
		// every route it advertised, not the next message. Lite before 07 carries no drain of its
		// own, so a route drains exactly while the session does.
		let drain = this.#draining.peek();
		let unmarked: Dispose | undefined;
		const stopDrain = this.#draining.subscribe(() => {
			const now = this.#draining.peek();
			if (now === drain || announced.closed.peek() !== undefined) return;
			drain = now;
			for (const [path, ad] of advertised) {
				const route = withDraining(ad.route, drain);
				advertised.set(path, { ...ad, route });
				if (!ad.live) continue;
				this.#consumes.announce(path, announced, route);
				announced.append({ prefix: path, kind: "update", route });
			}
		});
		try {
			// Send the announce interest.
			await stream.writer.u53(StreamId.Announce);
			await msg.encode(stream.writer, this.version);

			// Lite05+: the publisher reports its own Hop ID before any announces.
			// It no longer stamps itself onto each hop chain, so we append it here to
			// keep the reflected-announce loop check seeing the full chain.
			let responderOrigin: Hop | undefined;
			// The ANNOUNCEs still owed of the peer's initial set (lite-05+). Older versions
			// mark no boundary, so they sync once the request is out, as a best effort.
			let initial = 0;
			let waitingSynced = hasSynced(this.version);
			if (hasAnnounceOk(this.version)) {
				const ok = await race([AnnounceOk.decode(stream.reader, this.version), announced.closed]);
				// A consumer that leaves before the peer answers ends the request now, not on the answer.
				if (!(ok instanceof AnnounceOk)) {
					stream.close();
					return;
				}
				// Keep a withheld 0: it names nobody for loop detection, but it is the
				// anonymous mark and must travel the reconstructed chain. Assigned identities
				// stay off this hop and are never forwarded.
				responderOrigin = ok.hop;
				initial = ok.active;
			}

			switch (this.version) {
				case Version.DRAFT_01:
				case Version.DRAFT_02: {
					// Receive ANNOUNCE_INIT first. Each suffix takes an announce slot, so a set past
					// what is left of the budget is refused before it is decoded.
					const budget = this.#announces.available();
					const init = await race([
						AnnounceInit.decode(stream.reader, this.version, budget),
						announced.closed,
					]);
					if (!(init instanceof AnnounceInit)) {
						stream.close();
						return;
					}

					// Process initial announcements. These are advertisements like any other, so
					// they go on record and obey the same one-per-path rule: the initial set
					// naming a path twice is the same violation as two ANNOUNCE_STARTs for it,
					// and the record is what catches either. Draft01/02 carry no hop ids and no
					// ANNOUNCE_OK, so nothing names the publisher.
					for (const suffix of init.suffixes) {
						const path = joinAnnounced(prefix, suffix);
						if (advertised.has(path)) {
							throw new ProtocolViolation(`duplicate announce for ${path}`);
						}
						const route = withDraining(
							{
								identity: mint(path),
								epoch: 0n,
								hops: [UNKNOWN_HOP],
								cost: Cost.zero,
								priority: this.#link.priority,
							},
							drain,
						);
						const live = visible(path);
						advertised.set(path, { live, route });
						if (!live) continue;
						this.#consumes.announce(path, announced, route);
						console.debug(`announced: broadcast=${path} active=true`);
						announced.append({ prefix: path, kind: "start", route });
					}
					break;
				}
				case Version.DRAFT_03:
				case Version.DRAFT_04:
					// Nothing says when the initial set is in, so the request owes it for as long as it lasts.
					unmarked = this.#announcing.hold();
					break;
				default:
					// Draft03+: no AnnounceInit, initial state comes via Announce messages.
					break;
			}

			// Lite06+: announce ids. Each received `active` implicitly assigns the next
			// per-stream ordinal; `endedId`/`update`/`restart` reference it, and lite-07 bases
			// copy from it. Tracked even for announces we skip as reflected, since the sender
			// doesn't know we skipped.
			const history = new AnnounceHistory();
			// Only lite-07 refuses a forwarded path, and it never reaches here.
			const known = (path: Path.Valid | undefined): Path.Valid => {
				if (path === undefined) throw new ProtocolViolation("a refused path before lite-07");
				return path;
			};

			// Receive announce updates (for Draft03+, this includes initial state)
			for (;;) {
				if (initial === 0 && !waitingSynced) announced.synced();

				const announce = await race([
					decodeAnnounceBroadcastMaybe(stream.reader, this.version),
					announced.closed,
				]);
				// undefined: the stream ended. null: the consumer closed cleanly.
				if (announce === undefined && (initial > 0 || waitingSynced)) {
					throw new ProtocolViolation("announce stream ended inside the initial set");
				}
				if (!announce) break;
				if (announce instanceof Error) throw announce;
				if (announce.status === "synced") {
					if (!waitingSynced) throw new ProtocolViolation("duplicate SYNCED");
					waitingSynced = false;
					continue;
				}

				// The counted initial set is ANNOUNCEs only, so anything else cuts it short. An
				// unknown message counts for nothing either way.
				if (initial > 0 && announce.status !== "skipped") {
					if (announce.status !== "active") {
						throw new ProtocolViolation(`${announce.status} inside the initial set`);
					}
					initial -= 1;
				}

				let path: Path.Valid;
				let active: boolean;
				// Present on active/update/restart; ended messages never carry hops worth checking.
				let hops: Hop[] | undefined;
				let cost: Cost | undefined;
				// Present on active and restart from lite-07; an update never changes them.
				let identity: Identity.Valid | undefined;
				let epoch: bigint | undefined;
				// The advertisement now serves another identity or epoch (lite-07).
				const restart = false;

				switch (announce.status) {
					case "active": {
						const suffix = hasAnnounceId(this.version) ? known(history.start(announce)) : announce.suffix;
						// The wire names the suffix beneath the interest prefix; the consumer
						// sees the covered path from the session root.
						path = joinAnnounced(prefix, suffix);
						active = true;
						hops = announce.hops ?? [];
						cost = announce.cost;
						break;
					}
					case "ended":
						path = joinAnnounced(prefix, announce.suffix);
						active = false;
						break;
					case "endedId":
						// Resolve and retire the id; an unknown or retired id is a protocol violation.
						path = joinAnnounced(prefix, known(history.end(announce.id)));
						active = false;
						break;
					case "update":
						// Resolve the id; it stays live (the replacement reuses it).
						path = joinAnnounced(prefix, history.get(announce.id));
						active = true;
						hops = announce.hops ?? [];
						cost = announce.cost;
						break;
					case "skipped":
						continue;
					default:
						// The restart and the route layer are lite-07's, on its Announce Stream.
						throw new ProtocolViolation(`unexpected ${announce.status} before lite-07`);
				}

				// Each suffix fits the wire limits alone, but the interest prefix can push the
				// joined path past them, which the draft makes a violation too.
				const error = Path.check(path);
				if (error) throw new ProtocolViolation(error);

				// One current advertisement per path per stream, decided before anything below
				// can skip this announcement. A second ANNOUNCE_START for a path the peer
				// already advertised is a violation whether or not its route would be usable
				// here, and whether or not we kept the first; letting a skip pre-empt it would
				// retract the live route and leave the stream open on a peer already out of
				// spec.
				//
				// lite-05 alone is exempt, where a duplicate ANNOUNCE *is* the replacement
				// idiom. lite-06 gave that its own message and older versions never had one, so
				// a duplicate means the same thing on both sides of it. Mirrors the branch the
				// Rust announce loop takes before `start_announce`.
				const duplicateIsUpdate = updateSupported(this.version) && !hasAnnounceId(this.version);
				if (announce.status === "active" && !duplicateIsUpdate && advertised.has(path)) {
					throw new ProtocolViolation(`duplicate announce for ${path}`);
				}

				// Retract this interest's advertisement so new consumes resolve the remaining
				// serving identity, and tell the consumer. A no-op for an advertisement never surfaced, which is
				// what an id retiring a skipped announce resolves to.
				const retract = () => {
					const previous = advertised.get(path);
					advertised.delete(path);
					this.#consumes.withdraw(path, announced);
					if (!previous?.live) return;

					console.debug(`announced: broadcast=${path} active=false`);
					announced.append({
						prefix: path,
						kind: "end",
						route: previous.route,
					});
				};

				if (!active) {
					retract();
					unmint(path);
					continue;
				}

				// An update keeps the identity its announcement named, even through a placeholder
				// below: a later update that is not reflected still names that stream. A version
				// before lite-07 names none, so the session mints one per advertisement.
				if (!restart) {
					const previous = advertised.get(path)?.route;
					identity ??= previous?.identity;
					epoch ??= previous?.epoch;
				}
				if (identity === undefined) {
					identity = mint(path);
					epoch = 0n;
				}

				// In Lite05+ the sender's origin arrives via AnnounceOk, not in each hop
				// list, so fold it back in before checking.
				if (hops !== undefined) {
					const full = responderOrigin !== undefined ? [...hops, responderOrigin] : hops;
					if (full.includes(this.hop)) {
						// A reflected update means the peer's remaining route loops back through
						// us, so the route is gone even though the message says active. The
						// advertisement stays live: the peer still holds the path and its id still
						// resolves here.
						retract();
						advertised.set(path, {
							live: false,
							route: { identity, epoch, hops: full, cost: Cost.zero },
						});
						continue;
					}
				}

				const fullHops =
					hops !== undefined && responderOrigin !== undefined
						? [...hops, responderOrigin]
						: [...(hops ?? [])];
				// A received empty list is the anonymous mark, not a local announcement.
				if (fullHops.length === 0) fullHops.push(UNKNOWN_HOP);
				// Appending a withheld AnnounceOk(0) onto a 32-entry list is the same
				// drop Rust's Hops::push makes: do not expose an overlong chain.
				if (fullHops.length > MAX_HOPS) {
					console.debug(`announced: broadcast=${path} dropped (hop chain at MAX_HOPS)`);
					advertised.set(path, {
						live: false,
						route: { identity, epoch, hops: [], cost: Cost.zero },
					});
					continue;
				}
				// What the peer advertised plus this link's price, ranked at this link's priority. The
				// price may wait on the peer's SETUP, which this reader stops waiting for once closed.
				const link = await race([this.#cost(), announced.closed]);
				if (link instanceof Error) throw link;
				if (typeof link !== "bigint") break;
				const route = withDraining(
					{
						identity,
						epoch,
						hops: fullHops,
						cost: Cost.charged(cost ?? Cost.zero, link),
						priority: this.#link.priority,
					},
					drain,
				);
				if (!visible(path)) {
					advertised.set(path, { live: false, route });
					continue;
				}

				// Another identity or epoch: whatever was consumed at the path may be stale, so the
				// next consume subscribes fresh, while the handles already out keep theirs.
				const previous = advertised.get(path);
				if (restart && previous?.live) {
					advertised.set(path, { live: true, route });
					this.#consumes.announce(path, announced, route, true);
					console.debug(`announced: broadcast=${path} restart=true identity=${identity} epoch=${epoch}`);
					announced.append({ prefix: path, kind: "restart", route, old: previous.route, lost: false });
					continue;
				}

				// A second advertisement for a path we already carry is an update: either an
				// explicit ANNOUNCE_UPDATE, or (lite-05) a duplicate ANNOUNCE. It updates the
				// route in place, so a forwarder re-prices without retracting.
				if (previous?.live) {
					// An update preserves the advertisement's identity.
					advertised.set(path, { live: true, route });
					this.#consumes.announce(path, announced, route);
					console.debug(`announced: broadcast=${path} rerouted`);
					if (!routesEqual(previous.route, route)) {
						announced.append({ prefix: path, kind: "update", route });
					}
					continue;
				}

				advertised.set(path, { live: true, route });
				this.#consumes.announce(path, announced, route);

				console.debug(`announced: broadcast=${path} active=true identity=${identity}`);
				announced.append({ prefix: path, kind: "start", route });
			}

			announced.close();
			// Either side ending the interest ends the stream, or the peer keeps it open, still
			// discovering into it and holding a stream slot.
			stream.close();
		} catch (err: unknown) {
			const e = error(err);
			// Reaches here on a protocol violation the peer committed (a second
			// advertisement for a live path, an unknown announce id) as well as on a
			// transport failure. Either way the peer has to be told: closing only our side
			// would leave it announcing into a stream nobody reads.
			stream.abort(e);
			announced.close(e);
			// A violation ends the session, not just this stream, so a nonconforming peer
			// cannot repeat it on the next one. Matches `ietf::Subscriber` and the Rust
			// lite subscriber, where the announce half only ever ends the session on error.
			closeViolation(this.#quic, e);
		} finally {
			// Release only this interest's routes. Existing consumers remain pinned.
			for (const path of advertised.keys()) this.#consumes.withdraw(path, announced);
			advertised.clear();
			// The stream closing ends none of its advertisements, which another may still carry.
			for (const [path, identity] of minted) this.#minted.release(path, identity, false);
			minted.clear();
			stopDrain();
			unmarked?.();
		}
	}

	/**
	 * Lite-07: one message the peer sent on its Announce Stream. Its routes and claims apply
	 * here; its own ANNOUNCE_REQUEST only has to arrive outside a DEAD's updates.
	 *
	 * @internal
	 */
	announce(msg: AnnounceBroadcast): Promise<void> {
		if (!this.#routed) throw new ProtocolViolation("Announce Stream before lite-07");
		return this.#routed.receive(msg);
	}

	/**
	 * Lite-07: the peer finished its Announce Stream, so it is leaving and its routes end.
	 *
	 * @internal
	 */
	announceFinished(): void {
		this.#routed?.finish();
	}

	/**
	 * Lite-07: this side finished its Announce Stream, so it asks the peer for nothing more.
	 *
	 * @internal
	 */
	announceSilenced(): void {
		this.#routed?.silence();
	}

	/**
	 * Consumes a broadcast from the connection.
	 *
	 * Deduplicated per serving identity: repeat calls for the same path share one reference-counted
	 * broadcast (and one upstream subscription). The shared broadcast closes once every caller has
	 * closed its handle, so callers close normally.
	 *
	 * @param name - The name of the broadcast to consume
	 * @param pin - Consume only this identity, over its best route. A minted one names an
	 * announcement rather than a stream, so it pins nothing on a wire that carries no identity.
	 * @returns A Broadcast identity
	 */
	consume(path: Path.Valid, pin?: Identity.Valid): broadcast.Consumer {
		const identity =
			pin !== undefined && (hasIdentity(this.version) || !Identity.isMinted(pin))
				? this.#consumes.pinned(path, pin)
				: this.#consumes.identity(path);
		return this.#consumes.get(path, identity) ?? this.#createConsume(path, identity);
	}

	/** Consume a named broadcast directly over this session without coupling to announcement state. */
	consumeDirect(path: Path.Valid): broadcast.Consumer {
		const consumed = {
			direct: true,
			identity: undefined,
			id: this.#consumeNext++,
			valid: undefined,
			answering: undefined,
		};
		const consumer = new ConsumeBroadcast(this, path, consumed);
		hooks.billBroadcast(consumer, this.#edges);
		// Registered before anyone can list the broadcast, so no reader syncs without the peer.
		void this.#runListing(path, consumed, wireOf(consumer).lister());

		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requested();
				if (!request) break;
				void this.#work.track(this.#runSubscribe(path, consumed, request, consumer));
			}
		})();

		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requestedDatagrams();
				if (!request) return;
				void this.#work.track(this.#runDatagramRequest(path, consumed, consumer, request));
			}
		})();

		return consumer;
	}

	#createConsume(path: Path.Valid, identity: ReturnType<BroadcastCache["identity"]>): broadcast.Consumer {
		const consumed = {
			identity: identity.route.identity,
			id: this.#consumeNext++,
			get valid() {
				return identity.validity?.signal;
			},
			get answering() {
				return identity.validity?.answering;
			},
		};
		const consumer = new ConsumeBroadcast(this, path, consumed);
		hooks.billBroadcast(consumer, this.#edges);
		// Registered before anyone can list the broadcast, so no reader syncs without the peer.
		void this.#runListing(path, consumed, wireOf(consumer).lister());

		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requested();
				if (!request) break;
				void this.#work.track(this.#runSubscribe(path, consumed, request, consumer));
			}
		})();

		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requestedDatagrams();
				if (!request) return;
				void this.#work.track(this.#runDatagramRequest(path, consumed, consumer, request));
			}
		})();
		return this.#consumes.insert(path, identity, consumer);
	}

	// Each request owns its setup and subscription until it ends or loses its last reader.
	async #runDatagramRequest(
		path: Path.Valid,
		consumed: Consumed,
		consumer: broadcast.Consumer,
		request: datagram.Request,
	): Promise<void> {
		const cancel = new AbortController();
		const signal = AbortSignal.any([
			cancel.signal,
			this.#closed.signal,
			...(consumed.valid ? [consumed.valid] : []),
		]);
		let producer: datagram.Producer | undefined;
		let stream: Stream | undefined;
		const id = this.#subscribeNext++;
		const legacyKey =
			hasDatagrams(this.version) && !hasDatagramTracks(this.version)
				? JSON.stringify([consumed.id, request.name])
				: undefined;
		// A stream answer can arrive while this request waits for authorization.
		if (legacyKey !== undefined) this.#legacyRequests.set(legacyKey, request);
		const unused = async () => {
			while (request.priority.peek() !== undefined && request.closed.peek() === undefined)
				await Signal.race(request.priority, request.closed);
			// An accepted legacy producer belongs to the stream subscription, including gaps
			// between datagram readers. Its priority watcher releases only their extra demand.
			if (legacyKey !== undefined && this.#legacyDatagrams.has(legacyKey)) return;
			if (request.priority.peek() === undefined && (!producer || hooks.closeUnusedDatagrams(producer)))
				cancel.abort(new StreamError(StreamCode.Cancel));
		};
		void unused();
		const grant = changes(this.#grant)?.subscribe(() => {
			if (this.#denied(path, consumed)) cancel.abort(unauthorized(path));
		});
		try {
			if (
				!hasDatagrams(this.version) ||
				DatagramStream.maxDatagramSize(this.#quic) === 0 ||
				!DatagramStream.canReceiveDatagrams(this.#quic)
			)
				throw new Error("transport does not support datagram tracks");
			const ready = await this.#auth?.ready(path, "subscribe", {
				signal,
				until: () => Promise.resolve(request.closed),
			});
			if (ready === false) throw new StreamError(StreamCode.Cancel);
			if (this.#denied(path, consumed)) throw unauthorized(path);
			signal.throwIfAborted();
			if (!hasDatagramTracks(this.version)) {
				await this.#legacyDatagramRequest(consumed, consumer, request, signal);
				return;
			}
			const deadline = new Deadline();
			let priority = request.priority.peek() ?? 0;
			const answered = await deadline.wait(
				this.#exchange(
					{ version: this.version },
					async (opened) => {
						stream = opened;
						this.#unanswered.add(id);
						await opened.writer.u53(StreamId.Datagrams);
						await new Datagrams({
							id,
							broadcast: path,
							identity: consumed.identity,
							track: request.name,
							priority,
						}).encode(opened.writer, this.version);
						const info = await DatagramsInfo.decode(opened.reader, this.version);
						return info;
					},
					signal,
					deadline,
				),
			);
			signal.throwIfAborted();
			if (!stream) throw new Error("datagram stream was not opened");
			producer = request.accept(answered);
			const route: DatagramEntry = { producer, timescale: answered.timescale };
			this.#datagrams.set(id, route);
			this.#unanswered.delete(id);
			const opened = stream;
			const receiving = producer;
			// The only thing following DATAGRAMS_INFO is the publisher's FIN. Its last datagram may
			// arrive alongside, so the datagrams already received route first.
			const ended = opened.reader.done().then(async (done) => {
				if (!done) throw new ProtocolViolation("data after DATAGRAMS_INFO");
				route.ended = true;
				await this.#datagramsRouted(id);
				receiving.finish();
			});
			void ended.catch(() => {});
			while (producer.closed.peek() === undefined) {
				const next = producer.priority.peek();
				if (next === undefined && hooks.closeUnusedDatagrams(producer)) break;
				if (next !== undefined && next !== priority) {
					await untilAborted(new DatagramsUpdate(next).encode(opened.writer, this.version), signal);
					priority = next;
					// The priority may have changed again during the write, before the wait below.
					continue;
				}
				await untilAborted(race([ended, Signal.race(producer.priority, producer.closed)]), signal);
			}
			const closed = producer.closed.peek();
			if (closed instanceof Error) throw closed;
			stream.writer.close();
		} catch (err) {
			closeViolation(this.#quic, err);
			const cause = error(err);
			cancel.abort(cause);
			request.reject(cause);
			stream?.abort(cause);
		} finally {
			if (legacyKey !== undefined && this.#legacyRequests.get(legacyKey) === request)
				this.#legacyRequests.delete(legacyKey);
			grant?.();
			this.#unanswered.delete(id);
			this.#datagrams.delete(id);
			cancel.abort(new StreamError(StreamCode.Cancel));
			stream?.reader.stop(StreamCode.Cancel);
		}
	}

	// Lite-05/06: the shared producer holds stream demand while any datagram reader exists.
	async #legacyDatagramRequest(
		consumed: Consumed,
		consumer: broadcast.Consumer,
		request: datagram.Request,
		signal: AbortSignal,
	): Promise<void> {
		const key = JSON.stringify([consumed.id, request.name]);
		const subscriber = wireOf(consumer).subscribe(request.name, latestAt(request.priority.peek() ?? 0));
		try {
			await untilAborted(subscriber.info(), signal);
			const shared = this.#legacyDatagrams.get(key);
			if (!shared) throw new Error("stream subscription did not bind its datagram track");
			const producer = shared.producer;
			// Once registered, the shared producer owns demand regardless of which kind joined first.
			subscriber.close();
			const closed = await untilAborted(Promise.resolve(producer.closed), signal);
			if (closed instanceof Error) throw closed;
		} finally {
			subscriber.close();
		}
	}

	// Answer listings of a consumed broadcast from the peer's TRACKS while anyone lists it, until
	// the broadcast closes. Every listing of the broadcast shares one TRACKS stream.
	async #runListing(broadcast: Path.Valid, consumed: Consumed, lister: Lister) {
		try {
			for (;;) {
				if (lister.closed.peek() !== undefined || this.#closed.signal.aborted) return;
				if (!lister.wanted.peek()) {
					await untilAborted(race([Signal.race(lister.wanted, lister.closed)]), this.#closed.signal).catch(
						() => {},
					);
					continue;
				}
				if (!hasTracks(this.version)) {
					// An empty answer would claim the peer lists nothing.
					lister.abort(new Error("track listing requires moq-lite-07 or newer"));
					continue;
				}
				await this.#listTracks(broadcast, consumed, lister);
			}
		} finally {
			lister.close();
		}
	}

	// Forward the peer's TRACKS listing of `broadcast` into `lister` until the peer ends it, it
	// fails, our grant stops covering the broadcast, or nobody lists the broadcast any more.
	// Returns without answering when setup was cut short, for the caller to look again.
	async #listTracks(broadcast: Path.Valid, consumed: Consumed, lister: Lister): Promise<void> {
		// The consumed identity must still be the selected one until the request is out, then
		// not replaced until the peer answers: a TRACKS request without an identity lists whichever
		// identity won the path when it arrived.
		const valid = consumed.valid;
		if (valid?.aborted) {
			lister.abort(error(valid.reason));
			return;
		}
		const setup = valid ? AbortSignal.any([this.#closed.signal, valid]) : this.#closed.signal;
		// A listing is a subscribe: one opened before a token that covers it is answered would be
		// refused by the peer.
		const ready = await this.#auth
			?.ready(broadcast, "subscribe", {
				signal: setup,
				until: async () => {
					while (lister.wanted.peek() && lister.closed.peek() === undefined) {
						await Signal.race(lister.wanted, lister.closed);
					}
				},
			})
			.catch(() => false);
		// The readers may have left while the wait settled, before the unused watch below is armed.
		if (ready === false || setup.aborted || !lister.wanted.peek()) return;

		// Armed before the first check and held to the end, so a shrink is never missed.
		const refused = unauthorized(broadcast);
		const revoked = new AbortController();
		const disposeGrant = changes(this.#grant)?.subscribe(() => {
			if (this.#denied(broadcast, consumed)) revoked.abort(refused);
		});
		if (this.#denied(broadcast, consumed)) {
			disposeGrant?.();
			lister.abort(refused);
			return;
		}
		// Each listed track holds a tracks slot: discovery state the peer makes us hold. Each
		// kind is a namespace apart.
		const listedTracks = new Set<string>();
		const listedDatagrams = new Set<string>();
		const listed = (type: Kind) => (type === "datagrams" ? listedDatagrams : listedTracks);
		const unused = new AbortController();
		const stop = AbortSignal.any([unused.signal, revoked.signal, this.#closed.signal]);
		const disposeWanted = lister.wanted.subscribe((wanted) => {
			if (!wanted) unused.abort(new StreamError(StreamCode.Cancel, { message: "listing unused" }));
		});
		let stream: Stream | undefined;
		try {
			const cut = valid ? AbortSignal.any([stop, valid]) : stop;
			stream = await Stream.tryOpen(this.#quic, { version: this.version, signal: cut });
			// Gave up, perhaps handed a stream as it did: the catch below hands back any stream.
			if (!stream || cut.aborted) throw cut.reason;
			await stream.writer.u53(StreamId.Tracks);
			await new TracksMessage(broadcast, consumed.identity).encode(stream.writer, this.version);
			let synced = false;
			const answering = consumed.answering;
			let unanswered = answering ? AbortSignal.any([stop, answering]) : stop;
			for (;;) {
				const pause = listingBudget.poll();
				if (pause !== undefined) await untilAborted(pause, stop);
				const event = await untilAborted(decodeTracksEventMaybe(stream.reader, this.version), unanswered);
				unanswered = stop;
				if (!event) {
					// The peer's broadcast ended, whether or not its retraction has arrived: end the
					// listing and let go of what it listed. FIN our half too, so the stream is done.
					stream.writer.close();
					lister.end();
					return;
				}
				if (event.kind === "added") {
					if (listed(event.type).has(event.name))
						throw new ProtocolViolation(`track listed twice: ${event.name}`);
					if (!this.#tracks.tryAcquire()) {
						// A local refusal ends just this listing. The session can still serve other requests.
						throw new Error("too many listed tracks");
					}
					listed(event.type).add(event.name);
					if (event.type === "datagrams") {
						const info = { priority: event.info.priority, timescale: event.info.timescale ?? null };
						lister.add(event.name, { type: "datagrams", info });
					} else {
						lister.add(event.name, { type: "track", info: this.#toModelInfo(event.info) });
					}
				} else if (event.kind === "removed" || event.kind === "finished") {
					if (!listed(event.type).delete(event.name))
						throw new ProtocolViolation(`unlisted track removed: ${event.name}`);
					this.#tracks.release();
					if (event.kind === "finished") lister.finish(event.name, event.type);
					else lister.remove(event.name, event.type);
				} else if (event.kind === "incomplete") {
					if (!synced || !(await trackResync(this.#peerSetup, stop)))
						throw new ProtocolViolation("unexpected TRACKS_INCOMPLETE");
					synced = false;
					lister.unsync();
				} else {
					if (synced) throw new ProtocolViolation("duplicate SYNCED");
					synced = true;
					// Synced when the peer is, so a track listed after it is new upstream too.
					lister.synced();
				}
			}
		} catch (err) {
			if (revoked.signal.aborted) {
				// Reset rather than cancel, so the peer reads a revocation instead of a routine end.
				console.debug(`tracks revoked: broadcast=${broadcast}`);
				stream?.abort(refused);
				lister.abort(refused);
				return;
			}
			if (unused.signal.aborted) {
				// Nobody lists the broadcast any more: cancel the peer's listing.
				stream?.close();
				lister.clear();
				return;
			}
			closeViolation(this.#quic, err);
			const e = await sessionCause(this.#quic, err);
			console.debug(`tracks failed: broadcast=${broadcast} error=${reason(e)}`);
			stream?.abort(e);
			lister.abort(e);
		} finally {
			disposeGrant?.();
			disposeWanted();
			this.#tracks.release(listedTracks.size + listedDatagrams.size);
		}
	}

	async #runSubscribe(
		broadcast: Path.Valid,
		consumed: Consumed,
		request: track.Request,
		consumer: broadcast.Consumer,
	) {
		const id = this.#subscribeNext++;
		if (wireRanges(request.subscription?.ranges ?? [{}]).length === 0) {
			request.reject(new Error(EMPTY_RANGE));
			return;
		}
		const refused = unauthorized(broadcast);
		try {
			for (;;) {
				const ready = await this.#auth?.ready(broadcast, "subscribe", {
					signal: consumed.valid,
					until: () => unwanted(request.demand()),
				});
				if (ready !== false) break;
				// Demand returning before we commit is not abandonment, matching the serving loop.
				if (!isAbandoned(request.demand())) continue;
				request.reject(new Error("subscribe abandoned before it was authorized"));
				return;
			}
		} catch (err) {
			request.reject(error(err));
			return;
		}
		// Armed before the first check and held to the end, so a shrink while the
		// subscription sets up is never missed: it resets whatever reached the wire.
		const state: SubscribeSetup = {
			cancel: new AbortController(),
			consumer,
			consumedId: consumed.id,
			legacyKey: JSON.stringify([consumed.id, request.name]),
		};
		const disposeGrant = changes(this.#grant)?.subscribe(() => {
			if (state.revoked || !this.#denied(broadcast, consumed)) return;
			state.revoked = refused;
			console.debug(`subscribe revoked: id=${id} broadcast=${broadcast} track=${request.name}`);
			state.cancel.abort(refused);
			if (state.producer) hooks.abortTrack(state.producer, refused);
			state.stream?.abort(refused);
		});
		try {
			if (this.#denied(broadcast, consumed)) {
				request.reject(refused);
				return;
			}
			await this.#serveSubscribe(id, broadcast, consumed, request, state);
		} finally {
			disposeGrant?.();
		}
	}

	async #serveSubscribe(
		id: bigint,
		broadcast: Path.Valid,
		consumed: Consumed,
		request: track.Request,
		state: SubscribeSetup,
	) {
		const { valid } = consumed;
		const { ranges, placed } = wireHeld(request.subscription ?? {});
		const msg = this.#subscribeMessage(id, broadcast, consumed, request, rangesPolicy(ranges), ranges, placed);

		console.debug(`subscribe start: id=${id} broadcast=${broadcast} track=${request.name}`);

		// The publisher's application may hold its answer, so the setup waits for it until the
		// last subscriber leaves, the broadcast goes, or the session ends. The stream handles
		// flow back via `state` so a failed setup can close them even if they open later, and
		// `cancel` ends a setup still running, resetting its TRACK stream.
		const retire = this.#retirer(state, valid);
		valid?.addEventListener("abort", retire);
		if (valid?.aborted) retire();
		const deadline = new Deadline();
		const setup = this.#openSubscribe(state, consumed, msg, { ranges, placed }, request, id, deadline);

		// Subscribers and info lookups explicitly own setup, including the handoff from
		// metadata acceptance to reader attachment. Release it when the last owner leaves.
		const left = new AbortController();
		const demand = request.demand();
		let unwatch: Dispose | undefined;
		const watch = () => {
			if (isAbandoned(demand)) {
				left.abort(
					new StreamError(StreamCode.Cancel, { message: "subscribe abandoned before it was accepted" }),
				);
				state.cancel.abort(left.signal.reason);
			} else {
				unwatch = Signal.race(demand.wanted, hooks.demandReleased(demand)).changed(watch);
			}
		};
		watch();

		let opened: { stream: Stream; entry: SubscribeEntry };
		try {
			opened = await deadline.wait(untilAborted(untilAborted(setup, valid), left.signal));
			console.debug(`subscribe ok: id=${id} broadcast=${broadcast} track=${request.name}`);
		} catch (err) {
			closeViolation(this.#quic, err);
			// Local abandonment commits without yielding after the demand check. A revocation
			// says so instead.
			const e = state.revoked ?? (left.signal.aborted ? left.signal.reason : await sessionCause(this.#quic, err));
			state.cancel.abort(e);
			valid?.removeEventListener("abort", retire);
			hooks.failRequest(request, e);
			this.#subscribes.delete(id);
			console.warn(`subscribe error: id=${id} broadcast=${broadcast} track=${request.name} error=${reason(e)}`);
			// Close the streams open now, since a write blocked on flow control may never let
			// setup settle, and any that open later once it does. Cover both branches: setup
			// may resolve late, or it may reject (e.g. encode/decode failure) after a stream
			// is open.
			const leave = () => {
				state.stream?.abort(e);
				state.track?.close();
			};
			leave();
			setup.then(leave, leave);
			return;
		} finally {
			unwatch?.();
		}
		valid?.removeEventListener("abort", retire);

		const { stream, entry } = opened;
		await this.#serveStream(id, broadcast, consumed, state, stream, entry, msg);
	}

	// The SUBSCRIBE of `target` (a metadata subscription for its metadata copy) asking for `ranges`,
	// its wire ranges in the model, at `policy` as a wire without a policy per range carries one, each
	// live join `placed` at a group by index starting there. Its own wire ranges wait for the track's
	// timescale when they name a time (see `#withRanges`).
	#subscribeMessage(
		id: bigint,
		broadcast: Path.Valid,
		consumed: Consumed,
		target: { name: string; meta: boolean },
		policy: Policy,
		ranges: readonly track.Range[],
		placed: ReadonlyMap<number, bigint> = new Map(),
	): Subscribe {
		const span = wireSpan(placedAsTimes(ranges, placed));
		return new Subscribe({
			id,
			broadcast,
			identity: consumed.identity,
			track: target.name,
			priority: policy.priority,
			order: policy.order,
			maxDelay: maxAge(ranges),
			startGroup: span.start,
			endGroup: inclusiveGroupEnd(span.end),
			meta: target.meta,
		});
	}

	// Ends a subscription's setup once `signal` aborts: its streams, and the track it accepted.
	#retirer(state: SubscribeSetup, signal?: AbortSignal): () => void {
		return () => {
			state.cancel.abort(signal?.reason);
			if (state.producer) hooks.abortTrack(state.producer, error(signal?.reason));
			state.stream?.abort(error(signal?.reason));
		};
	}

	// Serve one SUBSCRIBE stream into its track until it ends.
	async #serveStream(
		id: bigint,
		broadcast: Path.Valid,
		consumed: Consumed,
		state: SubscribeSetup,
		stream: Stream,
		entry: SubscribeEntry,
		msg: Subscribe,
	): Promise<void> {
		const { answering } = consumed;
		const producer = entry.track;
		// Sent but unanswered (lite-05+; older drafts already waited for SUBSCRIBE_OK), only a
		// replacement refuses it, since that identity may be the one answering.
		const replaced = this.#retirer(state, answering);
		if (entry.unanswered && answering) {
			answering.addEventListener("abort", replaced, { signal: entry.unanswered.answered.signal });
			if (answering.aborted) replaced();
		}
		try {
			// Watch for subscription changes and send SUBSCRIBE_UPDATE. Lite01/Lite02
			// don't carry SUBSCRIBE_UPDATE on the wire, so skip the watcher there
			// and just wait on the stream/track like before.
			//
			// The publisher sends responses on this stream until its FIN. Group streams can
			// still be in flight, so the track ends only once the tail is accounted for. A reset
			// rejects instead, so the track ends with that error rather than a clean tail.
			const responses = this.#read(stream, entry);
			let tailSettled = false;
			const responsesEnded = new Once<null>();
			const closed = responses.then(
				async () => {
					if (entry.feedEnded?.peek()) return;
					await this.#settleTail(entry);
					tailSettled = true;
				},
				(err: unknown) => {
					// After we acknowledge its tail, a reset ends only the original feed.
					if (entry.feedEnded?.peek() && err instanceof StreamError && !this.#quicClosed.peek()) return;
					throw err;
				},
			);
			void responses.then(
				() => responsesEnded.set(null),
				() => responsesEnded.set(null),
			);
			void closed.catch((err: unknown) => {
				const violation = closeViolation(this.#quic, err);
				// The finished copy can already be serving new requests by the time this arrives.
				if (entry.feedEnded?.peek() && hooks.trackReleased(producer).peek() === undefined)
					hooks.abortTrack(producer, violation ?? error(err));
			});
			const subscriptionUpdates =
				this.version === Version.DRAFT_01 || this.version === Version.DRAFT_02
					? undefined
					: this.#runSubscriptionUpdates(id, broadcast, entry, msg, stream);

			// Terminal conditions (stream end, track close, a failed subscription update) settle at most
			// once; race them into one stable promise so the demand loop doesn't re-subscribe each pass.
			// Updates stop quietly at the FIN or a failed write, either of which can land before the
			// responses ahead of it are decoded, so only a refused update is terminal on its own.
			const terminal: PromiseLike<unknown>[] = [closed, hooks.trackReleased(producer)];
			if (entry.feedEnded) terminal.push(entry.feedEnded);
			if (subscriptionUpdates !== undefined) terminal.push(subscriptionUpdates.then(() => closed));
			const done = race(terminal);

			// Serve until a terminal condition fires or the last local subscriber leaves. The unused
			// wake is level-triggered: re-check demand so a subscriber that returns before we tear
			// down (e.g. a quickly unmuted tile) resumes on the same subscription.
			const idle = Symbol("idle");
			const demand = producer.demand();
			let reason_: unknown;
			for (;;) {
				reason_ = await race([done, unwanted(demand).then(() => idle)]);
				if (reason_ === idle && hooks.demandReleased(demand).peek() === undefined && demand.wanted.peek())
					continue;
				break;
			}
			tailSettled ||= entry.feedEnded?.peek() !== undefined;

			// A settled lite-05+ tail acknowledges completion with FIN, without cancelling
			// the publisher's already-finished receive half. On lite-07, a clean FIN means
			// "no further updates; keep delivering", so cancelling an unsettled subscription
			// must abort it instead.
			if (tailSettled && waitsForSubscriberFin(this.version)) this.#fin(stream, entry);
			else if (entry.stream.kind !== "fin") {
				if (keepsSubscribeOpen(this.version))
					stream.abort(new StreamError(StreamCode.Cancel, { message: "cancel" }));
				else stream.close();
			}
			console.debug(`subscribe close: id=${id} broadcast=${broadcast} track=${producer.name}`);

			// Only a received SUBSCRIBE_END, or before lite-05 a FIN, declares the track's end: a
			// subscription nobody wants anymore is a released copy, not finished content.
			if (tailSettled) {
				if (entry.feedEnded?.peek() === undefined) entry.feedEnded?.set("ended");
				// A rejected inclusive lite-05 end leaves FIN to finish at the received edge.
				if (entry.stream.kind === "finished" || this.version === Version.DRAFT_05) producer.finish();
				const legacy = hasTrackStream(this.version) && !hasRanges(this.version);
				if (entry.datagrams) await this.#endDatagrams(id, entry, producer);
				if (legacy && entry.fills) {
					// A routed reader takes a clean close as final. Let recoveries already serving
					// the copy deliver before ending its readers, even though the feed has FINed.
					const released = hooks.trackReleased(producer);
					while (!entry.fills.isEmpty() && released.peek() === undefined) {
						if (this.#quicClosed.peek()) throw await closeError(this.#quic);
						await Signal.race(entry.fillsChanged, released, this.#quicClosed);
					}
				}
				hooks.settleTail(producer);
				if (legacy) hooks.finishReaders(producer);
				entry.fills?.finishFeed();
				if (entry.feedEnded || (entry.fills && !entry.fills.isEmpty())) {
					await this.#serveFinished(broadcast, consumed, entry, demand, responsesEnded);
				}
			}
			this.#endVerdicts(entry);
		} catch (err) {
			const e = await sessionCause(this.#quic, err);
			this.#endVerdicts(entry);
			hooks.abortTrack(producer, e);
			console.warn(`subscribe error: id=${id} broadcast=${broadcast} track=${producer.name} error=${reason(e)}`);
			stream.abort(e);
		} finally {
			answering?.removeEventListener("abort", replaced);
			if (entry.feedEnded?.peek()) stream.reader.stop(StreamCode.Cancel);
			entry.tail.close();
			entry.unanswered?.held.close();
			entry.datagramDemand?.();
			if (entry.datagrams) await this.#endDatagrams(id, entry, producer);

			this.#subscribes.delete(id);
			hooks.releaseTrack(producer);
		}
	}

	// A finished lite-07 copy places unresolved time starts on separate subscriptions. Keep it
	// while readers or fills still need it, without changing the original feed's ranges after FIN.
	async #serveFinished(
		broadcast: Path.Valid,
		consumed: Consumed,
		entry: SubscribeEntry,
		demand: track.Demand,
		responsesEnded: Once<null>,
	) {
		const requested = hooks.requested(entry.track);
		const released = hooks.trackReleased(entry.track);
		const scoped = hooks.hasScopedDrops(entry.track);
		const retractions = hooks.retractions(entry.track);
		const probes = new Map<bigint, TimeProbe>();
		const answers = new Map<bigint, bigint | undefined>();
		// The `hooks.dropsRevision` each time was last asked at.
		const askedAt = new Map<bigint, number>();
		const doubts = new Doubts();
		// Whether an answer placing `time` names a group the publisher skipped since it was asked.
		const withdrawn = (time: bigint, start: bigint | undefined) =>
			doubts.withdraw(entry.track, time, start, askedAt.get(time) ?? 0);
		try {
			while (released.peek() === undefined) {
				if (this.#quicClosed.peek()) throw await closeError(this.#quic);
				const read = entry.feedEnded !== undefined && !isAbandoned(demand);
				const asks = new Set(read && hasRanges(this.version) ? requested.asks() : []);
				const readingProbe = read && [...probes.values()].some(({ recovery }) => recovery.reading());
				if (
					(entry.fills?.isEmpty() ?? true) &&
					!readingProbe &&
					asks.size === 0 &&
					!(read && (!hasRanges(this.version) || scoped || responsesEnded.peek() === undefined))
				)
					return;
				const current = requested.peek();
				const priority = rangesPolicy(current === undefined ? [] : wireHeld(current).ranges).priority;
				let moved = doubts.retracted(entry.track);
				let refused = false;
				doubts.retain(asks);
				const started = [...probes].map(([time, { start }]) => [time, start.peek()?.group] as const);
				doubts.watch(entry.track, [...started, ...answers]);
				// One whose answer names a group the publisher skipped since is asked again.
				for (const [time, start] of answers) {
					if (!withdrawn(time, start)) continue;
					moved = answers.delete(time) || moved;
					probes.get(time)?.recovery.cancel();
					probes.delete(time);
				}
				for (const time of answers.keys()) {
					if (!asks.has(time)) moved = answers.delete(time) || moved;
				}
				for (const [time, probe] of probes) {
					if (!asks.has(time) && (!read || !probe.recovery.reading())) {
						probe.recovery.cancel();
						probes.delete(time);
						continue;
					}
					const done = probe.done.peek();
					const start = probe.start.peek();
					if (asks.has(time) && !answers.has(time)) {
						// Asked again below, whether or not its group ever lands.
						if (start && withdrawn(time, start.group)) {
							probe.recovery.cancel();
							probes.delete(time);
							continue;
						}
						if (
							start &&
							(start.group === undefined || start.group > time || probe.recovery.arrived() || done)
						) {
							answers.set(time, start.group);
							moved = true;
						} else if (done) {
							requested.refuseTime(time, done[0]?.refusal.error ?? new NotFound(`time ${time}`));
							refused = true;
						}
					}
					if (done) probes.delete(time);
				}
				// A refused reader stops requesting all its starts.
				for (const time of refused ? requested.asks() : asks) {
					if (answers.has(time) || probes.has(time)) continue;
					if (entry.end === 0n) {
						// The exclusive end proves every time is empty, even without a SUBSCRIBE_START.
						answers.set(time, undefined);
						moved = true;
						continue;
					}
					if (time >= RESERVED) {
						requested.refuseTime(time, new RangeError("time probe exceeds the last group key"));
						refused = true;
						continue;
					}
					askedAt.set(time, hooks.dropsRevision(entry.track));
					const start = new Once<{ group: bigint | undefined }>();
					const done = new Once<Refused[]>();
					const recovery = this.#recover(broadcast, consumed, entry, { time, start }, priority);
					void recovery.done.then((refused) => done.set(refused));
					probes.set(time, { recovery, start, done });
				}
				for (const time of askedAt.keys()) if (!answers.has(time) && !probes.has(time)) askedAt.delete(time);
				if (moved) hooks.timeStarts(entry.track, answers);
				// A refusal may leave other probes without readers. Recheck before parking.
				if (refused) continue;
				await Signal.race(
					requested,
					retractions,
					released,
					demand.wanted,
					entry.fillsChanged,
					responsesEnded,
					this.#quicClosed,
					...[...probes.values()].flatMap(({ start, done, recovery }) => [
						start,
						done,
						recovery.readingChanged,
					]),
				);
			}
		} finally {
			for (const probe of probes.values()) probe.recovery.cancel();
		}
	}

	// Lite-05/06: end the datagrams the subscription carried as its stream track ended, once.
	async #endDatagrams(id: bigint, entry: SubscribeEntry, producer: track.Producer): Promise<void> {
		const datagrams = entry.datagrams;
		if (!datagrams) return;
		entry.datagrams = undefined;
		// The stream track's end is its datagrams' end: those received with it route first.
		if (entry.end !== undefined && !(hooks.trackReleased(producer).peek() instanceof Error)) {
			datagrams.ended = true;
			await this.#datagramsRouted(id);
		}
		const closed = hooks.trackReleased(producer).peek();
		if (closed instanceof Error) hooks.abortDatagrams(datagrams.producer, closed);
		else if (entry.end !== undefined) datagrams.producer.finish();
		else datagrams.producer.close();
		this.#datagrams.delete(id);
		if (entry.legacyKey && this.#legacyDatagrams.get(entry.legacyKey) === datagrams)
			this.#legacyDatagrams.delete(entry.legacyKey);
	}

	// Open the subscribe stream and accept the request (so the application's track.Subscriber
	// resolves and incoming groups have a producer to write into) with the track's immutable
	// properties. `state.stream` is populated as soon as it opens, and `state.track` once
	// answered, so the caller can clean them up once it gives up, even before this promise settles.
	//
	// On lite-05+ the properties come from a TRACK stream, held open until the SUBSCRIBE is
	// answered, and the SUBSCRIBE goes out alongside it rather than a round trip after: it is
	// accepted implicitly (no SUBSCRIBE_OK), and needs the info only to read what it receives.
	// A time anchor counts in the track's timescale, so a SUBSCRIBE naming one waits for the
	// info, as the Rust `pipeline` does. A group stream that beats the info waits on `#pending`,
	// unread. Older drafts carry no per-track properties, so they resolve to defaults and just
	// drain SUBSCRIBE_OK.
	async #openSubscribe(
		state: SubscribeSetup,
		consumed: Consumed,
		msg: Subscribe,
		asked: Asked,
		request: track.Request,
		id: bigint,
		deadline: Deadline,
	): Promise<{ stream: Stream; entry: SubscribeEntry }> {
		state.cancel.signal.throwIfAborted();

		if (!hasTrackStream(this.version)) {
			// Older drafts negotiate nothing per-track: verbatim frames with no timeline.
			const framing = { compress: false, timescale: 0, scale: undefined };
			// Nor a max age: no publisher limit, not the authored default.
			const entry = this.#register(id, msg, asked, request.accept({ maxAge: null }), framing, state);
			const stream = await this.#sendSubscribe(state, msg, deadline);
			// The first response MUST be a SUBSCRIBE_OK (older drafts only).
			const resp = await decodeSubscribeResponse(stream.reader, this.version);
			if (!("ok" in resp)) {
				throw new Error("first subscribe response must be SUBSCRIBE_OK");
			}
			return { stream, entry };
		}

		// Fitted first, so the TRACK and SUBSCRIBE join the line for credit together: a TRACK, held
		// until its SUBSCRIBE answers, that takes the last stream leaves that SUBSCRIBE first in line
		// for the next, ahead of another setup's TRACK. The answered TRACK is held at once, so a
		// cancellation while the SUBSCRIBE still opens closes it rather than waiting on an open that
		// may never finish.
		const fitted = await this.#fitted(this.#withRanges(msg, asked.ranges, asked.placed));
		const info = this.#trackInfo(msg.broadcast, msg, msg.track, state.cancel.signal, deadline).then((answered) => {
			if (answered === undefined) throw new NotFound(`track ${msg.track}`);
			state.track = answered.stream;
			// Cancelled as it was answered: the caller may already have left.
			if (state.cancel.signal.aborted) answered.stream.close();
			return answered;
		});
		const pending = Promise.withResolvers<SubscribeEntry | undefined>();
		this.#pending.set(id, {
			entry: pending.promise,
			waiting: 0,
			fail: (err) => {
				pending.resolve(undefined);
				state.cancel.abort(err);
				// The SUBSCRIBE may be blocked on flow control, which the cancel leaves alone.
				state.stream?.abort(err);
			},
		});
		const sending = this.#sendSubscribe(state, fitted, deadline);
		try {
			// Either failing fails the subscription: a reset TRACK rejects the request, so the
			// origin can try another route, and the caller resets the SUBSCRIBE.
			const [answered, stream] = await Promise.all([info, sending]);
			// The setup ended as TRACK_INFO landed: the request is already rejected, so don't
			// accept it again.
			state.cancel.signal.throwIfAborted();
			const model = this.#toModelInfo(answered.info);
			const producer = request.accept(model);
			const framing = {
				compress: answered.info.compress,
				timescale: wireTimescale(this.version, answered.info.timescale) ?? 0,
				scale: model.timescale ?? undefined,
			};
			const entry = this.#register(id, msg, asked, producer, framing, state);
			// Asks upstream for what the copy's readers miss for as long as the copy lives, across every
			// subscription that feeds it. Its handler opens with the copy, so a fetch judged as soon as
			// the copy is accepted finds it.
			void this.#runFills(msg.broadcast, consumed, entry);
			entry.unanswered = { held: answered.stream, answered: new AbortController() };
			pending.resolve(entry);
			return { stream, entry };
		} catch (err) {
			pending.resolve(undefined);
			// Whichever exchange outlived the other is no longer wanted.
			void info.then(
				({ stream }) => stream.abort(error(err)),
				() => {},
			);
			void sending.then(
				(stream) => stream.abort(error(err)),
				() => {},
			);
			throw err;
		} finally {
			this.#pending.delete(id);
		}
	}

	// `msg` asking for `ranges` on a wire that carries them, each at its own priority and order, and
	// each live join `placed` at a group by index as a Joined start there.
	#withRanges(msg: Subscribe, ranges: readonly track.Range[], placed?: ReadonlyMap<number, bigint>): Subscribe {
		if (hasRanges(this.version)) msg.ranges = toWireRanges(ranges, placed);
		return msg;
	}

	// `msg` with its lite-07 ranges widened until they fit, as the Rust `pipeline` does: the union of
	// a relay's readers' ranges need not fit one message though each reader's does.
	async #fitted(msg: Subscribe): Promise<Subscribe> {
		if (!msg.ranges || !hasRanges(this.version)) return msg;
		const fields = await this.#subscribeFields(msg, msg);
		msg.ranges = [...Fit.fit(msg.ranges, [], [], Fit.budget(fields, 0n, msg.ranges.length)).ranges];
		return msg;
	}

	// The bytes a SUBSCRIBE like `msg` under `terms` takes besides its ranges, at the widest id,
	// measured with the smallest range, since it carries at least one. Mirrors the Rust
	// `subscribe_fields`.
	async #subscribeFields(
		msg: Subscribe,
		terms: { priority: number; order?: track.Order; maxDelay: number | null },
	): Promise<number> {
		const widest = new Subscribe({
			...msg,
			priority: terms.priority,
			order: terms.order,
			maxDelay: terms.maxDelay,
			id: (1n << 64n) - 1n,
			ranges: [{}],
		});
		try {
			return (await Writer.collect(this.version, (w) => widest.encode(w, this.version))).byteLength;
		} catch {
			// One that can't go out leaves no room, and fails as it would have.
			return Number.POSITIVE_INFINITY;
		}
	}

	// Register a subscription's accepted copy, asking for what it `asked`, so incoming groups and
	// datagrams find it.
	#register(
		id: bigint,
		msg: Subscribe,
		asked: Asked,
		producer: track.Producer,
		framing: { compress: boolean; timescale: number; scale: Time.Timescale | undefined },
		state: SubscribeSetup,
	): SubscribeEntry {
		hooks.receiveTrack(producer, {
			resolvesStart: resolvesStart(this.version),
			fillsFromStart: fillsFromStart(this.version),
		});
		// A new upstream subscription: stale runs an earlier one reported were judged under other terms.
		hooks.supersedeStale(producer);
		// Lite-07 says where the live feed is, and which group is the oldest, as it answers each range.
		if (hasRanges(this.version)) hooks.awaitEdge(producer);
		if (!hasRanges(this.version)) {
			hooks.dropAnchors(producer);
			// A wire without ranges starts a time anchor at the first group at or after it, so its
			// readers do too, rather than at an earlier group the copy happens to hold.
			hooks.startsAtKeys(producer);
		}
		// Lite-06+ resolves where the feed starts only with SUBSCRIBE_START, so a relay serving
		// this copy holds its first group until the answer arrives.
		if (resolvesStart(this.version) && !hasRanges(this.version))
			hooks.startTrack(producer, {
				requested: msg.startGroup,
				...(msg.endGroup !== undefined && { bounded: !asked.ranges.some(isLive) }),
			});
		// Lite-07 names every start, so the copy and its tail wait for the wire rather than a grace.
		if (hasSkip(this.version)) hooks.proveTrack(producer);
		// Nothing is wrong with the route, so it is asked again, as a tail that lost its proof leaves
		// it. A fill on its way may owe a reader groups below an end that settled, so none ends cleanly.
		const share = hasSkip(this.version)
			? this.#proofs.open(() => {
					const cause = "subscription holds too many runs to prove";
					console.warn(`subscribe ended: broadcast=${msg.broadcast} track=${producer.name} error=${cause}`);
					hooks.cutTrack(producer, new StreamError(StreamCode.Cancel, { message: cause }));
				})
			: undefined;
		const live = new LiveRanges(this.version, msg.ranges ?? []);
		const entry: SubscribeEntry = {
			track: producer,
			meta: msg.meta,
			dropBudget: msg.maxDelay ?? undefined,
			staleCap: hasRanges(this.version) || msg.endGroup === undefined ? undefined : msg.endGroup + 1n,
			...framing,
			// Before lite-07, the effective max delay is the stopgap grace: the wrong clock (it
			// bounds presentation-time drift), but it is how long the subscriber was willing to wait
			// for a late group anyway, and no longer than the publisher keeps one fresh.
			tail: new Tail({
				grace: () => (hasSkip(this.version) ? undefined : hooks.tailGrace(producer)),
				proven: hasSkip(this.version),
				count: share?.count(),
			}),
			share,
			feedEnded: hasTrackStream(this.version) ? new Once<"ended">() : undefined,
			requested: msg.startGroup,
			legacyBounded: msg.endGroup !== undefined && !asked.ranges.some(isLive),
			legacyLive: asked.ranges.some(isLive),
			floor: msg.startGroup,
			asked: [...asked.ranges],
			askedPlaced: asked.placed,
			live,
			starts: new Map(),
			startsChanged: new Signal(0),
			sent: 0,
			stream: { kind: "setup" },
			fillIds: new Set(),
			probeIds: new Set(),
			askedAt: new Map(),
			withdrawn: new Set(),
			doubts: new Doubts(),
			fillGroups: [],
			fillsChanged: new Signal(0),
			broadcast: msg.broadcast,
			consumedId: state.consumedId,
		};
		if (hasRanges(this.version)) this.#declareFeed(entry);
		if (hasDatagrams(this.version) && !hasDatagramTracks(this.version) && state.consumer && state.legacyKey) {
			const info = { priority: producer.priority, timescale: framing.scale };
			const pending = this.#legacyRequests.get(state.legacyKey);
			const request = pending?.closed.peek() === undefined ? pending : undefined;
			this.#legacyRequests.delete(state.legacyKey);
			const datagrams = request
				? request.accept(info)
				: wireOf(state.consumer).createDatagrams(producer.name, info, false);
			// Undefined while a live datagram track already holds the name: serve the stream track alone.
			if (datagrams) {
				entry.datagrams = { producer: datagrams, timescale: framing.scale };
				entry.legacyKey = state.legacyKey;
				this.#datagrams.set(id, entry.datagrams);
				this.#legacyDatagrams.set(state.legacyKey, entry.datagrams);
				let held: track.Subscriber | undefined;
				const sync = () => {
					const priority = datagrams.priority.peek();
					if (priority === undefined) {
						held?.close();
						held = undefined;
					} else if (held) {
						held.update(latestAt(priority));
					} else {
						held = producer.subscribe(latestAt(priority));
					}
				};
				const dispose = datagrams.priority.subscribe(sync);
				sync();
				entry.datagramDemand = () => {
					dispose();
					held?.close();
				};
			}
		}

		// Before any group of it reaches a reader, its publisher may judge one too old under any
		// live join it asked.
		hooks.judgeUnder(producer, narrowest(entry.live));
		this.#subscribes.set(id, entry);
		state.producer = producer;
		return entry;
	}

	// Open the subscribe stream and write the SUBSCRIBE on it.
	async #sendSubscribe(state: SubscribeSetup, msg: Subscribe, deadline: Deadline): Promise<Stream> {
		// Giving up leaves the line, so the next open takes the stream this one was waiting for.
		const signal = state.cancel.signal;
		// A lite-07 TRACK stays open until this answers, so it may hold the credit this waits for.
		const opening = Stream.tryOpen(this.#quic, {
			version: this.version,
			signal,
			stall: keepsSubscribeOpen(this.version),
		}).then((opened) => {
			if (!opened) throw signal.reason;
			return opened;
		});
		const stream = await deadline.open(opening);
		state.stream = stream;
		// Setup was given up as the open handed over its stream: the late-setup handler resets
		// the stream, so don't send a SUBSCRIBE on it first.
		signal.throwIfAborted();
		await stream.writer.u53(StreamId.Subscribe);
		await msg.encode(stream.writer, this.version);
		return stream;
	}

	// Opens a TRACK stream and reads the single TRACK_INFO. Lite-05+ only. The stream
	// stays open, as interest in the track, until the caller closes it. `undefined` when the
	// publisher resets it with the not-found code, having no track of the name.
	async #trackInfo(
		broadcast: Path.Valid,
		{ identity }: Pin,
		track: string,
		signal: AbortSignal | undefined,
		deadline: Deadline,
	): Promise<{ info: TrackInfo; stream: Stream } | undefined> {
		return this.#exchange(
			{ version: this.version },
			async (stream) => {
				await stream.writer.u53(StreamId.Track);
				await new TrackMessage(broadcast, track, identity).encode(stream.writer, this.version);
				let info: TrackInfo;
				try {
					info = await TrackInfo.decode(stream.reader, this.version);
				} catch (err) {
					// The reader decoded the peer's reset into its stream code, the wire's answer.
					if (!(err instanceof StreamError && err.code === StreamCode.NotFound && !signal?.aborted))
						throw err;
					stream.close();
					return undefined;
				}
				return { info, stream };
			},
			signal,
			deadline,
		);
	}

	// Opens a stream and runs a request/response exchange on it, resetting the stream if `run`
	// fails. Subscriber.close() or `signal` also resets it while `run` is pending, so a peer that
	// never answers cannot hold it open, and a stream that opens after either is reset at once.
	async #exchange<T>(
		options: OpenOptions,
		run: (stream: Stream) => Promise<T>,
		signal: AbortSignal | undefined,
		deadline: Deadline,
	): Promise<T> {
		const closed = signal ? AbortSignal.any([this.#closed.signal, signal]) : this.#closed.signal;
		closed.throwIfAborted();
		// Giving up leaves the line, so the next open takes the stream this one was waiting for.
		const opening = Stream.tryOpen(this.#quic, { ...options, signal: closed }).then((opened) => {
			if (!opened) throw closed.reason;
			return opened;
		});
		const stream = await deadline.open(opening);
		const abort = () => stream.abort(error(closed.reason));
		closed.addEventListener("abort", abort);
		try {
			closed.throwIfAborted();
			return await untilAborted(run(stream), closed);
		} catch (err) {
			closeViolation(this.#quic, err);
			stream.abort(error(err));
			throw err;
		} finally {
			closed.removeEventListener("abort", abort);
		}
	}

	// Map the wire TRACK_INFO onto the model track.Info a producer/consumer holds.
	#toModelInfo(info: TrackInfo): track.Info {
		return {
			timescale: info.timescale ?? null,
			// Publisher Max Age rides on the wire, so the local media-time budget
			// matches what the upstream advertises (relays re-serve with the same bound).
			maxAge: info.maxAge === undefined ? null : Duration.millis(info.maxAge),
			priority: info.priority,
			refresh: {
				ratio: info.refresh ?? null,
				interval: info.refreshInterval === undefined ? null : Duration.millis(info.refreshInterval),
			},
			compression: info.compress ? "deflate" : "none",
		};
	}

	// Resolve a track's immutable model info via a TRACK stream (lite-05+), for the
	// ConsumeBroadcast backing track.Consumer.info(). On older drafts there's no TRACK
	// stream, so this rejects rather than fabricating defaults. The TRACK stream stays
	// open until `hold` aborts, so the publisher keeps the track for whoever asked here;
	// aborting it before TRACK_INFO resets the stream.
	async resolveTrackInfo(
		broadcast: Path.Valid,
		track: string,
		pin: Pin = {},
		hold?: AbortSignal,
	): Promise<track.Info | undefined> {
		if (!hasTrackStream(this.version)) {
			throw new Error("track info requires moq-lite-05 or newer");
		}
		await this.#auth?.ready(broadcast, "subscribe", { signal: hold });
		hold?.throwIfAborted();
		if (this.#denied(broadcast, pin)) throw unauthorized(broadcast);
		const deadline = new Deadline();
		const answered = await deadline.wait(this.#trackInfo(broadcast, pin, track, hold, deadline));
		if (answered === undefined) return undefined;
		const { info, stream } = answered;
		if (hold && !hold.aborted) hold.addEventListener("abort", () => stream.close(), { once: true });
		else stream.close();
		return this.#toModelInfo(info);
	}

	/**
	 * Whether a `fetchGroup(key)` can deduplicate onto an active non-filling subscription for
	 * `(broadcast, consumed, track)`: true when the active subscription hasn't accounted for `key`
	 * yet (so unioning transfers at most 1 wire copy) or still caches `key` intact. False when `key`
	 * was already dropped, reset, or evicted on that subscription (must use one-shot SUBSCRIBE + FIN).
	 * A `limited` fetch takes only a group already held, since a subscription would bring all of it.
	 */
	canDeduplicateFetch(
		broadcast: Path.Valid,
		consumed: Consumed,
		track: string,
		key: bigint,
		limited: boolean,
	): boolean {
		for (const entry of this.#subscribes.values()) {
			if (
				!("fillGroup" in entry) &&
				!entry.filling &&
				// A metadata copy holds no payload a payload fetch could take.
				!entry.meta &&
				entry.broadcast === broadcast &&
				entry.consumedId === consumed.id &&
				entry.track.name === track
			) {
				// A reset waiting for its verdict still looks open, but cannot deliver the rest.
				if (hooks.producerHoldsGroup(entry.track, key, true)) {
					for (const read of entry.reading ?? []) if (read.key === key && "lost" in read) return false;
					return true;
				}
				if (limited) continue;
				const largest = entry.track.largest()?.group;
				if (largest !== undefined && key <= largest && !entry.tail.isSpent(key)) return true;
			}
		}
		return false;
	}

	// Open a one-shot bounded SUBSCRIBE + FIN for one group, for the ConsumeBroadcast backing
	// track.Consumer.fetchGroup() (lite-07).
	async fetchGroup(
		broadcast: Path.Valid,
		track: string,
		key: bigint,
		options: FetchOptions = {},
		consumed: Consumed = {},
	): Promise<netGroup.Consumer> {
		// On lite-05/06 a FIN unsubscribes, so the one-shot request would be cancelled at once.
		if (!hasRanges(this.version)) throw new StreamError(StreamCode.NotSupported);
		const { identity } = consumed;
		options.signal?.throwIfAborted();

		// Coalesce onto a still-open fetch of the same group so we don't open a second stream
		// (and re-download it); each caller reads an independent mirror.
		//
		// Reserve each caller's mirror before the fetch starts or is awaited: the fetch watches
		// demand from the start, and a fast FIN cannot discard frames before these callers
		// receive their handles. An abort closes only this caller's mirror, so the stream is
		// cancelled once the last one leaves.
		// A minted identity is an object, which JSON prints as {}, so key on its text and flag.
		const pin = identity === undefined ? null : [Identity.text(identity), Identity.isMinted(identity)];
		const frameStart = options.frameStart ?? 0;
		const { frameLimit } = options;
		const slotOf = (limit: number | null) =>
			JSON.stringify([consumed.id, broadcast, pin, track, String(key), frameStart, limit]);
		const slot = slotOf(frameLimit ?? null);
		// A fetch of the whole group brings the first frames too, but never the other way around.
		const joinable = (slot: string) => {
			const entry = this.#fetches.get(slot);
			return entry?.group.closed.peek() === undefined ? entry : undefined;
		};
		let entry = joinable(slot) ?? joinable(slotOf(null));
		let consumer: netGroup.Consumer;
		if (entry) {
			consumer = entry.group.mirror();
		} else {
			const group = new netGroup.Producer(key);
			hooks.startGroup(group, frameStart);
			consumer = group.mirror();
			const accepted = this.#runFetchSubscribe(broadcast, consumed, track, group, options);
			// Counted beside, so what waits on `accepted` sees it settle no later than before.
			this.#work.track(accepted).catch(() => {});
			entry = { group, accepted };
			this.#fetches.set(slot, entry);
			void group.closed.then(() => {
				if (this.#fetches.get(slot)?.group === group) this.#fetches.delete(slot);
			});
		}
		if (frameLimit !== undefined) hooks.capGroup(consumer, frameLimit);

		try {
			await untilAborted(entry.accepted, options.signal);
			return consumer;
		} catch (err) {
			consumer.close();
			throw err;
		}
	}

	// Lite-07: one-shot bounded SUBSCRIBE([Position(key, frame), Position(key + 1, 0))) + immediate
	// subscriber FIN alongside TRACK (1 RTT), delivering the incoming uni Group Stream directly
	// into `group`, from the frame it starts at: the first missing frame for a recovery or flight.
	// A `frameLimit` ends it at Position(key, frameLimit) instead, which the publisher closes with a
	// bare FIN. Only readers capped there read that copy, so nothing takes it for the whole group.
	async #runFetchSubscribe(
		broadcast: Path.Valid,
		consumed: Consumed,
		trackName: string,
		group: netGroup.Producer,
		{ priority = 0, frameLimit }: FetchOptions,
	): Promise<void> {
		const key = group.start;
		const refused = unauthorized(broadcast);
		const id = this.#subscribeNext++;
		const pending = Promise.withResolvers<FetchEntry | undefined>();
		this.#pending.set(id, {
			entry: pending.promise,
			waiting: 0,
			fail: (err) => {
				pending.resolve(undefined);
				hooks.abortGroup(group, err);
			},
		});
		const arrived = Promise.withResolvers<void>();
		let registered = false;
		let stream: Stream | undefined;
		try {
			while (
				(await this.#auth?.ready(broadcast, "subscribe", {
					signal: consumed.valid,
					until: () => groupUnwanted(group),
				})) === false
			) {
				if (group.closed.peek() === undefined && group.demand().wanted.peek()) continue;
				throw new StreamError(StreamCode.Cancel, { message: "cancel" });
			}
			const disposeGrant = changes(this.#grant)?.subscribe(() => {
				if (this.#denied(broadcast, consumed)) hooks.abortGroup(group, refused);
			});
			void group.closed.then(() => disposeGrant?.());
			if (this.#denied(broadcast, consumed)) throw refused;

			const { identity, valid } = consumed;
			const cancel = new AbortController();
			void group.closed.then((err) => cancel.abort(err ?? new StreamError(StreamCode.Cancel)));
			const signal = valid ? AbortSignal.any([valid, cancel.signal]) : cancel.signal;
			const deadline = new Deadline();
			const answered = this.#trackInfo(broadcast, consumed, trackName, signal, deadline).then((answered) => {
				if (answered === undefined) throw new NotFound(`track ${trackName}`);
				return answered;
			});
			answered.then(
				({ stream: trackStream }) => trackStream.close(),
				(err: unknown) => cancel.abort(error(err)),
			);

			const ranges: WireRange[] = [
				withPolicy(
					{
						start: { absolute: key, frame: hooks.groupOffset(group) },
						end:
							frameLimit === undefined
								? { absolute: key + 1n, frame: 0 }
								: { absolute: key, frame: frameLimit },
					},
					{ priority, order: "ascending" },
				),
			];
			const msg = new Subscribe({
				id,
				broadcast,
				identity,
				track: trackName,
				priority,
				order: "ascending",
				maxDelay: null,
				startGroup: key,
				endGroup: key,
				ranges,
			});

			const openSub = this.#exchange(
				{ sendOrder: sendOrder({ priority }), version: this.version },
				async (opened) => {
					const bytes = await Writer.collect(this.version, async (w) => {
						await w.u53(StreamId.Subscribe);
						await msg.encode(w, this.version);
					});
					await opened.writer.write(bytes);
					opened.writer.close();
					return opened;
				},
				signal,
				deadline,
			);
			const setup = deadline.wait(Promise.all([openSub, answered]));
			let info: TrackInfo;
			try {
				const [opened, infoRes] = await untilAbandoned(group, setup);
				stream = opened;
				info = infoRes.info;
			} catch (err: unknown) {
				cancel.abort(error(err));
				void openSub.then(
					(opened) => opened.abort(error(err)),
					() => void 0,
				);
				throw err;
			}

			hooks.bindGroupCompression(group, info.compress);
			const target: FetchTarget = {
				producer: group,
				taken: false,
				arrived: () => arrived.resolve(),
			};
			const entry: FetchEntry = {
				compress: info.compress,
				timescale: wireTimescale(this.version, info.timescale) ?? 0,
				tail: new Tail({ grace: () => undefined, proven: true, only: key }),
				stream: { kind: "setup" },
				fillGroup: target,
			};
			this.#subscribes.set(id, entry);
			this.#pending.delete(id);
			pending.resolve(entry);
			registered = true;

			const responses = this.#readFetchSubscribe(stream, entry, key);
			entry.stream = { kind: "fin", responses: responses.catch(() => {}) };
			void responses.catch((err: unknown) => {
				if (!target.taken) arrived.reject(error(err));
			});
			// Keep reading control responses until settled; cleanup runs when both control and group settle.
			void responses
				.catch(() => {})
				.finally(() => {
					this.#subscribes.delete(id);
					entry.tail.close();
				});

			await untilAbandoned(group, arrived.promise);
		} catch (err: unknown) {
			const e = error(err);
			if (!registered) {
				this.#pending.delete(id);
				pending.resolve(undefined);
			}
			stream?.abort(e);
			hooks.abortGroup(group, e);
			throw e;
		}
	}

	// Read a standalone lite-07 one-shot SUBSCRIBE's responses until publisher FIN, waiting for any
	// in-flight uni Group Stream before concluding the group was not delivered.
	async #readFetchSubscribe(stream: Stream, entry: FetchEntry, key: bigint): Promise<void> {
		const target = entry.fillGroup;
		let started = false;
		let ended = false;
		let refused: Error | undefined;
		try {
			for (;;) {
				const resp = await decodeSubscribeResponseMaybe(stream.reader, this.version);
				if (!resp) break;
				if ("start" in resp) {
					if (started || resp.start.id !== 0n)
						throw new ProtocolViolation("unexpected fetch subscribe SUBSCRIBE_START");
					started = true;
					if (resp.start.start === undefined || resp.start.start > key) {
						// FIN supplies NotFound only if no explicit verdict follows START.
						entry.tail.account(key, key + 1n);
					}
				} else if ("drop" in resp || "skip" in resp || "old" in resp) {
					const { start, end } = "drop" in resp ? resp.drop : "skip" in resp ? resp.skip : resp.old;
					entry.tail.account(start, end);
					if (key >= start && key < end) {
						// A skip retracts even a stream whose reset the browser lost. A drop
						// speaks only for this subscription, and before lite-07 only named staleness.
						const stale = "old" in resp || ("drop" in resp && !hasSkip(this.version));
						if ("skip" in resp) refused ??= new StreamError(StreamCode.Skip);
						else refused ??= stale ? new StreamError(StreamCode.Old) : new NotFound(`group ${key}`);
						target.dropped ??= refused;
						if (target.taken) hooks.abortGroup(target.producer, refused);
					}
				} else if ("end" in resp) {
					if (ended) throw new ProtocolViolation("duplicate SUBSCRIBE_END");
					ended = true;
					if (resp.end.group <= key) {
						entry.tail.account(key, key + 1n);
						refused ??= new NotFound(`group ${key}`);
					}
				} else {
					throw new ProtocolViolation("unexpected fetch subscribe response");
				}
			}
			// Publisher FIN'd cleanly; wait for the uni Group Stream if not yet arrived or still reading.
			// Lite-07 names every start with no grace timer, but abandoning the fetch or closing the
			// session ends the wait so the subscription entry always cleans up.
			const stop = new Once<null>();
			const cancel = () => {
				if (stop.peek() === undefined) stop.set(null);
			};
			const unsubSession = this.#quicClosed.subscribe((closed) => {
				if (closed) cancel();
			});
			if (this.#quicClosed.peek()) cancel();
			void target.producer.closed.then(cancel, cancel);
			try {
				if (!target.taken && refused === undefined) {
					const covered = () => target.taken || entry.tail.covers(key, key + 1n);
					await entry.tail.settle(covered, stop);
				}
				if (entry.tail.reading) {
					await entry.tail.settle(() => true, stop);
				}
			} finally {
				unsubSession();
				cancel();
			}
			if (!target.taken) {
				throw refused ?? new NotFound(`group ${key}`);
			}
			if (target.lost) hooks.abortGroup(target.producer, refused ?? target.lost);
		} catch (err: unknown) {
			closeViolation(this.#quic, err);
			const e = await sessionCause(this.#quic, err);
			stream.abort(e);
			if (target.taken) hooks.abortGroup(target.producer, e);
			throw e;
		}
	}

	// Serve the received copy's misses as its request handler, until the copy closes. Each is asked
	// through a subscription (see `RangeFills`): on lite-07 the copy's own, and before it one of its
	// own per run, as the Rust serve loop's `range_fills` does.
	async #runFills(broadcast: Path.Valid, consumed: Consumed, entry: SubscribeEntry): Promise<void> {
		const requests = entry.track.requests();
		const fills = new RangeFills(entry.track, this.version, (groups, priority, maxAge) =>
			this.#recover(broadcast, consumed, entry, groups, priority, maxAge),
		);
		entry.fills = fills;
		const driving = this.#driveFills(entry, fills);
		try {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				if (!isFlight(fill)) fills.push(fill);
				else this.#fly(broadcast, consumed, entry, fill);
			}
		} finally {
			requests.close();
			fills.close();
			await driving;
		}
	}

	// Serve a flight of one group of `copy` from the frame its riders start at: on lite-07 a one-shot
	// bounded SUBSCRIBE from `Position { group, frame }` into the flight's own copy, as the Rust
	// `SubFillRun` does. Before lite-07 no request asks part of a group, and a metadata copy's flight
	// would ask payloads, so either refuses it, leaving its riders the shed.
	#fly(broadcast: Path.Valid, consumed: Consumed, copy: SubscribeEntry, fill: track.FillGroups): void {
		const key = fill.start;
		if (!hasRanges(this.version) || copy.meta) {
			fill.refuseGroups(key, key + 1n, new StreamError(StreamCode.NotSupported, { message: "no flight" }));
			fill.close();
			return;
		}
		const priority = fill.priority;
		let group: netGroup.Producer | undefined;
		try {
			group = fill.accept(key);
		} catch (err) {
			// Such as the track closing since the flight was asked: refuse this one alone, and serve on.
			fill.refuseGroups(key, key + 1n, err instanceof Error ? err : new Error(String(err)));
		} finally {
			fill.close();
		}
		if (!group) return;
		// Its riders see how it ends through the copy itself.
		const flight = this.#runFetchSubscribe(broadcast, consumed, copy.track.name, group, { priority });
		void this.#work.track(flight).catch(() => {});
	}

	// Settle `fills` as their inputs change, until the copy closes, asking what they owe through
	// `entry`'s subscription. Mirrors the Rust serve loop's `RangeFills::poll`.
	async #driveFills(entry: SubscribeEntry, fills: RangeFills): Promise<void> {
		const demand = entry.track.demand();
		let work = 0;
		while (!fills.closed) {
			// A stream still arriving on a recovery is kept only for someone reading it. The
			// finished copy can release its request handler when the last recovery ends.
			const recovering = fills.recovering;
			if (fills.poll(entry.tail, !isAbandoned(demand)) || fills.recovering !== recovering)
				entry.fillsChanged.update((revision) => revision + 1);
			await fills.changed(entry.tail, demand);
			// A pass costs every run it covers, and one write can carry a change for each of them. Once
			// passes cost enough, the next takes in everything that arrived with it.
			work += fills.size;
			if (work < FILL_WORK) continue;
			work = 0;
			await yieldNow();
		}
		entry.fillsChanged.update((revision) => revision + 1);
	}

	// Ask `asked` of `copy` on a SUBSCRIBE of their own, as the Rust `Recovery`
	// does: on lite-07 `copy`'s subscription dropped them as stale, or delivered them before and they
	// were since evicted, so it never sends them again, and before lite-07 every run is asked this
	// way. Its groups land in the copy as a subscription's do. It FINs once every group is accounted
	// for and read, and is over at the publisher's FIN in reply, refusing whatever it did not deliver.
	#recover(
		broadcast: Path.Valid,
		consumed: Consumed,
		copy: SubscribeEntry,
		asked: Run | { time: bigint; start: TimeProbe["start"] },
		priority: number,
		maxAge: number | null = null,
	): TimeProbe["recovery"] {
		const producer = copy.track;
		const id = this.#subscribeNext++;
		// Narrowed in place once the first group before lite-07 settles how far it reaches.
		const groups = "time" in asked ? { start: asked.time, end: asked.time + 1n } : { ...asked };
		// Before lite-07 the subscription proves only the keys below its start, so the range stays open
		// until the first group that arrives caps it: only upstream knows which group it still holds
		// past the run, and a relay's start may be its floor, which names no group.
		const oneStart = !hasGroupEnd(this.version);
		const oneShot = keepsSubscribeOpen(this.version);
		const policy: Policy = { priority, order: "ascending" };
		const ranges: track.Range[] = [span(groups.start, oneStart ? undefined : groups.end) ?? EMPTY];
		// A metadata copy's fill asks for headers alone too.
		const target = { name: producer.name, meta: copy.meta };
		const msg = this.#withRanges(this.#subscribeMessage(id, broadcast, consumed, target, policy, ranges), ranges);
		// Lite-07 recovery asks for exact group bounds [Position(start, 0), Position(end, 0))
		// rather than time-containment ranges.
		if (hasRanges(this.version)) {
			msg.ranges = [
				withPolicy(
					"time" in asked
						? probe(asked.time)
						: {
								start:
									maxAge === null
										? { absolute: groups.start, frame: 0 }
										: { joined: { absolute: groups.start, frame: 0, max: maxAge } },
								end: { absolute: groups.end, frame: 0 },
							},
					msg,
				),
			];
		}
		const live = new LiveRanges(this.version, msg.ranges ?? []);
		const entry: SubscribeEntry = {
			track: producer,
			meta: copy.meta,
			staleCap: undefined,
			compress: copy.compress,
			timescale: copy.timescale,
			tail: new Tail({
				grace: () => (hasSkip(this.version) ? undefined : hooks.tailGrace(producer)),
				proven: hasSkip(this.version),
				count: copy.share?.count(),
			}),
			requested: msg.startGroup,
			floor: msg.startGroup,
			asked: ranges,
			askedPlaced: new Map(),
			live,
			starts: new Map(),
			startsChanged: new Signal(0),
			sent: 0,
			// Its responses are read here, which owns this stream's end.
			stream: { kind: "setup" },
			filling: "time" in asked ? "probe" : "range",
			// Only lite-07 carries one, and no probe does.
			fillBudget:
				"time" in asked || !hasRanges(this.version)
					? Number.POSITIVE_INFINITY
					: (maxAge ?? Number.POSITIVE_INFINITY),
			feedEnded: "time" in asked ? new Once<"ended">() : undefined,
			legacyBounded: msg.endGroup !== undefined && !ranges.some(isLive),
			legacyLive: ranges.some(isLive),
			fillIds: new Set(),
			probeIds: new Set(),
			askedAt: new Map(),
			withdrawn: new Set(),
			doubts: new Doubts(),
			fillGroups: [],
			fillsChanged: new Signal(0),
		};
		const left = new AbortController();
		const signal = consumed.valid ? AbortSignal.any([consumed.valid, left.signal]) : left.signal;
		const leaving = new Promise<void>((resolve) =>
			left.signal.addEventListener("abort", () => resolve(), { once: true }),
		);
		let refused: Refused[] = [];
		const unanswered = (end: bigint) => recoveryGaps(entry.tail, refused, groups.start, end);
		// Those the fills have yet to take: each refusal is handed over once.
		let fresh: Refused[] = [];
		// TEMPORARY MIGRATION, delete at the next version cut with `Stall`, once no relay of the
		// previous release is left. That relay starts the recovery at its floor, sends the next group it
		// holds, and never accounts for the keys between: it read a SUBSCRIBE asking no max delay as a
		// 285,000-year grace, so it never asks its own upstream. Once the `Stall` grace passes with no
		// progress, what is still owed is refused for now: asked a key at a time instead, a sparse span
		// would cost a request per key.
		let stall: Stall | undefined;
		const changed = new Signal(0);
		// What the publisher gives up of the groups, accounted for in the tail. The latest verdict on a
		// group replaces any earlier one, so a peer repeating its drops grows nothing.
		const giveUp = (start: bigint, end: bigint, refusal: Refusal) => {
			stall?.restart();
			entry.tail.account(start, end);
			refused = refuseRun(refused, max(start, groups.start), min(end, groups.end), refusal);
			fresh = refuseRun(fresh, max(start, groups.start), min(end, groups.end), refusal);
			changed.update((revision) => revision + 1);
		};
		this.#subscribes.set(id, entry);
		const done = (async () => {
			let failed: Error = new StreamError(StreamCode.Cancel, { message: "recovery ended" });
			let stream: Stream | undefined;
			try {
				while ((await this.#auth?.ready(broadcast, "subscribe", { signal, until: () => leaving })) === false) {
					if (left.signal.aborted) return fresh;
				}
				if (this.#denied(broadcast, consumed)) throw unauthorized(broadcast);
				const opened = await this.#exchange(
					{ sendOrder: sendOrder({ priority }), version: this.version },
					async (stream) => {
						const bytes = await Writer.collect(this.version, async (w) => {
							await w.u53(StreamId.Subscribe);
							await msg.encode(w, this.version);
						});
						await stream.writer.write(bytes);
						// Lite-07 one-shot SUBSCRIBE + immediate FIN (1 RTT).
						if (oneShot) stream.writer.close();
						return stream;
					},
					signal,
					new Deadline(),
				);
				stream = opened;
				let fin = oneShot;
				// The update capping the open range at the first group that arrives, which goes out before
				// our FIN.
				let capping: Promise<unknown> = Promise.resolve();
				let capped = !oneStart;
				let started = false;
				const cap = () => {
					capped = true;
					const update = new SubscribeUpdate({
						priority: msg.priority,
						order: msg.order,
						maxDelay: msg.maxDelay,
						startGroup: msg.startGroup,
						endGroup: inclusiveGroupEnd(groups.end),
					});
					// A failed write means the publisher stopped reading: its responses decide the end.
					capping = Writer.collect(this.version, (w) => update.encode(w, this.version))
						.then((encoded) => opened.writer.write(encoded))
						.catch(() => undefined);
				};
				// Only a group that arrives proves one, so once started the range stops past the first;
				// what lies between is named by the publisher's drops, or given up with the grace.
				const capAtFirst = () => {
					const first = entry.tail.first;
					if (capped || !started || first === undefined || first < groups.start) return;
					if (first + 1n < groups.end) groups.end = first + 1n;
					cap();
					// TEMPORARY MIGRATION, see `stall`.
					if (!entry.tail.covers(groups.start, groups.end)) {
						stall?.close();
						stall = new Stall(entry.tail);
					}
				};
				const responses = this.#recoveryResponses(
					opened,
					entry,
					groups,
					(group) => {
						if ("time" in asked) {
							if (group !== undefined && group < asked.time) {
								// The time is inside this group, whose start is the only key owed.
								groups.start = group;
								groups.end = group + 1n;
							}
							asked.start.set({ group });
						}
						const from = group ?? groups.end;
						started = true;
						// Starting past the run answers all of it, so nothing more is asked.
						if (!capped && from >= groups.end) cap();
						capAtFirst();
					},
					giveUp,
					unanswered,
					() => fin,
					maxAge !== null,
				).finally(() => this.#endVerdicts(entry));
				// FIN once every group is accounted for and read, as a subscriber does once its tail
				// settles, and the publisher FINs in reply.
				let ended = false;
				const over = responses.then(
					() => {
						ended = true;
					},
					() => {
						ended = true;
					},
				);
				// Ends a settle still waiting once this loop leaves it.
				const stopped = new Once<null>();
				const covered = () => entry.tail.covers(groups.start, groups.end);
				try {
					while (!oneShot && !ended && !left.signal.aborted) {
						capAtFirst();
						// TEMPORARY MIGRATION, see `stall`: what is still owed once the grace passed with no
						// progress is refused for now, as this route cannot account for it.
						if (stall?.poll(entry.tail) && !covered()) {
							failed = new StreamError(StreamCode.Unroutable, { message: "recovery stalled" });
							left.abort();
							break;
						}
						if (covered()) {
							await race([entry.tail.settle(covered, stopped), over, leaving]);
							if (ended || left.signal.aborted) break;
							// The cap goes out before our FIN; a cancel, which resets a write still blocked, or
							// the publisher's end stops the wait.
							await race([capping, over, leaving]);
							if (ended || left.signal.aborted) break;
							fin = true;
							opened.writer.close();
							break;
						}
						await race([
							Signal.race(entry.tail.changed),
							over,
							leaving,
							...(stall === undefined ? [] : [stall.wake]),
						]);
					}
				} finally {
					stopped.set(null);
				}
				// After our FIN, a cancel still stops the wait for the publisher's.
				if (!ended) await race([over, leaving]);
				// Cancelled: nothing more is read, and our own reset ends the reads above.
				if (!ended) {
					opened.abort(failed);
					await over;
				} else {
					await responses;
					// The publisher FINs once done (unprompted before lite-07, or in reply to our
					// one-shot FIN on lite-07), before every uni Group Stream it opened may have
					// landed: wait for those before refusing what is left, at most the grace before
					// lite-07, whose tail has none, and a stream silent that long is given up on. A proven
					// tail waits only for what lies above the runs it forgot: below them it lost proof, so
					// that part is refused for the fill to ask again.
					const lost = () => entry.tail.lost([groups]);
					if (this.version === Version.DRAFT_05 && !started) {
						failed = new NotFound(`group ${groups.start}`);
					} else if (!covered() || entry.tail.reading) {
						const drained = new Once<null>();
						try {
							const answered = () => entry.tail.answered(groups.start, groups.end);
							await race([entry.tail.drain(answered, drained, GRACE), leaving]);
						} finally {
							drained.set(null);
						}
					}
					if (lost())
						failed = new StreamError(StreamCode.Unroutable, {
							message: "recovery tail forgot runs it still owes",
						});
					opened.close();
				}
			} catch (err) {
				closeViolation(this.#quic, err);
				failed = error(err);
				// The publisher reset its side, or reading failed: give back our side too.
				stream?.abort(failed);
			} finally {
				stall?.close();
				left.abort();
				entry.feedEnded?.set("ended");
				this.#subscribes.delete(id);
				entry.tail.close();
			}
			// What nothing accounted for is refused, as nothing more arrives on it.
			for (const gap of unanswered(groups.end)) fresh.push({ ...gap, refusal: passing(failed) });
			// Only what was not handed over while it was out.
			return fresh;
		})();
		const takeRefused = () => {
			const taken = fresh;
			fresh = [];
			return taken;
		};
		return {
			groups: () => groups,
			arrived: () => entry.tail.first !== undefined,
			done,
			takeRefused,
			changed,
			readingChanged: entry.tail.changed,
			reading: () => entry.tail.reading,
			cancel: () => left.abort(),
		};
	}

	// Read a recovery's responses to the publisher's FIN, giving up what it names it will not
	// deliver. `fin` says whether our FIN went out, which the publisher's answers, and `onStart`
	// hears where SUBSCRIBE_START says delivery starts.
	async #recoveryResponses(
		stream: Stream,
		entry: SubscribeEntry,
		groups: Run,
		onStart: (from: bigint | undefined) => void,
		giveUp: (start: bigint, end: bigint, refusal: Refusal) => void,
		unanswered: (end: bigint) => Run[],
		fin: () => boolean,
		joined: boolean,
	): Promise<void> {
		let started = false;
		let finished = false;
		// Before lite-07 START itself refuses this prefix. On lite-07 wait for explicit verdicts.
		let prefixEnd = groups.start;
		// A burst is applied together, as {@link runResponses} does.
		let verdicts: Verdict[] = [];
		const apply = (verdict: Verdict) => {
			if ("skip" in verdict) {
				// Never produced: final, as the subscription feeding the copy records it.
				const { start, end } = verdict.skip;
				entry.tail.account(start, end);
				hooks.skipTrackGroups(entry.track, start, end);
				return;
			}
			const { start, end } = "drop" in verdict ? verdict.drop : verdict.old;
			// Before lite-07 a drop only ever named staleness.
			const expired = "old" in verdict || !hasSkip(this.version);
			const cause = expired ? new StreamError(StreamCode.Old) : new NotFound(`group ${start}`);
			this.#dropped(entry, start, end, cause);
			if ("old" in verdict) {
				const from = max(start, groups.start);
				const to = min(end, groups.end);
				if (from < to) hooks.dropTrackGroups(entry.track, from, to, staleHole(verdict.old.maxAge));
			}
			giveUp(
				hasSkip(this.version) ? start : max(start, prefixEnd),
				end,
				joined && "old" in verdict ? stale(cause) : passing(cause),
			);
		};
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(stream.reader, this.version);
			if (!resp) {
				// The publisher FINs in reply to ours, or once it finished the track.
				if (fin() || finished) {
					if (hasSkip(this.version) && groups.start < prefixEnd) {
						for (const gap of unanswered(prefixEnd))
							giveUp(
								gap.start,
								gap.end,
								joined
									? stale(new StreamError(StreamCode.Old))
									: passing(new NotFound(`group ${gap.start}`)),
							);
					}
					return;
				}
				throw new ProtocolViolation("recovery subscribe ended without SUBSCRIBE_END");
			}
			if ("start" in resp) {
				// One start, for its one range.
				if (started || resp.start.id !== 0n) throw new ProtocolViolation("unexpected recovery SUBSCRIBE_START");
				started = true;
				// The copy's own feed may have ended short of it.
				const { largest } = resp.start;
				if (typeof largest === "object") hooks.reportedLargest(entry.track, largest.position, largest.ended);
				onStart(resp.start.start);
				prefixEnd = max(groups.start, min(resp.start.start ?? groups.end, groups.end));
				if (!hasSkip(this.version))
					giveUp(groups.start, prefixEnd, passing(new NotFound(`group ${groups.start}`)));
			} else if ("skip" in resp || "drop" in resp || "old" in resp) {
				verdicts.push(resp);
				if (verdictBuffered(stream.reader, this.version)) continue;
				for (const verdict of verdicts) apply(verdict);
				verdicts = [];
			} else if ("end" in resp) {
				if (finished) throw new ProtocolViolation("duplicate SUBSCRIBE_END");
				finished = true;
				// Nothing at or past the track's end will be produced. Lite-05 specified an inclusive
				// end, which @moq/net 0.1.3 to 0.1.9 sent, so its end group may still be in flight: the
				// tail settles it instead.
				const end = max(this.version === Version.DRAFT_05 ? resp.end.group + 1n : resp.end.group, groups.start);
				giveUp(end, groups.end, dropped(new NotFound(`group ${end}`)));
			} else {
				throw new ProtocolViolation("unexpected recovery subscribe response");
			}
		}
	}

	// Start reading the subscribe stream's responses; see `runResponses`.
	#read(stream: Stream, entry: SubscribeEntry): Promise<void> {
		const responses = this.runResponses(stream, entry).finally(() => this.#endVerdicts(entry));
		entry.stream = { kind: "reading", responses: responses.catch(() => {}) };
		return responses;
	}

	// Reads the subscribe stream's responses until FIN, recording the range the tail is
	// accounted against: SUBSCRIBE_START/END/DROP on lite-05+, and any SUBSCRIBE_DROP after the
	// OK before then, where the FIN itself ends the track. Reading to the FIN, rather than
	// awaiting it, matters: a pull-driven transport stream closes only on a read.
	// SUBSCRIBE_END declares the track's end right away, so a consumer learns it before the
	// last groups arrive. The publisher must declare the end before FIN unless we cancelled
	// locally; resets and malformed responses reject.
	private async runResponses(stream: Stream, entry: SubscribeEntry): Promise<void> {
		let observed: Sorted<bigint, bigint> | undefined;
		// A lite-07 burst's verdicts, applied together: each one wakes every reader waiting in its range.
		let verdicts: Verdict[] = [];
		for (;;) {
			const resp = await decodeSubscribeResponseMaybe(stream.reader, this.version);
			// The publisher answered, so its demand stands on the subscription from here.
			if (entry.unanswered) {
				entry.unanswered.held.close();
				entry.unanswered.answered.abort();
				entry.unanswered = undefined;
			}
			if (!resp) {
				// Before lite-05 the FIN is the track's only end.
				if (!hasTrackStream(this.version)) {
					// Our side never FINs there, so the stream is still being read.
					if (entry.stream.kind === "reading")
						entry.stream = { kind: "finished", responses: entry.stream.responses };
					return;
				}
				if (entry.end === undefined && hooks.trackReleased(entry.track).peek() === undefined)
					throw new ProtocolViolation("subscribe stream ended without SUBSCRIBE_END");
				return;
			}
			if (hasSkip(this.version) && ("drop" in resp || "old" in resp || "skip" in resp)) {
				verdicts.push(resp);
				if (verdictBuffered(stream.reader, this.version)) continue;
				for (const verdict of verdicts) {
					if (!("skip" in verdict)) this.#applyDrop(entry, verdict);
					// Once its tail is accounted for, this feed no longer owns the copy's placement.
					else if (!entry.feedEnded?.peek()) this.#skipped(entry, verdict.skip.start, verdict.skip.end);
				}
				verdicts = [];
				continue;
			}
			// Once its tail is accounted for, this feed no longer owns the copy's placement.
			if (entry.feedEnded?.peek()) continue;

			if ("ok" in resp) throw new ProtocolViolation("duplicate SUBSCRIBE_OK");
			if ("start" in resp) {
				if (hasRanges(this.version)) {
					this.#started(entry, resp.start);
					const { id, largest } = resp.start;
					if (typeof largest === "object" && entry.live.get(id)) {
						const group = largest.position.group;
						observed ??= new Sorted(
							(key) => key,
							(a, b) => (a < b ? -1 : a > b ? 1 : 0),
						);
						if (observed.floor(group) !== group) observed.insert(group);
					}
					// The rest of a burst already here is recorded before applying it once.
					if (!startBuffered(stream.reader, this.version)) {
						this.#applyStarts(entry, observed);
						observed = undefined;
					}
				} else {
					// Before lite-07 the one start answers the subscription, and says the feed is live.
					if (entry.start !== undefined) throw new ProtocolViolation("duplicate SUBSCRIBE_START");
					const start = resp.start.start;
					entry.start = start ?? null;
					// A tail waits for SUBSCRIBE_START to say where delivery starts.
					entry.tail.touch();
					// It names none of the groups below that the max age left out, so a reader within it
					// would wait on them, while a wider one may still be brought them. Mirrors the Rust
					// `Producer::start_limited`.
					const limited = resolvesStart(this.version) && entry.dropBudget !== undefined;
					hooks.startTrack(entry.track, {
						start: entry.start,
						requested: entry.requested,
						limited,
						bounded: entry.legacyBounded,
						live: entry.legacyLive,
						restated: entry.restated,
					});
					if (limited && start !== undefined)
						hooks.dropTrackGroups(
							entry.track,
							entry.requested ?? 0n,
							start,
							staleHole(entry.dropBudget as number, entry.staleCap),
						);
					// The groups the SUBSCRIBE asked for below it are not waited for, whatever the
					// demand asks later. One that still arrives is delivered.
					if (entry.requested !== undefined && start !== undefined)
						entry.tail.account(entry.requested, start);
				}
			} else if ("end" in resp) {
				if (entry.end !== undefined) throw new ProtocolViolation("duplicate SUBSCRIBE_END");
				entry.end = resp.end.group;
				// A local close can win the race with the response; there is nothing left to end.
				if (hooks.trackReleased(entry.track).peek() !== undefined) continue;
				try {
					// Lower groups may still be on the wire behind a higher one, so readers hold
					// at a hole below the end until the tail settles.
					hooks.endTrack(entry.track, { group: entry.end, frame: 0 });
				} catch (err) {
					// lite-05 specified an inclusive end, and @moq/net 0.1.3 to 0.1.9 sent one, so
					// there an end below a received group only costs the early boundary: the FIN
					// still finishes the track. Later drafts made it exclusive.
					if (this.version !== Version.DRAFT_05) {
						throw new ProtocolViolation(`invalid SUBSCRIBE_END: ${reason(error(err))}`);
					}
					console.warn(`invalid SUBSCRIBE_END: ${reason(error(err))}`);
				}
				// Lite-07 keeps the stream open past SUBSCRIBE_END: FIN once the tail settles,
				// and the publisher's FIN in reply ends this loop.
				if (keepsSubscribeOpen(this.version)) void this.#finishTail(stream, entry).catch(() => {});
			} else if ("drop" in resp) {
				const { start, end } = resp.drop;
				entry.tail.account(start, end);
				if (hasTrackStream(this.version)) {
					for (const writer of entry.writers ?? []) {
						if (start <= writer.start && writer.start < end) hooks.abortGroup(writer, new LegacyDrop());
					}
					if (entry.dropBudget !== undefined) {
						hooks.dropTrackGroups(entry.track, start, end, staleHole(entry.dropBudget, entry.staleCap));
						continue;
					}
					for (const gap of runGaps(hooks.fillsOwe(entry.track, start, end), start, end))
						hooks.legacyGap(entry.track, gap.start, gap.end);
				} else hooks.dropTrackGroups(entry.track, start, end, { reason: "old" });
				entry.fills?.refuse(start, end, stale(new StreamError(StreamCode.Old)));
			}
		}
	}

	// Lite-07: the publisher will not deliver groups on this subscription.
	#applyDrop(entry: SubscribeEntry, resp: Dropped): void {
		const { start, end } = "drop" in resp ? resp.drop : resp.old;
		// A reset releases our FIN, but its verdict may still precede the publisher's FIN.
		// Abort our copy before recording OLD: the track preserves other arriving copies.
		this.#dropped(entry, start, end, new StreamError("old" in resp ? StreamCode.Old : StreamCode.Cancel));
		// Once its tail is accounted for, this feed no longer owns the copy's placement.
		if (entry.feedEnded?.peek()) return;
		if ("drop" in resp) {
			hooks.loseTrackGroups(entry.track, start, end);
			entry.fills?.refuse(start, end, scoped(new NotFound(`group ${start}`)));
			return;
		}
		// Stale, recorded under the max age it names it judged under: a reader wider than that does
		// not settle on it, and asks for the group with a request of its own. That holds for a group a
		// fill asked for too: its recovery ends with that fill's readers, and left unrecorded the group
		// would look owed by this feed. Mirrors the Rust `ServeLoop::apply_response`.
		hooks.dropTrackGroups(entry.track, start, end, staleHole(resp.old.maxAge));
		entry.fills?.refuse(start, end, stale(new StreamError(StreamCode.Old)));
	}

	// Lite-07: record where one range starts, from its SUBSCRIBE_START, along with what the publisher
	// knows of the live edge, which `#applyStarts` then applies. A range following the live edge is
	// answered with where the edge is. Mirrors the Rust `ServeLoop::record_start`.
	#started(entry: SubscribeEntry, msg: SubscribeStart): void {
		const { id, start, largest } = msg;
		const range = entry.live.get(id);
		const unknown = largest === "unknown" && range !== undefined && followsLive(range);
		if (!entry.live.assigned(id) || entry.starts.has(id) || unknown)
			throw new ProtocolViolation(`unexpected SUBSCRIBE_START: ${id}`);
		// Recorded whole, so a relay answers its own readers that the group ended.
		if (typeof largest === "object") hooks.reportedLargest(entry.track, largest.position, largest.ended);
		if (largest !== "unknown") hooks.answerEdge(entry.track);
		// One retired since is owed nothing.
		if (range) {
			entry.starts.set(id, start);
			if (!entry.fillIds.has(id) && !entry.probeIds.has(id)) entry.answered = max(entry.answered ?? id, id);
			entry.startsChanged.update((revision) => revision + 1);
			// A fill's range starting past where it asked skips groups it will not deliver.
			const asked = entry.fillIds.has(id) ? fillRun(range) : undefined;
			if (asked) {
				const skipped = max(asked.start, min(start ?? asked.end, asked.end));
				// Older peers can raise a Joined start to the subscription's delivery floor.
				if (asked.start < skipped && range.start?.joined?.max != null)
					entry.fills?.refuse(asked.start, skipped, stale(new StreamError(StreamCode.Old)));
				else entry.fills?.skip(asked, asked.start, skipped);
			}
		}
	}

	// Apply the lite-07 SUBSCRIBE_STARTs `#started` recorded to what every range shares: where the
	// feed starts, the tail, and the starts the copy's readers resolve against. Once per burst, since
	// each pass walks every range, so one per START would cost the square of the ranges. Mirrors the
	// Rust `ServeLoop::apply_starts`.
	#applyStarts(entry: SubscribeEntry, observed: Sorted<bigint, bigint> | undefined): void {
		// The lowest start any range reported is the first group served; none leaves nothing owed.
		let lowest: bigint | null = null;
		for (const at of entry.starts.values()) if (at !== undefined && (lowest === null || at < lowest)) lowest = at;
		entry.start = lowest;
		// The tail judges what is owed again.
		entry.tail.touch();
		this.#reportStarts(entry);
		this.#declareFeed(entry, observed);
	}

	// The publisher never produced `[start, end)`, as a SUBSCRIBE_SKIP says, so nothing is
	// waited for and no reader ends. A skip replaces any drop of the same groups; a reader a drop
	// already ended stays ended.
	#skipped(entry: SubscribeEntry, start: bigint, end: bigint): void {
		entry.tail.account(start, end);
		// A fill owing them is answered: the source never had them.
		entry.fills?.refuse(start, end, passing(new NotFound(`group ${start}`)));
		// A group that arrived was produced after all, so the skip contradicts it: it keeps the
		// group, and the session goes on, since the draft requires no more.
		const [cached] = hooks.skipTrackGroups(entry.track, start, end);
		if (cached) {
			console.warn(
				`protocol error: SUBSCRIBE_SKIP skips [${start}, ${end}), which holds group ${cached.start}, which arrived; keeping it`,
			);
		}
	}

	// Settle a lite-07 tail past SUBSCRIBE_END, then FIN. An update sent meanwhile asks for more,
	// which waits a fresh grace rather than one that may have passed while a stream was read.
	async #finishTail(stream: Stream, entry: SubscribeEntry): Promise<void> {
		for (;;) {
			const sent = entry.sent;
			try {
				await this.#settleTail(entry);
			} catch (err: unknown) {
				// The tail lost its proof: this subscription cannot prove the track's end, so the copy ends
				// with the error for a fresh one to resume, as the Rust subscriber gives it back.
				const e = error(err);
				hooks.abortTrack(entry.track, e);
				stream.abort(e);
				return;
			}
			if (hooks.trackReleased(entry.track).peek() !== undefined) return;
			if (entry.sent !== sent || !this.#covered(entry)) continue;
			// A bounded reader may widen its window after draining it. FIN would
			// retire the update stream before it could ask for the remaining groups.
			const cap = capOf(entry.live);
			if (cap !== undefined && entry.end !== undefined && cap < entry.end) {
				await Signal.race(entry.tail.changed, hooks.trackReleased(entry.track));
				continue;
			}
			// The copy's own tail settles with the subscription's, which its readers wait on, whatever
			// fill is still out.
			if (entry.stream.kind !== "reading") return;
			this.#fin(stream, entry);
			hooks.settleTail(entry.track);
			entry.fills?.finishFeed();
			entry.feedEnded?.set("ended");
			return;
		}
	}

	// FIN our side once, acknowledging a settled tail without cancelling the publisher's half.
	#fin(stream: Stream, entry: SubscribeEntry): void {
		if (entry.stream.kind !== "reading") return;
		entry.stream = { kind: "fin", responses: entry.stream.responses };
		stream.writer.close();
	}

	// Wait for the group streams the publisher still owes once it has ended the subscription.
	//
	// Received headers and SUBSCRIBE_DROP account for the range. An unaccounted
	// key, such as a lost datagram, still waits out the grace. Streams whose
	// headers arrived keep reading until their own FIN or reset, or, with a grace, until they go
	// quiet for it: a browser can lose a stream's reset.
	//
	// A lite-07 tail that forgot runs it still owes can never settle, so it throws
	// {@link StreamCode.Cancel} instead: only this subscription forgot, so the same route may still
	// serve the rest on a fresh one. {@link StreamCode.Unroutable} would leave the readers waiting for
	// a route change that a relay with one route never sees. Mirrors the Rust `lost_proof`.
	async #settleTail(entry: SubscribeEntry): Promise<void> {
		const { tail, track } = entry;
		await tail.drain(() => this.#covered(entry) || this.#lost(entry), hooks.trackReleased(track));
		if (this.#lost(entry)) {
			throw new StreamError(StreamCode.Cancel, { message: "subscription tail forgot runs it still owes" });
		}
	}

	// Whether a lite-07 tail lost the proof for what it is owed (see `Tail.lost`).
	#lost(entry: SubscribeEntry): boolean {
		const owed = hasRanges(this.version) ? this.#owed(entry) : undefined;
		return owed !== undefined && entry.tail.lost(owed);
	}

	// The groups a lite-07 subscription the publisher ended is owed, or undefined while nothing
	// says yet. Lite-07 answers each range with its own SUBSCRIBE_START, even once the track ended,
	// unless nothing was asked below the end. Each range the publisher holds is then owed from the
	// start its SUBSCRIBE_START named, which accounts for a skipped prefix and resolves a live join
	// or a time start; one whose SUBSCRIBE_START is still on its way owes what nothing says yet.
	#owed(entry: SubscribeEntry): { start: bigint; end: bigint }[] | undefined {
		if (entry.end === undefined) return undefined;
		const held = wireHeld(hooks.requested(entry.track).peek() ?? {});
		const ranges = placedAsTimes(held.ranges, held.placed);
		const end = min(entry.end, wireSpan(ranges).end ?? entry.end);
		if (entry.start === undefined) return end > (rangesStart(ranges) ?? 0n) ? undefined : [];
		const owed: track.Range[] = [];
		for (const [id, range] of entry.live.entries()) {
			if (!entry.starts.has(id)) return undefined;
			const at = entry.starts.get(id);
			if (at === undefined) continue;
			const model = requestedRange(range);
			owed.push({ ...model, start: at });
		}
		// Each starts at the group its publisher reported starting it at.
		return new Window(owed, entry.track.largest()?.group, AT_KEYS).runs(0n, end);
	}

	// Whether the groups received and dropped account for every group the demand is owed once
	// the publisher ended the subscription.
	#covered(entry: SubscribeEntry): boolean {
		// Without SUBSCRIBE_END (older drafts) nothing says which groups are owed.
		if (entry.end === undefined) return false;
		const held = wireHeld(hooks.requested(entry.track).peek() ?? {});
		const ranges = placedAsTimes(held.ranges, held.placed);
		const end = min(entry.end, wireSpan(ranges).end ?? entry.end);
		const floor = rangesStart(ranges);
		if (hasRanges(this.version)) {
			return this.#owed(entry)?.every((run) => entry.tail.covers(run.start, run.end)) ?? false;
		}
		// Without SUBSCRIBE_START the publisher served no group at all. Otherwise each group is owed
		// from the floor the demand last asked for, or where SUBSCRIBE_START resolved a live-edge one,
		// but never below that START: nothing answers an update, and the publisher applies none once it
		// has sent its FIN, so a floor an update lowered may never have reached it. The groups the
		// SUBSCRIBE asked for below its SUBSCRIBE_START were accounted for when it arrived.
		if (entry.start === undefined || entry.start === null) return true;
		const window = new Window(ranges, entry.track.largest()?.group);
		const from = max(floor ?? entry.start, entry.start);
		return window.runs(from, end).every((run) => entry.tail.covers(run.start, run.end));
	}

	/**
	 * Send SUBSCRIBE_UPDATE messages whenever the track's aggregate subscription changes.
	 *
	 * Resolves cleanly when the stream or track closes, or a write fails, so the caller can include
	 * this in a race without leaving a dangling pending write that would
	 * become an unhandled rejection if the user calls update after close.
	 *
	 * Peeks the signal at the top of every iteration so that updates which landed
	 * before SubscribeOk arrived (or between iterations, before .next() registered
	 * its listener) aren't lost.
	 */
	async #runSubscriptionUpdates(
		id: bigint,
		broadcast: Path.Valid,
		entry: SubscribeEntry,
		msg: Subscribe,
		stream: Stream,
	): Promise<void> {
		const track = entry.track;
		// A reset stops updates too; the responses decide how the track ends.
		const stopped: Promise<null> = race([
			hooks.trackReleased(track),
			stream.reader.closed,
			...(entry.feedEnded ? [entry.feedEnded] : []),
		]).then(
			() => null,
			() => null,
		);
		let lastSent: track.Subscription = { ranges: entry.asked };
		if (entry.askedPlaced.size > 0) lastSent.placed = entry.askedPlaced;

		// The wanted group is subscription state: an update announces each new one past our
		// largest, and every later update restates it. Requests asking for the same group
		// coalesce into that one update.
		let sentWanted: bigint | undefined;
		// What the fills asked with the last update, and the priority it carried.
		let sentFills: Run[] = [];
		let sentFillOrder: track.Order | undefined;
		let sentFillMaxDelay: number | null | undefined;
		let sentPriority = msg.priority;
		// The time starts the readers waited on as the last update went out.
		let sentAsks: bigint[] = [];
		// The retractions of what placed them by then: each has the ones still waiting asked again.
		const retractions = hooks.retractions(track);
		let sentRetractions = retractions.peek();
		// The terms the publisher last heard; an update restating them tells it nothing.
		let live = new SubscribeUpdate({
			priority: msg.priority,
			order: msg.order,
			maxDelay: msg.maxDelay,
			startGroup: msg.startGroup,
			endGroup: msg.endGroup,
			startFrame: msg.startFrame,
			endFrame: msg.endFrame,
		});
		// Reading `asked` marks the request sent, so the loop watches `pending` and reads `asked` only
		// once it lets the request go.
		const asked = hooks.demandAsked(track.demand());
		const pending = hooks.demandPending(track.demand());
		// A newer wanted group held back, and the Range ID next assigned once the update that saw it
		// was edited: the live joins below it answer before that request goes out, so later joins
		// don't hold it. Each request keeps its own cutoff.
		let held: { wanted: bigint; before: bigint } | undefined;
		const edge = hooks.producerLargest(track);
		while (entry.stream.kind === "reading") {
			const largest = edge.peek()?.group;
			const wanted = pending.peek();
			const fresh =
				hasRefresh(this.version) && largest !== undefined && wanted !== undefined && wanted > largest
					? wanted
					: undefined;
			const newer = fresh !== undefined && fresh !== sentWanted ? fresh : undefined;
			if (held !== undefined && held.wanted !== newer) held = undefined;
			// One already sent, or none: reading it settles a request coalesced into it.
			if (newer === undefined && wanted !== undefined && largest !== undefined) asked.peek();
			// A new request waits on the live joins out when it was first seen, so the joiners read the
			// cached group before the fresh one. Mirrors the Rust serve loop. Until the update below
			// marks where those joins end, it counts as due.
			let refresh = held !== undefined && joining(entry, held.before) ? undefined : newer;
			// Lite-07 asks upstream to place each time start the readers wait on.
			const asks = hasRanges(this.version) ? hooks.requested(track).asks() : [];
			const retracted = retractions.peek();
			// Lite-07 asks the held fills' groups through the same subscription, each at the fills' own
			// priority and order; a wire before it carries one policy, the demand's or the more urgent
			// fills'.
			const fills = entry.fills?.ask;
			const fillGroups = fills?.groups ?? [];
			// Demand leaving while fills are out, as when only fetches apart from it still read the copy,
			// keeps what it last asked until they are answered, rather than retire the live feed's ranges
			// under a subscription that still runs. Mirrors the Rust `begin_subscription`.
			const current =
				hooks.requested(track).peek() ??
				(hasRanges(this.version) && fillGroups.length > 0 ? lastSent : undefined);
			const demandPolicy = rangesPolicy(current === undefined ? [] : wireHeld(current).ranges);
			const priority = Math.max(demandPolicy.priority, fills?.priority ?? -128);
			if (
				current === undefined ||
				(refresh === undefined &&
					priority === sentPriority &&
					sameList(fillGroups, sentFills, sameRun) &&
					(fillGroups.length === 0 || fills?.order === sentFillOrder) &&
					(fillGroups.length === 0 || fills?.maxDelay === sentFillMaxDelay) &&
					sameList(asks, sentAsks) &&
					retracted === sentRetractions &&
					this.#sameSubscription(current, lastSent))
			) {
				// Each wake releases the quiet signals too, including when termination wins.
				const next = await race([
					Signal.race(
						hooks.requested(track),
						retractions,
						pending,
						edge,
						entry.fillsChanged,
						entry.startsChanged,
					),
					stopped,
				]);
				if (next === null) return;
				continue;
			}

			// Demand collapsing to nothing is refused the same way an initial empty
			// request is: the error closes the track, so every local subscriber sees it.
			const { ranges, placed } = wireHeld(current);
			if (ranges.length === 0) throw new Error(EMPTY_RANGE);
			// A wire before lite-07 narrows a placed join to a start at its group.
			const times = placedAsTimes(ranges, placed);
			const span = wireSpan(times);

			// Changed ranges owe groups nobody asked for until now: below a lowered floor, or
			// between ranges a widening joins while keeping the floor. Each gap they reach waits
			// a fresh grace, which only delays giving up on one still owed.
			const start = rangesStart(times);
			const last = wireHeld(lastSent);
			if (!sameRanges(ranges, last.ranges) || !samePlaced(placed, last.placed))
				entry.tail.demand(start ?? entry.start ?? 0n, UNBOUNDED);

			// Lite-07 edits the live ranges: a range already live keeps its Range ID, and where it
			// started. The retired ones owe nothing more.
			let edit: { remove: bigint[]; add: WireRange[]; retune: [bigint, Retune][] } | undefined;
			if (hasRanges(this.version)) {
				// The demand's ranges and the fills' groups, widened together until they fit. The fills
				// keep their exact ask, so what they ask next is compared with that, not the wire.
				const demanded = toWireRanges(ranges, placed);
				const fields = await this.#subscribeFields(msg, {
					priority,
					order: demandPolicy.order,
					maxDelay: maxAge(ranges),
				});
				if (entry.stream.kind !== "reading") return;
				const budget = Fit.budget(fields, entry.live.next(), demanded.length + asks.length + fillGroups.length);
				const fitted = Fit.fit(
					demanded,
					fillGroups,
					entry.fills?.avoid() ?? [],
					budget,
					fills?.maxDelay ?? undefined,
				);
				// A fill's range starting past its run speaks only while that run is asked whole.
				entry.fills?.retireSkipped(fitted.fills);
				// Each fill's range is its own, at the fills' priority and order, so the demand's ranges
				// keep theirs. Mirrors the Rust `FillAsk::wire`.
				const fillPolicy = { priority: fills?.priority ?? 0, order: fills?.order ?? "ascending" };
				const fillMaxDelay = fills?.maxDelay;
				const fillRanges: WireRange[] = fitted.fills.map((run) =>
					withPolicy(
						{
							start:
								fillMaxDelay === undefined || fillMaxDelay === null
									? { absolute: run.start }
									: { joined: { absolute: run.start, frame: 0, max: fillMaxDelay } },
							end: { absolute: run.end },
						},
						fillPolicy,
					),
				);
				if (withdraw(entry) || retracted !== sentRetractions) this.#reportStarts(entry);
				// The probes the readers' asks need, as many as fit beside the rest: those left out go
				// once an answer lets the readers waiting on others go. Each asks on behalf of the
				// demand's readers, at what the demand asks as a whole.
				const asked = probes(asks, fitted.ranges, entry).map((probe) => withPolicy(probe, demandPolicy));
				const probed = Fit.fitAfter(budget, [...fitted.ranges, ...fillRanges], asked);
				// The demand's ranges, then the probes, then the fills'.
				const kindOf = (id: bigint): RangeKind => {
					if (entry.fillIds.has(id)) return "fill";
					if (!entry.probeIds.has(id)) return "demand";
					return entry.withdrawn.has(id) ? "withdrawn" : "probe";
				};
				const assigned = entry.live.next();
				const edited = entry.live.edit([...fitted.ranges, ...probed, ...fillRanges], {
					probes: probed.length,
					fills: fillRanges.length,
					kindOf,
				});
				edit = edited;
				for (const id of entry.starts.keys()) if (!entry.live.get(id)) entry.starts.delete(id);
				for (const id of entry.withdrawn) if (!entry.live.get(id)) entry.withdrawn.delete(id);
				for (const id of entry.askedAt.keys()) if (!entry.live.get(id)) entry.askedAt.delete(id);
				const revision = hooks.dropsRevision(entry.track);
				for (let id = assigned; id < entry.live.next(); id++) entry.askedAt.set(id, revision);
				entry.doubts.retain(new Set([...entry.live.entries()].map(([, range]) => askedFrom(range))));
				// Before the update reaches the wire, as the SUBSCRIBE did.
				hooks.judgeUnder(entry.track, narrowest(entry.live));
				for (const id of entry.fillIds) if (!entry.live.get(id)) entry.fillIds.delete(id);
				for (const id of edited.fillIds) entry.fillIds.add(id);
				for (const id of entry.probeIds) if (!entry.live.get(id)) entry.probeIds.delete(id);
				for (const id of edited.probeIds) entry.probeIds.add(id);
				// The groups a fill newly asks for wait a fresh grace too.
				for (const run of fitted.fills)
					for (const gap of runGaps(entry.fillGroups, run.start, run.end))
						entry.tail.demand(gap.start, gap.end);
				entry.fillGroups = fitted.fills;
				entry.floor = span.start;
				// Pending while a range the update adds awaits SUBSCRIBE_START, if it may start lower.
				this.#reportStarts(entry);
				this.#declareFeed(entry);
				// The joins this update adds answer before a request seen with them goes out.
				if (newer !== undefined) {
					held ??= { wanted: newer, before: entry.live.next() };
					refresh = joining(entry, held.before) ? undefined : newer;
				}
			} else {
				const budget = maxAge(ranges);
				if (budget !== null) entry.dropBudget = Math.min(entry.dropBudget ?? budget, budget);
				if (entry.staleCap !== span.end) entry.staleCap = undefined;
				const before = wireSpan(placedAsTimes(last.ranges, last.placed));
				const bounded = span.end !== undefined && !ranges.some(isLive);
				const boundedChanged = entry.legacyBounded !== bounded;
				entry.legacyBounded = bounded;
				// An update gets no fresh SUBSCRIBE_START, so the floor follows the requested start in
				// both directions: one that moves back keeps the floor asked, not the stale START.
				if (span.start !== before.start || boundedChanged) {
					const start = span.start !== before.start ? null : entry.start;
					hooks.startTrack(entry.track, {
						start,
						requested: span.start,
						bounded,
					});
				}
				if (resolvesStart(this.version) && span.start === undefined && maxAge(ranges) !== maxAge(last.ranges)) {
					// A join with no start is placed afresh within the new max age or end, which may reach
					// below the START: a reader's join may too, while fills still wait on the re-offer.
					entry.restated = true;
					hooks.restateTrack(entry.track);
				}
			}
			// Round-trip the other Subscribe parameters so the publisher doesn't
			// interpret SUBSCRIBE_UPDATE as a reset of ordered/delay/etc.
			const update = new SubscribeUpdate({
				wantedGroup: refresh ?? sentWanted,
				priority,
				order: demandPolicy.order,
				maxDelay: maxAge(ranges),
				startGroup: span.start,
				endGroup: inclusiveGroupEnd(span.end),
				ranges: edit?.add,
				remove: edit?.remove,
				retune: edit?.retune,
			});
			// Encoded apart from the write, so a bound the wire can't carry still fails the track.
			const encoded = await Writer.collect(this.version, (w) => update.encode(w, this.version));
			if (entry.stream.kind !== "reading") return;
			if (!restates(this.version, update, live)) {
				// A failed write means the publisher stopped reading, as it does once it finishes the
				// track. The responses decide how the track ends, cleanly at the FIN or with a reset's error.
				try {
					await stream.writer.write(encoded);
				} catch {
					return;
				}
				entry.sent += 1;
				// A tail settling past SUBSCRIBE_END re-judges what the update now asks for.
				entry.tail.touch();
				console.debug(`subscribe update: id=${id} broadcast=${broadcast} track=${track.name}`);
			}
			live = update;
			// The next pass reads the request as sent, only if it is still this one.
			if (refresh !== undefined) {
				sentWanted = refresh;
				held = undefined;
			}
			lastSent = { ...current };
			sentFills = fillGroups;
			sentFillOrder = fills?.order;
			sentFillMaxDelay = fills?.maxDelay;
			sentPriority = priority;
			sentAsks = asks;
			sentRetractions = retracted;
		}
	}

	#reportStarts(entry: SubscribeEntry): void {
		// Where the publisher started each live range asked from a time, or from the oldest group as time
		// 0, which a reader's time start there resolves to when the copy can't place it among its
		// groups; and the oldest group it holds and how far it
		// follows the live edge, where a reader's live join starts. Mirrors the Rust
		// `SubStream::report_starts`.
		const withdrawn = withdraw(entry);
		const times: [bigint, bigint | undefined][] = [];
		for (const id of entry.live.ids()) {
			const range = entry.live.get(id);
			if (range === undefined || !entry.starts.has(id) || entry.withdrawn.has(id)) continue;
			// Undefined for a range with no group to deliver.
			const at = entry.starts.get(id);
			const asked = askedFrom(range);
			if (asked === undefined) continue;
			// One with no group to deliver says nothing of its time unless it reaches it.
			if (at !== undefined || reaches(range.end, asked)) times.push([asked, at]);
		}
		hooks.timeStarts(entry.track, times);
		hooks.reportOldest(entry.track, oldest(entry));
		hooks.reportLatest(entry.track, latest(entry));
		if (withdrawn) hooks.askAgain(entry.track);
	}

	// Declare where a lite-07 feed starts: the lowest start the live ranges report, or the
	// requested floor, pending, while SUBSCRIBE_START or a range's SUBSCRIBE_START has yet to
	// say where one starts. Mirrors the Rust `SubStream::declare`.
	#declareFeed(entry: SubscribeEntry, observed?: Sorted<bigint, bigint>): void {
		let start: bigint | null = null;
		let pending = entry.start === undefined;
		const ids = entry.live.ids();
		// An unanswered range may still start below every answer, including a time inside a group.
		if (entry.starts.size === ids.length) {
			let floor = UNBOUNDED;
			for (const at of entry.starts.values()) if (at !== undefined) floor = min(floor, at);
			entry.tail.prune(floor);
		}
		// Only the demand's ranges say where the live feed starts, not a fill's or a probe.
		const feeding = ids.filter((id) => !entry.fillIds.has(id) && !entry.probeIds.has(id));
		for (const id of feeding) {
			if (!entry.starts.has(id)) continue;
			const at = entry.starts.get(id);
			// A range with no group there serves nothing to start from.
			if (at !== undefined && (start === null || at < start)) start = at;
		}
		// One still unanswered leaves the start standing once the feed started only while it can't
		// start below it.
		const lowest = start;
		const lower = (id: bigint) => {
			const range = entry.live.get(id);
			return lowest === null || range === undefined || !startsPast(range, lowest);
		};
		if (feeding.some((id) => !entry.starts.has(id) && lower(id))) pending = true;
		// Whether the publisher placed a range of the demand's, or answered one asked after `id`: no read
		// waits on one it has yet to place then. Otherwise that is all that feeds the copy, so a read of
		// history waits for its answer. Mirrors the Rust `SubStream::withheld`.
		const placed = feeding.some((id) => entry.starts.has(id));
		const passed = (id: bigint) => placed || (entry.answered !== undefined && entry.answered > id);
		const runs: Run[] = [];
		const withheld: Run[] = [];
		const latest = entry.track.largest()?.group;
		let timeFloors: Map<bigint, bigint> | undefined;
		for (const id of feeding) {
			const range = entry.live.get(id);
			if (!range) continue;
			const at = entry.starts.get(id);
			if (at === undefined && entry.starts.has(id)) continue;
			const time = range.start?.time;
			let intervening: bigint | undefined;
			if (at === undefined && time !== undefined) {
				// A known group at or before the anchor excludes earlier groups even after the live edge passes it.
				intervening = entry.timeFloors?.get(id);
				const reported = latest !== undefined && latest <= time ? latest : observed?.floor(time);
				if (reported !== undefined) intervening = max(intervening ?? 0n, reported);
				if (intervening !== undefined) {
					timeFloors ??= new Map();
					timeFloors.set(id, intervening);
				}
			}
			const asked = range.start?.absolute ?? range.start?.joined?.absolute ?? intervening ?? 0n;
			const from = at ?? asked;
			const end = range.end === undefined ? UNBOUNDED : (through(range.end) ?? -1n) + 1n;
			if (from >= end) continue;
			const holds =
				!entry.starts.has(id) && (range.start?.live !== undefined || time !== undefined) && passed(id);
			(holds ? withheld : runs).push({ start: from, end });
		}
		entry.timeFloors = timeFloors;
		const feed = mergeRuns(runs);
		const unplaced = mergeRuns(withheld);
		const next = { start: pending ? undefined : start, requested: entry.floor, feed, unplaced };
		const last = entry.declared;
		if (
			last &&
			last.start === next.start &&
			last.requested === next.requested &&
			sameList(last.feed, feed, sameRun) &&
			sameList(last.unplaced, unplaced, sameRun)
		)
			return;
		entry.declared = next;
		hooks.startTrack(entry.track, next);
	}

	#sameSubscription(a: track.Subscription, b: track.Subscription): boolean {
		const aw = wireHeld(a);
		const bw = wireHeld(b);
		const ar = aw.ranges;
		const br = bw.ranges;
		let rangesEqual: boolean;
		if (hasRanges(this.version)) rangesEqual = sameRanges(ar, br) && samePlaced(aw.placed, bw.placed);
		else {
			// A placed join goes out as a start at its group.
			const as = wireSpan(placedAsTimes(ar, aw.placed));
			const bs = wireSpan(placedAsTimes(br, bw.placed));
			// A lite-06 `Group Start` of 0 is no floor, so the two spell the same; a pre-06 wire tells
			// them apart: omitted joins at the publisher's start, and 0 is group 0.
			const start = resolvesStart(this.version)
				? (span: typeof as) => span.start ?? 0n
				: (span: typeof as) => span.start;
			rangesEqual = start(as) === start(bs) && as.end === bs.end;
		}
		// Lite-07 carries a policy per range, which the ranges compare; before it one for the whole
		// subscription, and a wire without `Group Order` cannot carry a change to the order.
		const pa = rangesPolicy(ar);
		const pb = rangesPolicy(br);
		const sameOrder = hasRanges(this.version) || !hasOrder(this.version) || pa.order === pb.order;
		const samePriority = hasRanges(this.version) || pa.priority === pb.priority;
		// A wire before lite-07 carries one max age for the whole subscription; lite-07 one per live
		// join, which the ranges compare.
		const sameMax = hasRanges(this.version) || maxAge(ar) === maxAge(br);
		return samePriority && sameOrder && sameMax && rangesEqual;
	}

	/**
	 * Handles a group message.
	 * @param group - The group message
	 * @param stream - The stream to read frames from
	 *
	 * @internal
	 */
	async runGroup(group: GroupMessage, stream: Reader) {
		if (group.key === RESERVED)
			throw new StreamError(StreamCode.MalformedTrack, { message: "reserved Group Start" });

		// One that beats its subscription's TRACK_INFO waits for it unread. A reset returns the
		// stream's credit, so flow control doesn't bound the wait: too many fail the subscription,
		// since dropping one would lose its group. Waiters resume in the order they arrived.
		let entry = this.#subscribes.get(group.subscribe);
		const pending = entry ? undefined : this.#pending.get(group.subscribe);
		if (pending) {
			pending.waiting += 1;
			if (pending.waiting > MAX_RUNS) pending.fail(new Error("too many groups before TRACK_INFO"));
			entry = await pending.entry;
		}
		if (!entry) {
			if (group.subscribe >= this.#subscribeNext) {
				throw new Error(`unknown subscription: id=${group.subscribe}`);
			}

			return;
		}

		if ("fillGroup" in entry) {
			const target = entry.fillGroup;
			// The header names where the stream starts, which must be where the copy does.
			const offset = hooks.groupOffset(target.producer);
			if (group.frameStart !== offset && !target.taken) {
				target.taken = true;
				target.arrived();
				hooks.abortGroup(
					target.producer,
					new ProtocolViolation(`group ${group.key} starts at frame ${group.frameStart}, not ${offset}`),
				);
				stream.stop(StreamCode.Cancel);
				return;
			}
			if (group.key !== target.producer.start || target.taken || target.dropped) {
				stream.stop(StreamCode.Cancel);
				return;
			}
			target.taken = true;
			target.arrived();
			// The fetch's own hold ends with `arrived`; the session stays busy while its frames land.
			const working = this.#work.hold();
			const counted = entry.tail.open(group.key);
			try {
				const format = {
					scale: entry.timescale,
					compress: entry.compress,
					lengthFirst: hasLengthFirst(this.version),
					frameStart: group.frameStart,
				};
				const end = await untilAbandoned(target.producer, readFrames(stream, target.producer, format));
				if (end === undefined) target.producer.finish();
				else target.producer.finishAt(end);
				stream.stop(StreamCode.Cancel);
			} catch (err: unknown) {
				if (err instanceof ProtocolViolation) {
					hooks.abortGroup(target.producer, err);
					throw err;
				}
				const e = await sessionCause(this.#quic, err);
				// A failure with no code waits for the subscription's end to say why.
				if (e instanceof StreamError || e instanceof SessionError) hooks.abortGroup(target.producer, e);
				else target.lost = e;
				stream.stop(e);
			} finally {
				counted.done();
				working();
			}
			return;
		}

		const { track, timescale, tail, feedEnded } = entry;
		if (feedEnded?.peek()) {
			stream.stop(StreamCode.Cancel);
			return;
		}
		// Receiving the group would erase a stale hole and publish a partial copy whose
		// reset may never arrive. Another subscription can still recover it.
		const overtaken = hasSkip(this.version) ? tail.dropped(group.key) : undefined;
		if (overtaken !== undefined) {
			stream.stop(overtaken);
			return;
		}
		// The publisher opens one stream per group on a subscription, so a second waits for nothing.
		// Another subscription's, such as a recovery's or another route's, may still take the group
		// over, below. So may one before lite-05, whose publisher may reset a group's stream and serve
		// the group again, the reset landing last. Mirrors the Rust `TrackEntry::refuse_duplicate`.
		if (hasTrackStream(this.version) && tail.carries(group.key)) {
			tail.refuse();
			stream.stop(new Error(`duplicate group: key=${group.key}`));
			return;
		}
		const feed = feedEnded ? [feedEnded] : [];
		let read: GroupRead | undefined;
		const stopped = new Once<"ended">();
		let producer: netGroup.Producer | undefined;
		let arriving: Arriving | undefined;
		const counted = tail.open(group.key, () => stream.last);

		try {
			// The publisher contradicted its own end, which no later group can repair. lite-05
			// specified an inclusive end, so its last group lands on it: the write below drops
			// only that group there.
			if (entry.end !== undefined && group.key >= entry.end && this.version !== Version.DRAFT_05) {
				const violation = new ProtocolViolation(
					`group ${group.key} is at or past the declared end ${entry.end}`,
				);
				hooks.abortTrack(track, violation);
				throw violation;
			}
			// Registered before any duplicate wait below, so a drop that lands during it finds the read.
			if (hasSkip(this.version) && entry.reading !== null) {
				entry.reading ??= new Set();
				read = {
					key: group.key,
					stop: (cause) => {
						stopped.set("ended");
						if (producer) hooks.abortGroup(producer, cause);
						stream.stop(cause);
						counted.done();
					},
				};
				entry.reading.add(read);
			}
			// A duplicate of a copy still arriving, such as one another subscription sharing the copy
			// delivers, waits unread, which flow control bounds. Created once that copy ends, it is
			// refused as a duplicate if the copy finished and takes the group if it failed,
			// continuing the reads of that copy, which wait while it is held. Its own reset ends the
			// wait; a clean end leaves it on the copy alone. Parked meanwhile: that copy's stream holds
			// the end of whatever carries it, so a stall there never holds this subscription's.
			for (;;) {
				// Kept held past a failure until this copy takes the group, below.
				const next = hooks.arrivingGroup(track, group.key);
				if (next === undefined) break;
				arriving?.release();
				arriving = next;
				counted.park();
				const settled = arriving.settled;
				// Only a failure of this stream ends the wait; its clean end, as the cancel after a reset
				// is, waits on nothing new, so nothing stays on the copy past this race. The reset is
				// decoded as `stream.closed` decodes it.
				const failed = stream.closed.then(() => new Promise<never>(() => {}));
				const end = await raceAborted([settled, failed, stopped, ...feed], stream.resetSignal, fromTransport);
				if (stopped.peek()) return;
				if (end === "ended") throw new StreamError(StreamCode.Cancel);
			}
			counted.resume();
			producer ??= hooks.receiveGroup(track, {
				start: group.key,
				offset: group.frameStart,
				fill: entry.fillBudget,
			});
			if (hasTrackStream(this.version) && !hasSkip(this.version)) {
				entry.writers ??= new Set();
				entry.writers.add(producer);
			}
			// Before lite-07 no answer says where the live feed is, so its first group does, once the
			// copy holds it. Mirrors the Rust `Producer::edge_from_groups`.
			if (!hasRanges(this.version) && !entry.filling) hooks.answerEdge(track);
			// Released once this copy took the group, so the failed copy's readers find it.
			arriving?.release();

			const format = {
				scale: timescale,
				compress: entry.compress,
				lengthFirst: hasLengthFirst(this.version),
				frameStart: group.frameStart,
			};
			const frames = readFrames(stream, producer, format);
			// A stream the subscription's end gave up on, as one whose reset the browser lost, fails like
			// a reset, so the reader may fetch what it still wants.
			const quiet = counted.stalled.then((): never => {
				console.debug(`group stream stalled: group=${group.key} track=${track.name}`);
				throw new StreamError(StreamCode.DeliveryTimeout, { message: "stalled" });
			});
			const end = await race([
				entry.filling === "range" ? untilAbandoned(producer, frames, track) : frames,
				quiet,
				...feed,
			]);
			if (end === "ended") throw new StreamError(StreamCode.Cancel);

			if (stopped.peek()) return;
			// Whole at a GROUP_END's end, else without one: every frame sent arrived.
			if (end === undefined) producer.finish();
			else {
				producer.finishAt(end);
				// No other group starts inside the span, which the tail counts as it counts the
				// group, and the track records skipped, as its own publisher's append did.
				if (end > group.key + 1n) {
					tail.account(group.key + 1n, end);
					hooks.skipTrackGroups(track, group.key + 1n, end);
				}
			}
			stream.stop(StreamCode.Cancel);
		} catch (err: unknown) {
			// A violation ends the session, which the connection does once it escapes; anything
			// else ends only this group.
			if (err instanceof ProtocolViolation) {
				if (producer) hooks.abortGroup(producer, err);
				throw err;
			}
			const e = await sessionCause(this.#quic, err);
			if (stopped.peek()) return;
			stream.stop(e);
			if (!producer) return;
			// Firefox can lose the code even after delivering frames. The stream no longer
			// holds our FIN, but its producer waits for the verdict or the publisher's FIN.
			const reads = entry.reading;
			if (
				reads &&
				!(e instanceof StreamError || e instanceof SessionError) &&
				producer.closed.peek() === undefined
			) {
				// Resets return stream credit, so a peer withholding verdicts must not pin
				// unlimited producers after the streams have gone away.
				if (reads.size > MAX_RUNS && [...reads].filter((read) => "lost" in read).length >= MAX_RUNS) {
					// Fail only the excess copy. Other subscriptions may still be delivering.
					hooks.abortGroup(producer, new StreamError(StreamCode.Unroutable, { cause: e }));
					return;
				}
				const lost = { key: group.key, producer, lost: e };
				reads.add(lost);
				producer.closed.changed(() => reads.delete(lost));
			} else hooks.abortGroup(producer, e);
		} finally {
			arriving?.release();
			if (producer) entry.writers?.delete(producer);
			if (read) entry.reading?.delete(read);
			counted.done();
		}
	}

	// A drop names every stream in its span, including duplicates parked on another copy.
	#dropped(entry: SubscribeEntry, start: bigint, end: bigint, cause: StreamError): void {
		entry.tail.drop(start, end, cause.code);
		for (const read of entry.reading ?? []) {
			if (read.key < start || read.key >= end) continue;
			entry.reading?.delete(read);
			if ("lost" in read) hooks.abortGroup(read.producer, cause);
			else read.stop(cause);
		}
	}

	// No verdict can follow. Keep the original error for each reset without a code.
	#endVerdicts(entry: SubscribeEntry): void {
		for (const read of entry.reading ?? []) {
			if ("lost" in read) hooks.abortGroup(read.producer, read.lost);
		}
		entry.reading?.clear();
		entry.reading = null;
	}

	/**
	 * Receives QUIC datagrams and routes each to its subscription's track producer (lite-05 §6.4).
	 *
	 * Returns immediately on a non-datagram transport or pre-lite-05 version. A decode error or an
	 * unknown subscribe id drops that datagram without tearing down the session (best-effort); the
	 * loop ends only when the datagram stream closes.
	 *
	 * @internal
	 */
	async runDatagrams(): Promise<void> {
		if (!hasDatagrams(this.version) || DatagramStream.maxDatagramSize(this.#quic) === 0) {
			return;
		}

		// Never reject: this loop is awaited alongside the connection's other tasks, so a
		// datagram-stream failure must not tear the whole session down (it's best-effort).
		const reader = DatagramStream.datagramReader(this.#quic);
		if (!reader) return;

		try {
			try {
				for (;;) {
					const yielded = datagramBudget.poll();
					if (yielded !== undefined) {
						this.#receiveYield = yielded;
						await yielded;
						this.#receiveYield = undefined;
					}
					const { value, done } = await reader.read();
					if (done) break;
					if (!value) continue;

					try {
						await this.#routeDatagram(value);
					} catch (err: unknown) {
						console.debug(`dropping datagram: ${reason(err)}`);
					}
				}
			} finally {
				reader.releaseLock();
			}
		} catch (err: unknown) {
			const e = error(err);
			if (e.message === "The session is closed.") {
				console.debug(`datagram receive stopped: ${e.message}`);
			} else {
				console.warn("datagram stream error", err);
			}
		}
	}

	// Decode one datagram body and hand it to the datagram track it was sent for. A publisher
	// sends a track's first datagram right behind its answer, which the transport may hand over
	// first: one for a subscription still awaiting its answer is held a host task, so an answer
	// already received decodes before it, while other tracks' datagrams go on. One that still
	// finds no track is dropped and counted.
	async #routeDatagram(payload: Uint8Array): Promise<void> {
		if (payload.byteLength > DatagramMessage.MAX_SIZE) return;
		let unrouted = await this.#deliverDatagram(payload, true);
		if (unrouted === undefined) return;
		// Its track may have registered while the decode awaited.
		if (!this.#isHeld(unrouted) && this.#datagrams.has(unrouted))
			unrouted = await this.#deliverDatagram(payload, true);
		if (unrouted === undefined) return;
		const awaiting = this.#isHeld(unrouted) || this.#unanswered.has(unrouted) || this.#pending.has(unrouted);
		if (awaiting && this.#held.length < HELD_DATAGRAMS) {
			this.#held.push({ subscribe: unrouted, payload });
			this.#heldRouted ??= this.#routeHeld();
			return;
		}
		this.#dropUnrouted(unrouted);
	}

	// Wait for the datagrams received for `subscribe` so far to route: a host task, then until the
	// receive loop reads the transport's queue empty rather than yielding to its budget, and those
	// held for its answer. A peer keeping the queue full delays the end, holding nothing more.
	async #datagramsRouted(subscribe: bigint): Promise<void> {
		await yieldNow();
		for (;;) {
			const receiveYield = this.#receiveYield;
			if (receiveYield !== undefined) {
				await receiveYield;
				// The loop reads on in microtasks, until the queue empties or its next yield.
				await yieldNow();
			} else if (this.#isHeld(subscribe)) {
				// A held datagram keeps its routing pass running.
				await this.#heldRouted;
			} else return;
		}
	}

	// Whether a datagram for `subscribe` is held, which later ones wait behind to keep its order.
	#isHeld(subscribe: bigint): boolean {
		return this.#held.some((held) => held.subscribe === subscribe);
	}

	// A host task later, route the datagrams held until now, then any held meanwhile.
	async #routeHeld(): Promise<void> {
		await yieldNow();
		for (let count = this.#held.length; count > 0; count--) {
			const [{ payload }] = this.#held;
			try {
				const unrouted = await this.#deliverDatagram(payload, false);
				if (unrouted !== undefined) this.#dropUnrouted(unrouted);
			} catch (err: unknown) {
				console.debug(`dropping datagram: ${reason(err)}`);
			}
			this.#held.shift();
		}
		this.#heldRouted = this.#held.length > 0 ? this.#routeHeld() : undefined;
	}

	#dropUnrouted(subscribe: bigint): void {
		this.datagramsUnrouted++;
		console.debug(`dropping datagram for a subscription with no datagram track: id=${subscribe}`);
	}

	// Deliver one datagram body, returning its Subscribe ID if that subscription has no datagram
	// track, or, `behindHeld`, has a datagram held.
	async #deliverDatagram(payload: Uint8Array, behindHeld: boolean): Promise<bigint | undefined> {
		const dg = await DatagramMessage.decode(payload, this.version);
		const entry = this.#datagrams.get(dg.subscribe);
		if (!entry) return dg.subscribe;
		if (behindHeld && this.#isHeld(dg.subscribe)) return dg.subscribe;
		// A scale-less datagram's timestamp is bare, which the track checks is its key.
		// A lite-05/06 datagram's wire timestamp is dropped, so its sequence stands in as the key.
		const timestamp =
			entry.timescale === undefined
				? Time.Timestamp.unscaled(dg.sequence ?? dg.timestamp)
				: new Time.Timestamp(toNumber(dg.timestamp), entry.timescale);
		const datagram = { timestamp, payload: dg.payload };
		// Lite-05/06 name a sequence, which a hop to a peer of those versions sends again.
		if (dg.sequence === undefined) entry.producer.write(datagram);
		else hooks.writeDatagramWire(entry.producer, datagram, dg.sequence);
		return undefined;
	}

	/**
	 * Opens a PROBE bidi stream to receive bandwidth estimates from the publisher.
	 * Returns immediately if recv bandwidth is not supported.
	 *
	 * Probe is best-effort telemetry: a stream-level failure (peer reset, FIN,
	 * missing peer support, transport hiccup) is caught and logged, never
	 * propagated to the connection. On exit the bandwidth/RTT signals are
	 * cleared so consumers see them as stale.
	 *
	 * @internal
	 */
	// Await the peer's advertised probe level, blocking until its SETUP arrives. The peer
	// MUST send exactly one SETUP, so this resolves once that stream is read.
	async #peerProbeLevel(peerSetup: Signal<Setup | undefined>, scope: Effect): Promise<ProbeLevel | undefined> {
		let setup = peerSetup.peek();
		while (setup === undefined) {
			setup = await scope.race([Signal.race(peerSetup)]);
			if (setup === undefined) return;
		}
		return setup.probe;
	}

	async runProbe(signal?: AbortSignal, target?: Getter<number>): Promise<void> {
		if (!this.#probe) return;
		if (this.version === Version.DRAFT_01 || this.version === Version.DRAFT_02) return;
		const scope = new Effect();
		const abort = signal ? AbortSignal.any([signal, this.#closed.signal]) : this.#closed.signal;
		const stop = () => scope.close();
		abort.addEventListener("abort", stop, { once: true });
		if (abort.aborted) stop();

		// Probe is best-effort: transport failures stay per-stream, but malformed control
		// input ends the session. Drop the estimates so consumers know they're stale.
		try {
			// Lite-05+ gates PROBE on the peer advertising Probe >= Report in its SETUP.
			// Only a peer that probes up to a target is sent one; a Report-level peer ignores it.
			let increase = false;
			if (hasSetupStream(this.version) && this.#peerSetup) {
				const level = await this.#peerProbeLevel(this.#peerSetup, scope);
				if (level === undefined || level < ProbeLevel.Report) return;
				increase = level >= ProbeLevel.Increase;
			}
			if (this.#goingAway() || abort.aborted) return;
			const stream = await Stream.tryOpen(this.#quic, { version: this.version, signal: abort });
			if (!stream) return;
			if (abort.aborted) {
				// Handed a stream as it gave up: give the slot back unused.
				stream.close();
				return;
			}
			scope.cleanup(() => stream.close());
			await scope.race([stream.writer.u53(StreamId.Probe)]);
			if (target && increase) this.#sendTarget(stream, target, scope);
			for (;;) {
				const probe = await scope.race([Probe.decodeMaybe(stream.reader, this.version)]);
				if (!probe) break;
				// Lite-03 carries no RTT; newer drafts retract it with a zero.
				const prev = this.#probe.peek();
				const rtt = probe.rtt !== undefined ? Duration.millis(probe.rtt) : undefined;
				this.#probe.set({
					// `undefined` is the peer reporting "unknown"; a 0 would become a real ABR target.
					estimatedRecvRate: probe.bitrate,
					rtt: hasProbeRtt(this.version) ? rtt : (rtt ?? prev.rtt),
				});
			}
		} catch (err: unknown) {
			closeViolation(this.#quic, err);
			if (!this.#closed.signal.aborted) {
				console.warn("probe stream error", err);
			}
		} finally {
			scope.close();
			abort.removeEventListener("abort", stop);
			this.#probe.set({});
		}
	}

	// Send `target` on the PROBE stream whenever it changes, in order, while `scope` lives.
	// Nothing is sent while it is zero, until it retracts a target already sent. One write is
	// in flight at a time, and the next sends the latest target, so a peer that stops reading
	// holds one target however often it changes.
	#sendTarget(stream: Stream, target: Getter<number>, scope: Effect): void {
		let sent = 0;
		let writing = false;
		const write = async () => {
			writing = true;
			try {
				for (;;) {
					// The wire carries whole bits per second.
					const next = Math.floor(target.peek());
					if (next === sent) return;
					sent = next;
					// Zero reads as unknown on the wire, which retracts the last target.
					await new Probe({ bitrate: next > 0 ? next : undefined }).encode(stream.writer, this.version);
				}
			} catch {
				// The writer and reader are independent, so a failed write does not end the
				// reads: end the probe here, which also closes the stream.
				scope.close();
			} finally {
				writing = false;
			}
		};
		scope.run((effect) => {
			effect.get(target);
			if (!writing) void write();
		});
		// A close queues behind a write the peer is not reading, which would hold the stream
		// open past the probe; a reset rejects that write and frees the stream.
		scope.cleanup(() => {
			if (writing) stream.abort(new StreamError(StreamCode.Cancel, { message: "probe ended" }));
		});
	}

	/**
	 * Wait until every subscribe stream's responses are read to its FIN or reset. Bounded only
	 * once the transport is closed, so that its reads end.
	 *
	 * @internal
	 */
	async drain(): Promise<void> {
		await Promise.all(
			Array.from(this.#subscribes.values(), (entry) => entry.stream.kind !== "setup" && entry.stream.responses),
		);
	}

	/**
	 * Ends every subscribed track, fetch, and setup exchange with `err`, the session's end, which
	 * defaults to a clean close: they were cut off rather than ended. A track whose publisher
	 * already ended it finishes instead, datagram tracks included.
	 */
	close(err: Error = new SessionError(SessionCode.Cancel)) {
		this.#closed.abort(err);
		this.#routed?.close(err);

		for (const entry of this.#subscribes.values()) {
			if ("fillGroup" in entry) {
				hooks.abortGroup(entry.fillGroup.producer, err);
				continue;
			}
			const { track, stream, end, datagrams } = entry;
			this.#endVerdicts(entry);
			if (stream.kind === "finished") track.finish();
			hooks.abortTrack(track, err);
			// Lite-05/06: the stream track's end is its datagrams' end. An abort after the declared
			// end settled ends it cleanly, even while the FIN that would finalize it is in flight.
			if (datagrams && end !== undefined && hooks.trackReleased(track).peek() === null) datagrams.ended = true;
		}

		this.#subscribes.clear();
		for (const { producer, ended } of this.#datagrams.values()) {
			if (ended) producer.finish();
			hooks.abortDatagrams(producer, err);
		}
		this.#datagrams.clear();
		this.#legacyDatagrams.clear();

		// This also releases callers still awaiting acceptance.
		for (const { group } of this.#fetches.values()) {
			hooks.abortGroup(group, err);
		}
	}
}

// Settles with `step`, or rejects with the group's error once it closes first. A publisher
// may never answer a fetch, so Subscriber.close() closing the group is what releases it.
async function untilClosed<T>(group: netGroup.Producer, step: Promise<T>): Promise<T> {
	const value = await race([step, group.closed]);
	const closed = group.closed.peek();
	if (closed !== undefined) throw closed ?? new Error("fetch closed before it was accepted");
	return value as T;
}

// Resolve once no reader wants `group`, or it closed.
async function groupUnwanted(group: netGroup.Producer, range?: track.Producer): Promise<void> {
	const demand = group.demand();
	while (demand.closed.peek() === undefined) {
		if (demand.wanted.peek()) {
			await Signal.race(demand.wanted, demand.closed);
			continue;
		}
		// A switching reader may discard a duplicate header. Its first frame can
		// still date an earlier group, as long as someone reads the track.
		if (!range || hooks.groupSpan(group).started) return;
		const readers = range.demand();
		if (!readers.wanted.peek() || readers.closed.peek() !== undefined) return;
		await Signal.race(demand.closed, readers.wanted, readers.closed, hooks.groupWrites(group));
	}
}

// Like untilClosed, but also cancels once every reader has left. Demand is level-triggered, so a
// caller that coalesces onto the group before the check re-arms it.
async function untilAbandoned<T>(group: netGroup.Producer, step: Promise<T>, range?: track.Producer): Promise<T> {
	const idle: unique symbol = Symbol("idle");
	for (;;) {
		const value = await untilClosed(group, race([step, groupUnwanted(group, range).then((): typeof idle => idle)]));
		if (value !== idle) return value as T;
		if (!group.demand().wanted.peek()) {
			// Close here rather than where the error lands, so no fetch coalesces onto the group
			// in between only to fail with it.
			const err = new StreamError(StreamCode.Cancel, { message: "cancel" });
			hooks.abortGroup(group, err);
			throw err;
		}
	}
}

/**
 * A broadcast consumed from a lite session. It resolves `track.Consumer.info()` from a copy it
 * holds, else over the wire, and `.fetchGroup()` over the wire (lite-05+), by reaching into the
 * {@link Subscriber} it was opened from, the way the Rust `BroadcastConsumer` holds its session.
 * Live subscribes still flow through the inherited requested() queue.
 */
class ConsumeBroadcast extends broadcast.Consumer {
	#subscriber: Subscriber;
	#path: Path.Valid;
	#consumed: Consumed;

	constructor(subscriber: Subscriber, path: Path.Valid, consumed: Consumed, state?: never) {
		super(state);
		// A metadata reader gets a copy of its own, filled by a metadata subscription.
		if (hasMeta(subscriber.version)) hooks.serveMeta(this);
		const baseFetchGroup = wireOf(this).fetchGroup;
		overrideBroadcastWire(this, {
			// Only lite-07 keeps a name's stream and datagram tracks apart.
			distinguishesKinds: hasDatagramTracks(subscriber.version),
			resolveTrackInfo: async (name, hold, read) => {
				hold?.throwIfAborted();
				// A copy already accepted holds the identity's immutable info, so it answers without
				// waiting on its upstream, as the Rust broadcast answers from the track it holds. The
				// lookup holds that copy, and so its upstream subscription, until `hold` aborts.
				const held = hooks.resolveHeld(this, name, hold, read);
				if (held !== undefined) return held;
				if (!consumed.valid) return subscriber.resolveTrackInfo(path, name, consumed, hold);
				// Retirement cancels setup, but a one-shot query still releases its TRACK
				// as soon as it answers instead of holding it for the broadcast's lifetime.
				const query = new AbortController();
				const signal = AbortSignal.any([consumed.valid, hold ?? query.signal]);
				try {
					return await subscriber.resolveTrackInfo(path, name, consumed, signal);
				} finally {
					if (!hold) query.abort();
				}
			},
			// On lite-07, fetchGroup deduplicates onto an active SUBSCRIBE when it covers or caches
			// `key`, else opens a one-shot bounded SUBSCRIBE + FIN. On lite-05/06 it reads a copy, whose
			// fill asks a missing whole group on a SUBSCRIBE of its own; part of a group, which that
			// wire cannot ask, is served only from the cache, as in Rust. Older drafts have no fill.
			fetchGroup: hasRanges(subscriber.version)
				? (name, key, options) => {
						const limited = options?.frameLimit !== undefined;
						if (baseFetchGroup && subscriber.canDeduplicateFetch(path, consumed, name, key, limited)) {
							return baseFetchGroup(name, key, options);
						}
						return subscriber.fetchGroup(path, name, key, options, consumed);
					}
				: hasTrackStream(subscriber.version) && baseFetchGroup
					? (name, key, options) =>
							baseFetchGroup(
								name,
								key,
								options?.frameEnd === undefined ? options : { ...options, cached: true },
							)
					: undefined,
		});
		this.#subscriber = subscriber;
		this.#path = path;
		this.#consumed = consumed;
	}

	// Preserve the subclass (and its wire-backed info/fetchGroup) when the consume cache shares
	// this broadcast across callers.
	override clone(): ConsumeBroadcast {
		return new ConsumeBroadcast(this.#subscriber, this.#path, this.#consumed, this.shareState());
	}
}

/**
 * The oldest group the publisher said it holds, answering the live ranges that reach back to it,
 * whatever max age each asks: where every live join of the copy's readers starts. Undefined while no
 * live range reaches back, or none is answered. Lite-07 only. Mirrors the Rust `SubStream::oldest`.
 *
 * @internal
 */
export function oldest(entry: Pick<SubscribeEntry, "live" | "starts">): Oldest | undefined {
	let all: Oldest | undefined;
	for (const [id, range] of entry.live.entries()) {
		const { start } = range;
		if ((start !== undefined && start.live?.latest !== false) || !entry.starts.has(id)) continue;
		const end = through(range.end);
		// Holding nothing through its end, the publisher's oldest group is past it.
		const group = entry.starts.get(id) ?? (end === undefined ? undefined : end + 1n);
		if (group === undefined) continue;
		if (all === undefined) all = { group, through: end };
		else {
			all.group = min(all.group, group);
			all.through = all.through === undefined || end === undefined ? undefined : max(all.through, end);
		}
	}
	return all;
}

// How far the demand's live ranges the publisher answered follow the live edge. Undefined while none
// does: bounded history alone says nothing of the groups published since. Lite-07 only. Mirrors the Rust
// `SubStream::latest`.
function latest(entry: SubscribeEntry): Latest | undefined {
	let all: Latest | undefined;
	for (const [id, range] of entry.live.entries()) {
		if (!followsLive(range) || entry.fillIds.has(id) || entry.probeIds.has(id) || !entry.starts.has(id)) continue;
		const end = through(range.end);
		if (all === undefined) all = { through: end };
		else all.through = all.through === undefined || end === undefined ? undefined : max(all.through, end);
	}
	return all;
}

// Whether `range` follows the live edge, starting at it or never ending, so its SUBSCRIBE_START always
// carries a Largest. Mirrors the Rust `Range::follows_live`.
function followsLive(range: WireRange): boolean {
	return range.start?.live !== undefined || range.end === undefined;
}

// The probes to ask for `asks`, each a time start the copy's readers wait on, beside the demand's
// `ranges`: a demand range from the same time answers it already, unless `entry` withdrew that answer.
// Mirrors the Rust `probes`.
function probes(asks: readonly bigint[], ranges: readonly WireRange[], entry: SubscribeEntry): WireRange[] {
	if (asks.length === 0) return [];
	const answered = new Set<bigint>();
	for (const { start } of ranges) {
		const time = start?.time;
		if (time !== undefined) answered.add(time);
	}
	for (const id of entry.withdrawn) {
		const time = entry.live.get(id)?.start?.time;
		if (time !== undefined) answered.delete(time);
	}
	return asks.filter((time) => !answered.has(time)).map(probe);
}

// The time the live range `range` asks from, which its answer places: 0 for the oldest group.
// Undefined for one whose answer says nothing of the group containing a time. Mirrors the Rust
// `asked_from`.
function askedFrom(range: WireRange): bigint | undefined {
	// It says which groups the publisher holds behind the live edge, not where a time is.
	if (range.start?.live !== undefined) return undefined;
	// A position, or a join placed at one, starts no lower than itself, so its answer says nothing of the
	// group before it, which may still contain that time.
	if (range.start?.absolute !== undefined || range.start?.joined !== undefined) return undefined;
	return range.start?.time ?? 0n;
}

// The group an answer names as the one containing `time`: undefined when it starts past it. Mirrors the Rust
// `containing`.
function containing(time: bigint, start: bigint | undefined): bigint | undefined {
	return start !== undefined && start <= time ? start : undefined;
}

// The answers a copy withdrew, as the publisher skipped the group each names since its range was asked. The
// copy watches that group from the answer on (see `hooks.watchSkips`), so the same answer from a range asked
// later stands until the group itself is skipped, whatever else is. That happens once, so a time is asked
// again at most twice for each group it is placed at: once in doubt, as a skip the copy had no room to
// remember may have named the group, and once for certain. Mirrors the Rust `Doubts`.
class Doubts {
	// The start last withdrawn by time, watched while the time is asked again.
	#times = new Map<bigint, bigint>();
	// The `hooks.retractions` last seen.
	#retractions = 0;

	// Watch the groups `answers` name for their times, and those withdrawn: call it before each pass over
	// them, so a withdrawn one is watched before its time is asked again.
	watch(track: track.Producer, answers: Iterable<readonly [bigint, bigint | undefined]>): void {
		const named = [...this.#times.values()];
		for (const [time, start] of answers) {
			const group = containing(time, start);
			if (group !== undefined) named.push(group);
		}
		hooks.watchSkips(track, named);
	}

	// Whether the answer placing `time` at `start`, from a range asked at drops `asked`, names as the group
	// containing it one skipped since; see `hooks.skippedSince`.
	withdraw(track: track.Producer, time: bigint, start: bigint | undefined, asked: number): boolean {
		const group = containing(time, start);
		if (group === undefined || !hooks.skippedSince(track, group, asked)) return false;
		this.#times.set(time, group);
		return true;
	}

	// Whether the copy withdrew a report since the last call, which the answers that stand repeat.
	retracted(track: track.Producer): boolean {
		const last = this.#retractions;
		this.#retractions = hooks.retractions(track).peek();
		return this.#retractions !== last;
	}

	// Forget the times outside `kept`.
	retain(kept: ReadonlySet<bigint | undefined>): void {
		for (const time of this.#times.keys()) if (!kept.has(time)) this.#times.delete(time);
	}
}

// Withdraw each answer naming, as the group containing its time, one the publisher skipped since the range
// was asked, whichever the copy heard first, so no report repeats it. Returns whether any was. Mirrors the
// Rust `SubStream::withdraw`.
function withdraw(entry: SubscribeEntry): boolean {
	const answers: [bigint, bigint | undefined][] = [];
	for (const [id, start] of entry.starts) {
		const range = entry.live.get(id);
		const time = range && askedFrom(range);
		if (time !== undefined) answers.push([time, start]);
	}
	entry.doubts.watch(entry.track, answers);
	const before = entry.withdrawn.size;
	for (const [id, start] of entry.starts) {
		const range = entry.live.get(id);
		const time = range && askedFrom(range);
		if (time === undefined || entry.withdrawn.has(id)) continue;
		if (entry.doubts.withdraw(entry.track, time, start, entry.askedAt.get(id) ?? 0)) entry.withdrawn.add(id);
	}
	return entry.withdrawn.size !== before;
}

// The narrowest max in milliseconds among the live joins of `live`, {@link NO_MAX_DELAY} for none:
// the budget an upstream may judge a group too old under, which a stream reset as too old names
// nowhere. Mirrors the Rust `narrowest`.
function narrowest(live: LiveRanges): number {
	let narrowest = NO_MAX_DELAY;
	for (const range of live.ranges()) {
		const max = range.start?.live?.max ?? range.start?.joined?.max;
		if (max !== undefined) narrowest = Math.min(narrowest, wireBudget(max));
	}
	return narrowest;
}

// A wire live start's max in milliseconds as a budget: {@link NO_MAX_DELAY} for none.
function wireBudget(max: number | null): number {
	return max ?? NO_MAX_DELAY;
}

// The exclusive group end past every range among `live`, undefined when one follows the live edge
// or `live` holds none: where a bounded subscription stops.
function capOf(live: LiveRanges): bigint | undefined {
	let cap: bigint | undefined;
	for (const range of live.ranges()) {
		if (range.end === undefined) return undefined;
		const last = through(range.end);
		// A range ending before the first group reaches none.
		cap = max(cap ?? 0n, last === undefined ? 0n : last + 1n);
	}
	return cap;
}

// The one `Subscriber Max Age` a wire before lite-07 carries for `ranges`, in milliseconds: `null`
// (no limit) while a history range is asked for, and otherwise the largest live join's max.
// Mirrors the Rust `Subscription::max_age`.
function maxAge(ranges: readonly track.Range[]): number | null {
	const budget = widest(ranges);
	return budget < NO_MAX_DELAY ? budget : null;
}

// Whether `update` restates `live`, the terms the publisher last heard: the same terms, and on
// lite-07 no range edited, or before it the same span. Mirrors the Rust `begin_subscription`.
function restates(version: Version, update: SubscribeUpdate, live: SubscribeUpdate): boolean {
	const terms =
		update.wantedGroup === live.wantedGroup &&
		update.priority === live.priority &&
		update.order === live.order &&
		update.maxDelay === live.maxDelay;
	if (!terms) return false;
	if (hasRanges(version)) return update.ranges?.length === 0 && !update.remove?.length && !update.retune?.length;
	return (
		update.startGroup === live.startGroup &&
		update.endGroup === live.endGroup &&
		update.startFrame === live.startFrame &&
		update.endFrame === live.endFrame
	);
}

// The range a copy asks its upstream to place time start `time` with: the group containing it
// alone, so it delivers nothing another range does not, and readers starting there share it.
// Mirrors the Rust `probe`.
function probe(time: bigint): WireRange {
	return { start: { time }, end: { time } };
}

// Whether the live range `range`, once answered, starts at or past group `start`, which the live feed
// already serves: from a time at or past it, as the group containing that time is, from a join placed
// there, or at the latest group, which no group the feed serves is past. Mirrors the Rust `starts_past`.
function startsPast(range: WireRange, start: bigint): boolean {
	const from = range.start;
	if (from?.time !== undefined) return from.time >= start;
	if (from?.absolute !== undefined) return from.absolute >= start;
	if (from?.joined !== undefined) return from.joined.absolute >= start;
	return from?.live?.latest === true;
}

// Whether a lite-07 range with no group to deliver says its publisher held none at or before its
// reach: only one whose end takes in the group containing its time, which a range that ends before
// its time may not, and an open one always does. Mirrors the Rust `SubStream::report_starts`.
function reaches(end: WireAnchor | undefined, asked: bigint): boolean {
	if (end === undefined) return true;
	if (end.time !== undefined) return end.time >= asked;
	if (end.absolute !== undefined) return end.absolute > asked;
	return false;
}

// The last time a lite-07 range ending at `end` reaches, as its own inclusive time, undefined while
// it follows the live edge: an exclusive group end stops at the time before it. Mirrors the Rust
// `through`.
function through(end: WireAnchor | undefined): bigint | undefined {
	if (end?.time !== undefined) return end.time;
	if (end?.absolute === undefined) return undefined;
	if (end.frame) return end.absolute;
	return end.absolute > 0n ? end.absolute - 1n : undefined;
}

// Whether a live join with a Range ID below `before` still awaits its SUBSCRIBE_START. A refresh
// asked meanwhile can land its fresh group here ahead of that answer, superseding the cached group
// the joiner is owed first. A join already placed needs no answer. Mirrors the Rust
// `SubStream::joining`.
function joining(entry: SubscribeEntry, before: bigint): boolean {
	for (const [id, range] of entry.live.entries())
		if (id < before && range.start?.live !== undefined && !entry.starts.has(id)) return true;
	return false;
}
