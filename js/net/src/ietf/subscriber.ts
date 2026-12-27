import { Duration, yieldNow } from "@moq/clock";
import { type Dispose, type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import * as announce from "../announced.ts";
import type { Grant } from "../auth.ts";
import type { AuthSession } from "../auth_session.ts";
import { changes, members } from "../auth_tally.ts";
import * as broadcast from "../broadcast.ts";
import { Edges } from "../cache.ts";
import type { Goaway } from "../connection/goaway.ts";
import { draining, type Liveness } from "../connection/liveness.ts";
import { BroadcastCache } from "../consume.ts";
import type * as datagram from "../datagram.ts";
import * as DatagramStream from "../datagram_stream.ts";
import {
	closeError,
	closeReason,
	error,
	NotFound,
	ProtocolViolation,
	reason,
	SessionCode,
	StreamCode,
	Stream as StreamError,
	sessionCause,
	TimestampMismatch,
	unauthorized,
} from "../error.ts";
import { askedAlone, type FillGroups, fillChanged, type Requests, wantedRuns } from "../fill.ts";
import type * as netGroup from "../group.ts";
import { Cost, routesEqual, UNKNOWN_HOP, type WireRoute, withDraining } from "../hop.ts";
import { dropHole, finalKey, hiddenBelow, hooks, runGaps } from "../internal.ts";
import type { Lister } from "../listing.ts";
import * as Mint from "../mint.ts";
import * as Path from "../path.ts";
import { receiveFrame, skipPayload } from "../payload.ts";
import { type Cursor, Reader, type Stream } from "../stream.ts";
import { Tail } from "../tail.ts";
import type { Timescale, Timestamp } from "../time.ts";
import type * as track from "../track.ts";
import { untilAborted } from "../util/abort.ts";
import { closeUnwanted } from "../util/announce.ts";
import { Count } from "../util/count.ts";
import { Deadline } from "../util/deadline.ts";
import { abandoned as demandAbandoned, isAbandoned, unwanted } from "../util/demand.ts";
import { min, UNBOUNDED } from "../util/key.ts";
import { LIMITS, type Limits, SlotMap, Slots } from "../util/limits.ts";
import { Budget } from "../util/yield.ts";
import { bounded, latestAt, placedAsTimes, rangesPolicy, wireHeld, wireSpan } from "../window.ts";
import { wireOf } from "../wire.ts";
import { DuplicateTrackAlias, RetiredTrackAlias, TrackAliases } from "./aliases.ts";
import * as Cluster from "./cluster.ts";
import { ObjectDatagram } from "./datagram.ts";
import { requestReason, SubscribeRefused, tokenRefusal } from "./error.ts";
import { Fetch, FetchHeader, FetchOk } from "./fetch.ts";
import { isDraft20 } from "./filter.ts";
import { Join } from "./join.ts";
import * as Message from "./message.ts";
import * as Namespace from "./namespace.ts";
import {
	decodeFetchObject,
	decodeObjectProperties,
	EndOfRange,
	EndOfTrackProperties,
	Frame,
	type Group as GroupMessage,
	hasGroupEnd,
	ObjectIdGap,
	objectDeltaBias,
	objectTime,
	statusDefined,
} from "./object.ts";
import { Parameters } from "./parameters.ts";
import type { PeerSetup } from "./peer.ts";
import { DEFAULT_WIRE, fromWire, toWire } from "./priority.ts";
import type { Properties } from "./properties.ts";
import { type Publish, PublishDone, PublishDoneStatus, publishDoneClean } from "./publish.ts";
import { type AdvertParams, type PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { RangeFetch } from "./range.ts";
import { RequestError, RequestOk } from "./request.ts";
import { type Framed, malformed, RequestStream, refuseReserved, refuseUpdate } from "./request_stream.ts";
import type { Session } from "./session.ts";
import { joinFilter, Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import { SubscribeNamespace, SubscribeNamespaceEntry, SubscribeNamespaceEntryDone } from "./subscribe_namespace.ts";
import { MalformedAuthToken, tokenIntoRequest } from "./token.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { isDraft23 } from "./version.ts";

/**
 * Refuse a track whose answer carries a Mandatory Track Property, which may be neither
 * processed nor forwarded: cancel the request and fail the local read NOT_SUPPORTED.
 */
function checkProperties({ mandatory }: Properties, request: RequestStream): void {
	if (mandatory === undefined) return;
	request.abort(new StreamError(StreamCode.Cancel, { message: "cancel" }));
	throw new StreamError(StreamCode.NotSupported, {
		message: `unsupported Mandatory Track Property: 0x${mandatory.toString(16)}`,
	});
}

/** What TRACK_STATUS_OK or FETCH_OK says of a track. */
type Learned = Pick<TrackStatusOk, "largest" | "properties">;

/** A track not known yet, and the fetches sent alongside its TRACK_STATUS. */
interface Learning {
	/** What the first FETCH_OK says of the track. */
	track: Once<Learned>;
	/** How many fetches are out. */
	fetches: Signal<number>;
}

/** A fetch stream the head cannot be stitched from, which costs only that head. */
class JoinUnsupported extends Error {
	constructor(message: string) {
		super(message);
		this.name = "JoinUnsupported";
	}
}

// A live subscription, as the track alias its data streams name resolves to.
type Subscription = {
	datagrams?: { producer: datagram.Producer; dispose: Dispose };
	// The write side incoming group streams are routed into.
	track: track.Producer;
	// The group streams received, so the subscription can wait for the ones PUBLISH_DONE
	// says are still owed.
	tail: Tail;
	// The track's exclusive end, once an END_OF_TRACK declares it.
	end?: bigint;
	// The join of SUBSCRIBE_OK's Largest group, whose head a draft-18 joining FETCH or a
	// draft-22 fill brings.
	join?: Join;
	// The track's ID_TIMESCALE, the units of its Group IDs and Object IDs (`DTS - Group ID`,
	// sparse IDs + TIMESTAMP_TIE), which time the head's fetch objects too.
	timescale?: Timescale;
	// The request IDs the head's fetch stream may name, registered until the subscription ends.
	fetchIds: bigint[];
};

/** Both model kinds share this alias; group and datagram receive paths route to their own producer. */
type Binding = Subscription;

// Out-parameter for #openSubscribe: lets the caller observe partial progress
// (stream opened, trackAlias registered) so it can clean up a failed or abandoned setup
// even before the setup promise settles.
type SubscribeSetupState = {
	stream?: RequestStream;
	// The accepted subscription, which a registered alias names.
	subscription?: Subscription;
	registeredAlias?: bigint;
	/** The alias binding {@link registeredAlias} names, so cleanup retires that same object. */
	binding?: Binding;
	requests?: Requests;
	/**
	 * Aborts once the caller has given up. An open still waiting leaves the line, and setup
	 * checks it once the stream exists so a request opened after cancellation still unwinds:
	 * nothing else settles setup if the peer has gone quiet, and the cleanup that fired first
	 * saw no stream to tear down.
	 */
	cancel: AbortController;
	/**
	 * Whether the publisher answered with an error. It has torn the request down already, so
	 * there is nothing left to cancel and ours ends cleanly.
	 */
	rejected?: boolean;
	/** Hands a draft-22 fill stream that overtook SUBSCRIBE_OK the subscription it heads, or nothing. */
	fill?: (subscription: Subscription | undefined) => void;
};

/** An announced path: each live advertisement referencing it, oldest first, and the route it holds. */
type Announced = { adverts: { id: number; route: WireRoute }[]; route: WireRoute };

/** A local announce reader's filter: the prefix it asked for, and its hidden and covering opt-ins. */
type Filter = { prefix: Path.Valid; hidden: boolean; covering: boolean };

/** A local announce reader: its filter, and what settles once its request is off the wire. */
type Asking = Filter & { gone?: Promise<void> };

/** Whether a reader with `filter` sees an announcement at `path`; never one holding a `*`, which no origin accepts. */
function sees(filter: Filter, path: Path.Valid): boolean {
	return (
		(Path.hasPrefix(filter.prefix, path) || (filter.covering && Path.hasPrefix(path, filter.prefix))) &&
		!path.includes("*") &&
		(filter.hidden || !hiddenBelow(filter.prefix, path))
	);
}

/**
 * The group a SUBSCRIBE asks from, undefined for a live join. A range from the oldest group is
 * history, so it asks from group 0 and the publisher delivers the backlog it holds: a wire without
 * ranges can't name the oldest any other way. Mirrors the Rust `wire_start`.
 */
function wireStart(ranges: readonly track.Range[]): bigint | undefined {
	// Only a time start can be empty, so every range from the oldest group delivers something.
	if (ranges.some((range) => range.start === undefined)) return 0n;
	return wireSpan(ranges).start;
}

/**
 * Skip the `gap` keys just below the group at `key`, as an object's Prior Group ID Gap says
 * none of them will ever exist, through the path a lite SUBSCRIBE_SKIP takes. Best effort: a
 * publisher that sends none leaves those keys to arrive or be given up.
 */
function skipPrior(track: track.Producer, key: bigint, gap: bigint): void {
	if (gap > key) {
		throw new StreamError(StreamCode.MalformedTrack, {
			message: `Prior Group ID Gap ${gap} reaches below group 0 from group ${key}`,
		});
	}
	// A group that arrived was produced after all: it keeps the group, and the session goes on.
	const [cached] = hooks.skipTrackGroups(track, key - gap, key);
	if (cached) {
		console.warn(
			`protocol error: a Prior Group ID Gap of ${gap} at group ${key} covers group ${cached.start}, which arrived; keeping it`,
		);
	}
}

/**
 * Handles subscribing to broadcasts using moq-transport protocol.
 * Each request rides its own bidi stream.
 *
 * @internal
 */
export class Subscriber {
	#streamSources = new WeakMap<track.Request, broadcast.Consumer>();
	#datagramRequests = new WeakMap<
		broadcast.Consumer,
		Map<string, { request: datagram.Request; accepted: Once<true> }>
	>();
	#session: Session;

	// The transport, so a request cut off by the session's close ends with the session's
	// error. Optional for tests that drive a bare session.
	#quic?: WebTransport;

	// The Hop IDs this session declared; see {@link Cluster}. What the peer declared is what
	// says whether an advertisement carries a hop path, and ours is what a path looping back
	// to us contains.
	#cluster?: Cluster.Hops;

	// Publisher-chosen aliases used by incoming group streams.
	#aliases = new TrackAliases<Binding>();
	#receiveYield?: Promise<void>;

	// Each track's ID_TIMESCALE Track Property from SUBSCRIBE_OK, the units of its Group IDs and
	// Object IDs. A track missing from this map declared no timeline.
	#timing = new Map<bigint, Timescale>();

	// The requests a fetch stream may answer, mapped to the subscription whose head it brings:
	// a draft-18 joining FETCH's own request ID, or a draft-22 SUBSCRIBE's, whose fill can
	// overtake SUBSCRIBE_OK and so waits on it. A fetch stream needs no track alias.
	#fetches = new Map<bigint, Promise<Subscription | undefined>>();
	#ranges = new Map<bigint, Promise<RangeFetch | undefined>>();
	#joins = new WeakMap<track.Producer, Join>();

	// Dedup consumed broadcasts per path: repeat consume() calls share one subscription.
	#consumes = new BroadcastCache();
	// What the live edges of every track received on the session may hold.
	#edges: Edges;
	// Track producers currently owned by this session, so teardown can abort each with its fatal error.
	#tracks = new Set<track.Producer>();
	// Those whose subscription ended cleanly, with whether a fill still owes them history.
	#ended = new Map<track.Producer, () => boolean>();
	// Keep each response until its terminal state has been applied to the track.
	#responses = new Map<Promise<void>, Tail>();
	#streamsEnded = false;

	// Every announced path, with the live advertisements that reference it.
	//
	// A peer may advertise one namespace twice on a session: an unsolicited
	// PUBLISH_NAMESPACE and an inline NAMESPACE answering our own SUBSCRIBE_NAMESPACE are
	// two messages about one source, which the MoQ Solicit draft requires us to tolerate.
	// Tracking each is what keeps the second from duplicating the announce and the first
	// to end from retracting what the other still holds. A publisher replacing its identity
	// withdraws one advertisement and makes another, on separate streams that
	// can arrive in either order, so the newest stands until it goes and an update to an
	// older one changes nothing. Each live wire advertisement holds an announce slot,
	// even while its route loops back through us and is absent from this derived map.
	#announced = new Map<Path.Valid, Announced>();
	#announceSlots: Slots;

	// Names each advertisement the peer makes, so a later update or withdrawal finds its own.
	#nextAdvert = 0;

	// Any consumers that want each new announcement, keyed by their local filter, until
	// their request is off the wire.
	#announcedConsumers = new Map<announce.Producer, Asking>();

	// What the peer's SETUP declared, awaited only where a negotiated option is needed.
	#peerSetup: Promise<PeerSetup | undefined>;

	// Whether this session's routes rank last: the session departs or its peer went stale.
	#draining: Getter<boolean>;
	// The drain state every route through this session carries: what a route announced anew
	// takes and what a change is compared against, so a flip between the two never strands one.
	#drain: boolean;
	// The session's subscriptions and fetches, which the ones this side asks for join.
	#work: Count;
	// The announce requests whose initial set the peer has yet to deliver.
	#announcing: Count;
	// Our grant: a subscription it stops covering is cancelled. Undefined until
	// the peer answers, which allows everything.
	#grant?: Getter<Grant | undefined>;
	#auth?: AuthSession;
	// What crossing this link costs and how it ranks, carried by every route through it.
	#link: { cost: Cost; priority: number };

	/**
	 * Creates a new Subscriber instance.
	 *
	 * @internal
	 */
	constructor({
		session,
		quic,
		cluster,
		hidden = false,
		peerSetup,
		goaway,
		liveness,
		work,
		announcing,
		grant,
		auth,
		limits = LIMITS,
		link = { cost: Cost.zero, priority: 0 },
	}: {
		/** The session abstraction for bidi streams and request IDs. */
		session: Session;
		/** The transport the session runs on. */
		quic?: WebTransport;
		/** The Hop IDs the SETUP exchange settled (MoQ Cluster). */
		cluster?: Cluster.Hops;
		/** Whether the peer understands the HIDDEN parameter (MoQ Hidden). */
		hidden?: boolean;
		/** Deferred peer SETUP, resolved once the peer's SETUP stream is read. */
		peerSetup?: Promise<PeerSetup | undefined>;
		/** Settles when the session departs, by the peer's GOAWAY or our leaving, which ranks its routes last. */
		goaway?: GetPromise<Goaway>;
		/** The peer's liveness, on a transport that probes it: stale ranks routes last until heard. */
		liveness?: Getter<Liveness>;
		/** The session's subscriptions and fetches, which the ones this side asks for join. */
		work?: Count;
		/** The announce requests whose initial set the peer has yet to deliver. */
		announcing?: Count;
		/** The union of our tokens' grants, which bounds what we subscribe to. */
		grant?: Getter<Grant | undefined>;
		auth?: AuthSession;
		/** What the peer may make the session hold. */
		limits?: Limits;
		/** What crossing this link costs and how it ranks. Defaults to free and neutral. */
		link?: { cost: Cost; priority: number };
	}) {
		this.#session = session;
		this.#link = link;
		this.#quic = quic;
		this.#edges = new Edges(limits.liveEdges);
		this.#announceSlots = new Slots(limits.announces, { quic, reason: "too many announcements" });
		this.#cluster = cluster;
		this.#peerSetup =
			peerSetup ??
			Promise.resolve({
				hidden,
				activeCount: false,
				cluster,
				linkCost: link.cost,
			});
		this.#work = work ?? new Count();
		this.#announcing = announcing ?? new Count();
		this.#grant = grant;
		this.#auth = auth;
		// A draining peer usually stops publishing namespaces, and a stale one says nothing, so
		// rank its routes last from the session's state itself, and restore them once a stale
		// peer is heard. Waiting for another message would leave the route primary until close.
		// Requests keep opening here until a replacement session's route outranks this one,
		// deliberately past draft-22 section 9.2's SHOULD NOT: refusing them would fail
		// requests that land before the replacement is up.
		this.#draining = draining(goaway, liveness);
		this.#drain = this.#draining.peek();
		// Let go once the session ends: a caller may hold its `liveness` long after.
		const stop = this.#draining.subscribe(() => this.#redrain());
		void quic?.closed.then(stop, stop);
	}

	#applyPeer(peer: PeerSetup): void {
		this.#cluster = peer.cluster;
		this.#link = { cost: peer.linkCost, priority: this.#link.priority };
	}

	// A route ranks below every available one, at its real cost, while this session drains.
	// moq-transport carries no drain of its own, so it drains exactly while the session does.
	#drained(route: WireRoute): WireRoute {
		return withDraining(route, this.#drain);
	}

	// Re-rank every live advertisement once the session's drain state moved.
	#redrain(): void {
		const drain = this.#draining.peek();
		if (drain === this.#drain) return;
		this.#drain = drain;
		for (const [path, info] of this.#announced) {
			this.#settleAnnounce(path, info);
		}
	}

	// Whether our grant no longer lets us subscribe to `broadcast`. No grant yet allows it.
	#denied(broadcast: Path.Valid): boolean {
		return members(this.#grant, "subscribe")?.matches(broadcast) === false;
	}

	/**
	 * Whether an advertisement is ours coming back: its hop path already ran through us, so
	 * subscribing via it would route us back to ourselves.
	 *
	 * A conforming peer withholds these (it knows our Hop ID), so this is the backstop that
	 * keeps a mesh working when one member does not. A session that negotiated nothing
	 * carries no path, and there is nothing to check.
	 */
	#reflected(advert: Cluster.Advert | undefined): boolean {
		return advert !== undefined && this.#cluster !== undefined && Cluster.loops(advert, this.#cluster.self);
	}

	/**
	 * The route an advertisement carries, before it is minted an identity: its path, or the
	 * anonymous mark, at its cost plus this link's, ranked at this link's priority.
	 */
	#route({ cluster }: AdvertParams): WireRoute {
		const { hops, cost } = cluster ?? { hops: [UNKNOWN_HOP], cost: Cost.zero };
		return { hops: [...hops], cost: Cost.charged(cost, this.#link.cost), priority: this.#link.priority };
	}

	/**
	 * Gets an announced reader for the routes at or beneath `prefix`. Paths are relative to
	 * the session, not the prefix.
	 *
	 * The peer is asked with SUBSCRIBE_NAMESPACE regardless of what it declared, and an
	 * unsolicited PUBLISH_NAMESPACE lands here too, so a peer that only tells and one
	 * that only answers are both discovered.
	 *
	 * Hidden routes (a `.`-prefixed segment below the prefix) are left out unless
	 * `options.hidden` opts in. The opt-in rides the SUBSCRIBE_NAMESPACE when the peer
	 * understands it (MoQ Hidden); the rule is also applied here, since an unsolicited
	 * PUBLISH_NAMESPACE or a peer that never heard of it hides nothing.
	 *
	 * Only routes at or beneath `prefix` are reported, unless `options.covering` also asks for
	 * those above it.
	 *
	 * The request goes out once every overlapping request already closed here is off the
	 * wire, so a peer that refuses overlapping requests never sees this one beside them.
	 */
	wireRoutes(prefix: Path.Valid = Path.empty(), options?: announce.RouteOptions): announce.WireRoutes {
		// Refuse a prefix no request can carry before any reader registers for it.
		Path.Prefix.parse(prefix);
		Path.encode(prefix);
		const filter: Asking = {
			prefix,
			hidden: options?.hidden ?? false,
			covering: options?.covering ?? false,
		};

		// The overlapping requests on their way out, such as the narrower ones an exclusive
		// discovery just closed for this one. Those still open overlap it only where the
		// caller holds both on purpose. One whose last reader just closed is leaving even
		// before its producer closes.
		const blockers: Promise<void>[] = [];
		for (const [other, { prefix: asked, gone }] of this.#announcedConsumers) {
			if (gone === undefined || (other.wanted.peek() && other.closed.peek() === undefined)) continue;
			if (Path.hasPrefix(asked, prefix) || Path.hasPrefix(prefix, asked)) blockers.push(gone);
		}

		// A stream carries one route per path here, whatever the reader asked.
		const announced = new announce.Producer({ announcing: options?.announcing });
		for (const [active, info] of this.#announced) {
			if (!sees(filter, active)) continue;
			announced.append({
				prefix: active,
				kind: "start",
				route: info.route,
			});
		}
		this.#announcedConsumers.set(announced, filter);
		const consumer = announced.consume();
		// The last reader leaving ends the stream, which cancels the request.
		closeUnwanted(announced);

		filter.gone = this.#runAnnounced(announced, prefix, filter.hidden, blockers).finally(() => {
			this.#announcedConsumers.delete(announced);
			announced.close();
		});

		return consumer;
	}

	/**
	 * Record one more advertisement for a path, returning the id that names it. Consumers
	 * hear `start` for the first; a later one stands as the newest (see `#settleAnnounce`).
	 */
	#attachAnnounce(path: Path.Valid, route: WireRoute): number {
		const id = this.#nextAdvert++;
		const existing = this.#announced.get(path);
		if (existing) {
			existing.adverts.push({ id, route });
			this.#settleAnnounce(path, existing);
			return id;
		}
		// moq-transport carries no identity, so each namespace the peer advertises anew is a
		// stream of its own, even one it advertised before on this session.
		route = { ...route, identity: Mint.fresh(), epoch: 0n };
		const entry: Announced = { adverts: [{ id, route }], route: this.#drained(route) };
		route = entry.route;
		this.#announced.set(path, entry);
		this.#consumes.announce(path, entry, route);

		console.debug(`announced: broadcast=${path} active=true`);
		for (const [consumer, filter] of this.#announcedConsumers) {
			// A consumer that closed stays registered until its request is off the wire.
			if (!sees(filter, path) || consumer.closed.peek() !== undefined) continue;
			consumer.append({ prefix: path, kind: "start", route });
		}
		return id;
	}

	/** Replace the route of advertisement `id`, which moves the path only while it is the newest. */
	#updateAnnounce(path: Path.Valid, id: number, route: WireRoute) {
		const existing = this.#announced.get(path);
		const advert = existing?.adverts.find((advert) => advert.id === id);
		if (existing === undefined || advert === undefined) return;
		advert.route = route;
		this.#settleAnnounce(path, existing);
	}

	/**
	 * Route a path by its newest live advertisement. A no-op when that changed nothing.
	 * Otherwise consumers hear `update` for new hops or cost, so a forwarder can reprice
	 * without retracting, and the shared consume stays.
	 */
	#settleAnnounce(path: Path.Valid, existing: Announced) {
		const newest = existing.adverts.at(-1);
		if (newest === undefined) return;
		// Every advertisement of a path the peer holds is the stream its first one named.
		const { identity, epoch } = existing.route;
		const route = this.#drained({ ...newest.route, identity, epoch });
		if (routesEqual(existing.route, route)) return;
		existing.route = route;
		this.#consumes.announce(path, existing, route, false);
		console.debug(`announced: broadcast=${path} rerouted`);
		for (const [consumer, filter] of this.#announcedConsumers) {
			// A consumer that closed stays registered until its request is off the wire.
			if (!sees(filter, path) || consumer.closed.peek() !== undefined) continue;
			consumer.append({ prefix: path, kind: "update", route });
		}
	}

	/**
	 * Drop advertisement `id` for a path, retracting it only once the last one goes.
	 */
	#detachAnnounce(path: Path.Valid, id: number, ended: boolean) {
		const existing = this.#announced.get(path);
		const index = existing?.adverts.findIndex((advert) => advert.id === id) ?? -1;
		if (existing === undefined || index === -1) return;
		existing.adverts.splice(index, 1);
		if (existing.adverts.length > 0) {
			// The newest went while an older one stands: that one is what remains.
			this.#settleAnnounce(path, existing);
			return;
		}

		this.#announced.delete(path);

		// The path is gone, so stop sharing its broadcast: a holder outliving the publisher
		// would otherwise hand the dead generation to whoever consumes the path next.
		this.#consumes.withdraw(path, existing);
		console.debug(`announced: broadcast=${path} active=false`);

		for (const [consumer, filter] of this.#announcedConsumers) {
			// A consumer that closed stays registered until its request is off the wire.
			if (!sees(filter, path) || consumer.closed.peek() !== undefined) continue;
			// Only the peer's withdrawal ends the route; losing its stream or path lets it go.
			consumer.append({
				prefix: path,
				kind: ended ? "end" : "offline",
				route: existing.route,
			});
		}
	}

	// Close with this code before the session's own close, which would send a clean one, as
	// the connection does for its own violations.
	#fail(code: SessionCode, reason: string) {
		try {
			this.#quic?.close({ closeCode: code, reason: closeReason(reason) });
		} catch {
			// Already closed.
		}
		this.#session.close();
	}

	/** Abort every track this session is receiving. */
	close(err: Error): void {
		this.#aliases.close(err);
		for (const producer of this.#tracks) {
			if (this.#ended.has(producer)) this.#closeEnded(producer, err);
			else hooks.abortTrack(producer, err);
		}
		this.#tracks.clear();
	}

	// Close a copy that outlived its subscription. One owed no history is whole as it stands; otherwise
	// its readers get `err`, though the track ended, rather than take what they have for all of it.
	#closeEnded(producer: track.Producer, err: Error): void {
		if (this.#ended.get(producer)?.()) hooks.cutTrack(producer, err);
		else hooks.releaseTrack(producer);
	}

	/** Wait for subscription responses and their counted data streams to settle. */
	async drain(err: Error, streams: Iterable<Promise<void>>): Promise<void> {
		this.#aliases.close(err);
		// No FETCH streams remain. Wake tails waiting for a missing head, but let
		// other buffered groups finish before aborting the incomplete tracks.
		const incomplete: track.Producer[] = [];
		for (const producer of this.#tracks) {
			const join = this.#joins.get(producer);
			if (!join) continue;
			incomplete.push(producer);
			join.cancel(err);
		}
		await Promise.all(streams);
		for (const producer of incomplete) hooks.abortTrack(producer, err);
		// Every accepted group has finished reading. Even an unknown Stream Count
		// can no longer be followed by another stream, so end the grace now.
		this.#streamsEnded = true;
		for (const tail of this.#responses.values()) tail.touch();
		await Promise.allSettled(this.#responses.keys());
	}

	async #runAnnounced(
		announced: announce.Producer,
		prefix: Path.Valid,
		wantHidden: boolean,
		blockers: Promise<void>[],
	): Promise<void> {
		const version = this.#session.version;

		// Suffixes live on this stream, with the advertisement each holds,
		// so a repeat is recognized as an update to it rather than a second one, which would leak.
		// An advertisement stays live on the wire until its NAMESPACE_DONE, even while its
		// route is detached (`id` unset) for looping back through us.
		const live = new SlotMap<Path.Valid, { id?: number }>(this.#announceSlots);

		// Set once `release` has given back everything this stream held. The read loop is not
		// awaited when the local consumer closes first, and the stream keeps delivering what
		// the peer sends until it ends its half, so an entry can still decode afterwards.
		// Attaching one then would take a reference nobody is left to release, pinning the
		// path for the session.
		let released = false;
		let unmarked: Dispose | undefined;

		// The stream owns every advertisement it carried, so give them back however it ends:
		// as the request starts leaving, a decode error, or the peer resetting it. Closing the
		// stream withdraws nothing, which NAMESPACE_DONE is for, so they go offline. Without
		// this each namespace keeps its count and the source never detaches, which would pin
		// the path for the session even after the other source withdrew.
		const release = () => {
			released = true;
			for (const [path, held] of live) {
				if (held.id !== undefined) this.#detachAnnounce(path, held.id, false);
			}
			live.clear();
		};

		// A peer that refuses overlapping requests would refuse this one while it still holds
		// a request this overlaps, so wait for those to leave the wire. A consumer that leaves
		// meanwhile sends nothing.
		if (blockers.length > 0) {
			await race([Promise.allSettled(blockers), announced.closed]);
			if (announced.closed.peek() !== undefined) return;
		}

		// Sending HIDDEN to a peer that did not declare MoQ Hidden fails decoding there, so
		// wait for its SETUP when hidden routes are asked for, as Rust's `poll_subscribe_namespace` does.
		let hidden = false;
		if (wantHidden) {
			const peer = await race([this.#peerSetup, announced.closed.then(() => undefined)]);
			if (!peer || announced.closed.peek() !== undefined) return;
			this.#applyPeer(peer);
			hidden = peer.hidden;
		}

		// A consumer that leaves while waiting on request-ID credit takes no ID, so a granted one
		// never opens a request nobody wants.
		const left = new AbortController();
		void announced.closed.then(() => left.abort());
		let requestId: bigint | undefined;
		try {
			requestId = await this.#session.nextRequestId(left.signal);
		} catch (err) {
			if (left.signal.aborted) return;
			throw err;
		}
		if (requestId === undefined) return;

		try {
			const deadline = new Deadline();
			const request = await deadline.wait(RequestStream.open(this.#session, deadline, { quic: this.#quic }));

			const run = async () => {
				const token = this.#credential();
				const msg = new SubscribeNamespace({ namespace: prefix, requestId, hidden, token });
				await Message.write(request.writer, SubscribeNamespace.id, msg, version);
				console.debug(`subscribe_namespace written: requestId=${requestId}`);

				// End the request, settling once it is off the wire. `reading` is whatever reads
				// the stream now, which has to finish before anything else may.
				const end = async (reading: Promise<unknown>) => {
					release();
					// A request on another stream can overtake the cancel, so this one is off the
					// wire only once the peer ends its half. What it sends meanwhile is dropped.
					request.cancel();
					await reading.catch(() => undefined);
					try {
						while ((await request.next()) !== undefined) {}
					} catch {
						// Reset, or the session ended.
					}
					request.close();
				};

				// Resolves to how many NAMESPACEs make up the initial set (MoQ Active Count).
				const response = (async () => {
					const framed = await request.next();
					if (framed === undefined) throw new Error("namespace stream ended before its response");
					if (framed.type === RequestOk.id) {
						const ok = await RequestOk.decode(framed.reader, version);
						// Without a count, the answer is the best boundary there is.
						// Nothing says when that set is in, so the request owes it for as long as it lasts.
						if (ok.parameters.activeCount === undefined) unmarked = this.#announcing.hold();
						return ok.parameters.activeCount ?? 0;
					}
					// A well-formed refusal already ended the request, so end ours cleanly before
					// failing it. Anything else leaves the stream for the reset.
					if (framed.type === RequestError.id) {
						this.#refused(token, await RequestError.decode(framed.reader, version));
						request.close();
					}
					throw new Error(`SubscribeNamespace rejected: typeId=0x${framed.type.toString(16)}`);
				})();
				// A consumer that leaves before the peer answers ends the request now, not on the answer.
				const answered = await race([response, announced.closed.then(() => undefined)]);
				if (answered === undefined) {
					await end(response);
					return;
				}
				let initial = answered;
				const renewals = this.#renewNamespace(request, token);

				// Loop reading Namespace/NamespaceDone entries
				let peerApplied = wantHidden;
				const readLoop = (async () => {
					for (;;) {
						if (initial === 0) announced.synced();

						const framed = await request.next();
						// Ending: `end` drains the rest.
						if (released) break;
						// The peer ended it, so what arrived is all it will report.
						if (framed === undefined) {
							announced.synced();
							break;
						}
						const msgType = framed.type;

						if (msgType === SubscribeNamespaceEntry.id) {
							if (!peerApplied) {
								const peer = await race([this.#peerSetup, announced.closed.then(() => undefined)]);
								if (!peer || released) break;
								this.#applyPeer(peer);
								peerApplied = true;
							}
							const entry = await SubscribeNamespaceEntry.decode(framed.reader, version, {
								cluster: Cluster.negotiated(this.#cluster),
							});
							// Counted even when discarded below.
							if (initial > 0) initial -= 1;
							if (released) break;

							const path = Path.tryJoin(prefix, entry.suffix);
							if (path === undefined)
								throw new ProtocolViolation("announced namespace exceeds the path limits");
							const params = entry.params ?? {};
							const held = live.get(path);

							// The wire still holds a reflected advertisement until DONE, so charge
							// it before deciding whether its route can be used. Repeats keep the slot.
							if (held === undefined) live.set(path, {});

							// A repeat updates the advertisement in place, so one that now
							// loops back through us has taken a route we can't subscribe
							// over: the path is gone even though the message says active.
							if (this.#reflected(params.cluster)) {
								console.debug(`dropping reflected namespace: broadcast=${path}`);
								if (held?.id !== undefined) this.#detachAnnounce(path, held.id, false);
								live.set(path, {});
								continue;
							}

							// A repeat updates HOP_PATH and ROUTE_COST in place. Only the first is a new path.
							const route = this.#route(params);
							if (held?.id !== undefined) {
								this.#updateAnnounce(path, held.id, route);
							} else {
								live.set(path, { id: this.#attachAnnounce(path, route) });
							}
						} else if (msgType === SubscribeNamespaceEntryDone.id) {
							const entry = await SubscribeNamespaceEntryDone.decode(framed.reader, version);
							if (released) break;
							const path = Path.tryJoin(prefix, entry.suffix);
							if (path === undefined)
								throw new ProtocolViolation("announced namespace exceeds the path limits");

							const held = live.get(path);
							live.delete(path);
							if (held?.id !== undefined) this.#detachAnnounce(path, held.id, true);
						} else if ((msgType === RequestOk.id || msgType === RequestError.id) && renewals.owed() > 0) {
							// The answer to a renewal. A refused one leaves the request to the peer,
							// which ends it once the credential it holds lapses.
							if (msgType === RequestOk.id) await RequestOk.decode(framed.reader, version);
							else this.#refused(renewals.token(), await RequestError.decode(framed.reader, version));
							renewals.answered();
						} else {
							throw new Error(
								`unexpected message on subscribe_namespace stream: 0x${msgType.toString(16)}`,
							);
						}
					}
				})();

				// The race below can end through the consumer's close while a message that
				// already arrived is still decoding, which leaves the loop with nothing
				// awaiting it: a violation decoded after that still closes the session.
				// An advertisement is decoded here rather than in the session dispatch, so
				// this is the only place a malformed one surfaces, and the cluster draft
				// requires closing the session over it: the peer would just repeat it on the
				// next SUBSCRIBE_NAMESPACE.
				readLoop.catch((err: unknown) => request.abort(err));

				// Wait for either the read loop or the announced to close
				try {
					await race([readLoop, announced.closed]);
				} finally {
					renewals.stop();
				}
				await end(readLoop);
			};
			await request.serve(run());
		} catch (err: unknown) {
			const e = error(err);
			console.warn(`subscribe_namespace error: ${reason(e)}`);

			// Abort the stream rather than letting the caller's `finally` close it cleanly.
			// A rejected namespace subscription is a failure, and a consumer that can't tell
			// it from "nothing is published under this prefix" waits forever on a broadcast
			// that will never be announced. Matches the lite subscriber.
			announced.close(e);
		} finally {
			unmarked?.();
			release();
		}
	}

	// Namespace admission and live renewals are local. Older relays can forward an
	// upstream token error on SUBSCRIBE, FETCH or TRACK_STATUS.
	#refused(token: Uint8Array | undefined, err: RequestError) {
		const code = tokenRefusal(err.errorCode);
		if (token && code !== undefined) this.#auth?.refusedCarried(token, SessionCode[code]);
	}

	/** The session credential a new request carries, if any. */
	#credential(): Uint8Array | undefined {
		return this.#auth?.sessionCredential.peek();
	}

	/**
	 * Renew a SUBSCRIBE_NAMESPACE that went out carrying `held` with REQUEST_UPDATE whenever the
	 * session credential changes, one at a time, since a previous-release acceptor renews only
	 * the request a token arrives on. The read loop reports each answer.
	 */
	#renewNamespace(request: RequestStream, held: Uint8Array | undefined) {
		const version = this.#session.version;
		const stop = new AbortController();
		let owed = 0;
		let sending = false;
		const send = async () => {
			const credential = this.#credential();
			if (sending || owed > 0 || held === undefined || credential === undefined || credential === held) return;
			sending = true;
			try {
				const requestId = await this.#session.nextRequestId(stop.signal);
				if (requestId === undefined || stop.signal.aborted) return;
				const parameters = new Parameters();
				tokenIntoRequest(parameters, credential);
				owed += 1;
				held = credential;
				await Message.write(
					request.writer,
					SubscribeUpdate.id,
					new SubscribeUpdate({ requestId, parameters }),
					version,
				);
			} catch {
				// The request is ending, or the session is.
				return;
			} finally {
				sending = false;
			}
			// The credential may have changed again while this one went out.
			void send();
		};
		const dispose = this.#auth?.sessionCredential.subscribe(() => void send());
		// It may have changed while the request awaited its answer.
		void send();
		return {
			owed: () => owed,
			token: () => held,
			answered: () => {
				owed -= 1;
				void send();
			},
			stop: () => {
				stop.abort();
				dispose?.();
			},
		};
	}

	/**
	 * Consumes a broadcast from the connection.
	 *
	 * Deduplicated per serving identity: repeat calls for the same path share one reference-counted
	 * broadcast (and one upstream subscription). The shared broadcast closes once every caller has
	 * closed its handle, so callers close normally.
	 */
	consume(path: Path.Valid): broadcast.Consumer {
		const identity = this.#consumes.identity(path);
		return this.#consumes.get(path, identity) ?? this.#createConsume(path, identity);
	}

	/** Consume a named broadcast directly over this session without coupling to announcement state. */
	consumeDirect(path: Path.Valid): broadcast.Consumer {
		const consumer = new ConsumeBroadcast();
		hooks.billBroadcast(consumer, this.#edges);
		// Registered before anyone can list the broadcast, so no reader syncs on an empty answer.
		void this.#refuseListing(wireOf(consumer).lister());
		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requested();
				if (!request) break;
				this.#streamSources.set(request, consumer);
				void this.#work.track(this.#runSubscribe(path, request, undefined));
			}
		})();
		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requestedDatagrams();
				if (!request) return;
				void this.#work.track(this.#runDatagram(consumer, request, undefined));
			}
		})();
		return consumer;
	}

	#createConsume(path: Path.Valid, identity: ReturnType<BroadcastCache["identity"]>): broadcast.Consumer {
		const consumer = new ConsumeBroadcast();
		hooks.billBroadcast(consumer, this.#edges);
		// Registered before anyone can list the broadcast, so no reader syncs on an empty answer.
		void this.#refuseListing(wireOf(consumer).lister());
		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requested();
				if (!request) break;
				this.#streamSources.set(request, consumer);
				void this.#work.track(this.#runSubscribe(path, request, identity.validity?.signal));
			}
		})();
		void (async () => {
			for (;;) {
				const request = await wireOf(consumer).requestedDatagrams();
				if (!request) return;
				void this.#work.track(this.#runDatagram(consumer, request, identity.validity?.signal));
			}
		})();
		return this.#consumes.insert(path, identity, consumer);
	}

	// moq-transport lists no tracks here: refuse each listing until the broadcast closes, since an
	// empty answer would claim the peer lists nothing.
	async #refuseListing(lister: Lister): Promise<void> {
		try {
			for (;;) {
				while (!lister.wanted.peek()) {
					if (lister.closed.peek() !== undefined) return;
					await race([Signal.race(lister.wanted, lister.closed)]);
				}
				lister.abort(new Error("@moq/net does not support track listing over moq-transport"));
			}
		} finally {
			lister.close();
		}
	}

	// The session is gone. If the transport has already closed, that close is the
	// error. A still-open transport, such as a GOAWAY drain, has no peer code yet,
	// so this does not wait for it. Either way the route failed, so a resumed track moves on.
	async #closedSession(): Promise<Error> {
		const closed = () => new StreamError(StreamCode.SessionClosed, { message: "session closed" });
		const quic = this.#quic;
		if (!quic) return closed();
		return Promise.race([
			closeError(quic),
			new Promise<Error>((resolve) => queueMicrotask(() => resolve(closed()))),
		]);
	}

	async #runSubscribe(
		broadcast: Path.Valid,
		request: track.Request,
		valid?: AbortSignal,
		known?: { producer: track.Producer; edge: bigint },
	) {
		const refused = unauthorized(broadcast);
		try {
			for (;;) {
				const ready = await this.#auth?.ready(broadcast, "subscribe", {
					signal: valid,
					until: () => demandAbandoned(request.demand()),
				});
				if (ready !== false) break;
				// Demand returning before we commit is not abandonment, matching the serving loop.
				if (!isAbandoned(request.demand())) continue;
				hooks.failRequest(request, new Error("subscribe abandoned before it was authorized"));
				return;
			}
		} catch (err) {
			hooks.failRequest(request, error(err));
			return;
		}
		if (this.#denied(broadcast)) {
			hooks.failRequest(request, refused);
			return;
		}

		// An info lookup alone reads no groups, so it asks for the track's status rather than subscribing.
		if (!known && (bounded(request.subscription?.ranges ?? [{}]) || !hooks.demandSubscribed(request.demand()))) {
			await this.#runHistory(broadcast, request, valid);
			return;
		}

		let requestId: bigint | undefined;
		try {
			valid?.throwIfAborted();
			// The allocator cancels its own wait.
			requestId = await this.#session.nextRequestId(valid);
		} catch (err) {
			hooks.failRequest(request, error(err));
			return;
		}
		if (requestId === undefined) {
			hooks.failRequest(request, await this.#closedSession());
			return;
		}

		console.debug(`subscribe start: id=${requestId} broadcast=${broadcast} track=${request.name}`);

		// Keep the request pending until SUBSCRIBE_OK supplies immutable track metadata.
		// Group streams already wait on the alias, so early data stays behind this response.
		// Wait for SUBSCRIBE_OK while the track is wanted, since the publisher may hold its
		// answer. State lets cancellation clean up streams and registration even if setup
		// finishes later.
		const state: SubscribeSetupState = { cancel: new AbortController() };
		const deadline = new Deadline();
		const setup = this.#openSubscribe(state, broadcast, request, requestId, deadline, known?.producer);

		// The publisher can be serving before it answers, so waiting only on the response
		// would miss the local side going away and leave it serving a track nobody reads.
		// Demand returning before we commit is not abandonment, matching the serving loop.
		const demand = request.demand();
		const waitAbandoned = async (): Promise<null> => {
			await demandAbandoned(demand);
			return null;
		};

		let stream: RequestStream;
		let subscription: Subscription;
		let binding: Binding;
		let trackAlias: bigint;
		// The SUBSCRIBER_PRIORITY the request went out with.
		let priority: number;
		// The session credential it went out with, if any.
		let token: Uint8Array | undefined;
		const abandoned = new Error("subscribe abandoned before it was accepted");
		try {
			// Returning demand keeps the same setup.
			const accepted = deadline.wait(setup);
			for (;;) {
				const result = await untilAborted(race([accepted, waitAbandoned()]), valid);
				if (result !== null) {
					stream = result.stream;
					subscription = result.subscription;
					binding = result.binding;
					trackAlias = result.alias;
					priority = result.priority;
					token = result.token;
					break;
				}
				if (hooks.demandReleased(demand).peek() === undefined && demand.wanted.peek()) continue;
				throw abandoned;
			}
			console.debug(`subscribe ok: id=${requestId} broadcast=${broadcast} track=${request.name}`);
		} catch (err) {
			// A violation on the stream already closed the session through it.
			// A control request that timed out is not late content, so it carries its own code.
			// Local abandonment must commit without yielding after the demand check.
			const e = err === abandoned ? abandoned : await sessionCause(this.#quic, err);
			if (known) hooks.refuseLive(known.producer, known.edge, e);
			else hooks.failRequest(request, e);
			console.warn(
				`subscribe error: id=${requestId} broadcast=${broadcast} track=${request.name} error=${reason(e)}`,
			);
			// Runs now for whatever is already open, and again if `setup` settles late.
			// Retirement is repeated because a late SUBSCRIBE_OK can register an alias after
			// the first pass. The request ends once, so repeated cleanup does nothing.
			const cleanup = () => {
				state.cancel.abort(e);

				// A fill stream waiting on SUBSCRIBE_OK gets nothing, and a head already started goes.
				state.fill?.(undefined);
				this.#fetches.delete(requestId);
				state.subscription?.join?.cancel(e);
				state.requests?.close();

				if (
					state.registeredAlias !== undefined &&
					state.binding &&
					this.#aliases.retire(state.registeredAlias, state.binding)
				) {
					this.#timing.delete(state.registeredAlias);
				}

				// A refusal already ended the request, so end ours cleanly: a reset would tell the
				// publisher we failed.
				if (state.rejected) state.stream?.close();
				else state.stream?.abort(e);
			};

			// Tear down what is already open rather than waiting on `setup`. A peer that
			// opened the stream and then went quiet never settles it, and deferring would
			// leave the request outstanding for the life of the session.
			cleanup();
			setup.then(cleanup, cleanup);
			return;
		}

		const producer = subscription.track;
		this.#tracks.add(producer);
		void hooks.trackReleased(producer).then(() => {
			this.#tracks.delete(producer);
			this.#ended.delete(producer);
		});
		// How many fills are being fetched.
		const fetches = new Signal(0);
		if (state.requests) void this.#runFills(broadcast, producer, state.requests, valid, undefined, fetches);
		let disposeGrant: Dispose | undefined;
		// Ends the joining FETCH with the subscription.
		const joining = new AbortController();
		// Whether the publisher ended the track, which leaves only its history to serve.
		let ended = false;
		const processed = Promise.withResolvers<void>();
		this.#responses.set(processed.promise, subscription.tail);
		try {
			if (subscription.join && !isDraft20(this.#session.version)) {
				void this.#runJoiningFetch(subscription, requestId, priority, joining.signal);
			}

			// Which terminal fired decides how the track closes, so tag them rather than
			// racing bare promises.
			const publisherEnded = Symbol("publisher");
			const localEnded = Symbol("local");
			const revokedEnded = Symbol("revoked");
			const idle = Symbol("idle");
			// History readers may still want the track once its live part is no longer read, so
			// this wake stops serving without the demand re-check `idle` takes.
			const historyEnded = Symbol("history");
			const historical = known
				? this.#historyOnly(producer, known.edge).then(() => historyEnded)
				: new Promise<never>(() => {});

			// Losing the grant ends the subscription, leaving the session alone.
			let revoke!: () => void;
			const revoked = new Promise<typeof revokedEnded>((resolve) => {
				revoke = () => resolve(revokedEnded);
			});
			disposeGrant = changes(this.#grant)?.subscribe(() => {
				if (this.#denied(broadcast)) revoke();
			});
			// The grant may have shrunk during setup, before this watcher existed.
			if (this.#denied(broadcast)) revoke();

			// Terminal conditions settle at most once (PublishDone, track close = local
			// unsubscribe, a revoked grant); race them once so the demand loop doesn't
			// re-subscribe each pass.
			const unanswered = new Signal<{ token?: Uint8Array } | undefined>(undefined);
			const publishDone = this.#runPublishDone(stream, subscription, broadcast, unanswered);
			const done = race([
				publishDone.then(() => publisherEnded),
				hooks.trackReleased(producer).then(() => localEnded),
				revoked,
			]);
			const stopped = Promise.withResolvers<void>();
			const updates = this.#runUpdates(
				stream,
				requestId,
				producer,
				{ priority, token },
				unanswered,
				race([done, stopped.promise]),
			);

			// Serve until a terminal condition fires or the last local subscriber leaves. The unused
			// wake is level-triggered: re-check demand so a subscriber that returns before we tear
			// down resumes on the same stream.
			let terminal = localEnded;
			const demand = producer.demand();
			for (;;) {
				const reason = await race([done, unwanted(demand).then(() => idle), historical]);
				if (reason === idle && hooks.demandReleased(demand).peek() === undefined && demand.wanted.peek())
					continue;
				terminal = reason;
				break;
			}

			// Close before the cancellation is written, not after: awaiting the write first
			// reopens the window the demand re-check above just closed, and a subscriber that
			// returned during it would be closed by this line. The lite subscriber closes
			// straight out of its loop for the same reason.
			if (known && terminal === publisherEnded && !hooks.trackFinished(producer)) {
				const largest = producer.largest();
				hooks.endTrack(producer, { group: largest ? largest.group + 1n : 0n, frame: 0 });
			}
			if (terminal === revokedEnded) {
				console.info(`subscription no longer authorized: broadcast=${broadcast} track=${request.name}`);
				hooks.abortTrack(producer, refused);
			} else {
				// The feed never brings the history below a live join, so an ended copy keeps serving fills.
				ended = !known && terminal === publisherEnded;
				if (ended) {
					this.#ended.set(
						producer,
						() => fetches.peek() > 0 || hooks.fillsOwe(producer, 0n, UNBOUNDED).length > 0,
					);
					hooks.settleTail(producer);
					if (hooks.trackFinished(producer)) hooks.finishReaders(producer);
				}
				// Only a received end declares one; a copy nobody wants anymore is released, not finished.
				else if (!known) hooks.releaseTrack(producer);
			}

			// Closing settled `done`, so an update still being written finishes and nothing starts
			// another. Its bytes must not interleave with the close.
			stopped.resolve();
			await updates;

			stream.close();
			console.debug(`subscribe close: id=${requestId} broadcast=${broadcast} track=${request.name}`);
		} catch (err) {
			stream.abort(err);
			const e = await sessionCause(this.#quic, err);
			if (known) hooks.refuseLive(producer, known.edge, e);
			else hooks.abortTrack(producer, e);
			console.warn(
				`subscribe error: id=${requestId} broadcast=${broadcast} track=${request.name} error=${reason(e)}`,
			);
		} finally {
			this.#responses.delete(processed.promise);
			processed.resolve();
			joining.abort();
			if (subscription.datagrams) {
				const shared = subscription.datagrams;
				shared.dispose();
				const closed = hooks.trackReleased(producer).peek();
				if (closed instanceof Error) hooks.abortDatagrams(shared.producer, closed);
				else if (hooks.trackFinished(producer)) shared.producer.finish();
				else shared.producer.close();
			}
			if (known) hooks.cacheTrack(producer);
			// A track end already settled the head; anything else leaves it for a later join.
			subscription.join?.cancel(new Error("subscription ended"));
			for (const id of subscription.fetchIds) this.#fetches.delete(id);
			disposeGrant?.();
			// Only the owner tears down the alias metadata: a later subscription may have
			// reclaimed the alias and installed its own timescale.
			if (this.#aliases.retire(trackAlias, binding)) this.#timing.delete(trackAlias);
		}
		if (ended) await this.#serveEnded(broadcast, producer, fetches);
	}

	// Keep a copy whose subscription ended serving fills for as long as anyone wants it, as the Rust
	// subscriber's `idle` does: a reader may only ask for the history it misses after the track ended.
	async #serveEnded(broadcast: Path.Valid, producer: track.Producer, fetches: Getter<number>): Promise<void> {
		const released = hooks.trackReleased(producer);
		const revoke = () => {
			if (this.#denied(broadcast)) this.#closeEnded(producer, unauthorized(broadcast));
		};
		const revoked = changes(this.#grant)?.subscribe(revoke);
		// The grant may have shrunk since the subscription's own watcher last mattered.
		revoke();
		try {
			const demand = producer.demand();
			// Without a declared end only the release ends its readers, so it waits for no more than the
			// history already asked.
			const serving = () => hooks.trackFinished(producer) || this.#ended.get(producer)?.();
			while (released.peek() === undefined && demand.wanted.peek() && serving())
				await Signal.race(demand.wanted, released, fetches);
			hooks.releaseTrack(producer);
		} finally {
			revoked?.();
		}
	}

	#needsLive(producer: track.Producer, edge: bigint): boolean {
		return !hooks.trackFinished(producer) && this.#wantsLive(producer, edge);
	}

	#wantsLive(producer: track.Producer, edge: bigint): boolean {
		if (!hooks.subscribing(producer).peek()) return false;
		const ranges = hooks.requested(producer).peek()?.ranges ?? [];
		if (!bounded(ranges)) return true;
		// Every range ends, at a time, so the end is known.
		return (wireSpan(ranges).end ?? 0n) > edge;
	}

	// An end the feed declares meanwhile stops nothing: its last groups may still be on their way, and
	// PUBLISH_DONE follows once they are all sent.
	async #historyOnly(producer: track.Producer, edge: bigint): Promise<void> {
		while (this.#wantsLive(producer, edge) && hooks.trackReleased(producer).peek() === undefined) {
			await Signal.race(hooks.requested(producer), hooks.subscribing(producer), hooks.trackReleased(producer));
		}
	}

	// A bounded read can be entirely below Largest, including on a finished track that refuses
	// SUBSCRIBE. Learn its properties without subscribing, then let its misses ask FETCHes.
	//
	// One-shot fetches go out meanwhile, reading their objects only once the track is known. A
	// FETCH_OK carries the same Track Properties, so a refused status still learns the track from
	// one: many relays answer FETCH but not TRACK_STATUS. Only once every fetch ends unanswered
	// does the refusal fail the request. Mirrors the Rust `TrackStatus`.
	async #runHistory(broadcast: Path.Valid, request: track.Request, valid?: AbortSignal) {
		const stop = new AbortController();
		const signal = valid ? AbortSignal.any([valid, stop.signal]) : stop.signal;
		const revoked = changes(this.#grant)?.subscribe(() => {
			if (this.#denied(broadcast)) stop.abort(unauthorized(broadcast));
		});
		let stream: RequestStream | undefined;
		let producer: track.Producer | undefined;
		const deadline = new Deadline();
		const learning: Learning = { track: new Once(), fetches: new Signal(0) };
		const requests = request.requests();
		const fills = this.#runFills(broadcast, hooks.queuedRequestProducer(request), requests, signal, learning);
		try {
			const setup = async () => {
				const id = await this.#session.nextRequestId(signal);
				if (id === undefined) throw await this.#closedSession();
				stream = await RequestStream.open(this.#session, deadline, { quic: this.#quic, signal });
				if (signal.aborted) {
					stream.abort(signal.reason);
					signal.throwIfAborted();
				}
				await Message.write(
					stream.writer,
					TrackStatusRequest.id,
					new TrackStatusRequest({
						requestId: id,
						trackNamespace: broadcast,
						trackName: request.name,
						token: this.#credential(),
					}),
					this.#session.version,
				);
				const response = await stream.next();
				if (response?.type === RequestError.id) {
					const err = await RequestError.decode(response.reader, this.#session.version);
					return new Error(
						requestReason(err.errorCode, err.reasonPhrase, "track_status", this.#session.version),
					);
				}
				if (response?.type !== TrackStatusOk.id) throw new ProtocolViolation("expected TRACK_STATUS_OK");
				let ok: TrackStatusOk;
				try {
					ok = await TrackStatusOk.decode(response.reader, this.#session.version);
				} catch (err) {
					throw malformed(err, "TRACK_STATUS_OK");
				}
				checkProperties(ok.properties, stream);
				return ok;
			};
			const learn = async (): Promise<Learned> => {
				const answer = await deadline.wait(setup());
				stream?.close();
				if (!(answer instanceof Error)) return answer;
				// Only the peer's own refusal can be answered by a FETCH_OK instead.
				for (;;) {
					const learned = learning.track.peek();
					if (learned) return learned;
					if (learning.fetches.peek() === 0) {
						// #runFills starts beside TRACK_STATUS. Give its already-queued first fill one
						// microtask to become a job before treating the refusal as final.
						await yieldNow();
						if (learning.fetches.peek() === 0) throw answer;
					}
					await Signal.race(learning.track, learning.fetches);
				}
			};
			const ok = await untilAborted(
				race([
					learn(),
					unwanted(request.demand()).then((): never => {
						throw new Error("history read abandoned");
					}),
				]),
				signal,
			);
			if (this.#denied(broadcast)) throw unauthorized(broadcast);
			const cache = ok.properties.maxCacheDuration;
			if (cache !== undefined && cache > BigInt(Number.MAX_SAFE_INTEGER))
				throw new RangeError("max cache duration exceeds safe milliseconds");
			const staged = hooks.stageRequest(request, {
				timescale: ok.properties.timescale,
				priority: fromWire(ok.properties.priority ?? DEFAULT_WIRE),
				// No MAX_CACHE_DURATION sets no publisher limit, not the authored default.
				maxAge: cache === undefined ? null : Duration.millis(Number(cache)),
				ietf: this.#session.version,
			});
			const tracked = staged.producer;
			producer = tracked;
			this.#tracks.add(tracked);
			void hooks.trackReleased(tracked).then(() => this.#tracks.delete(tracked));
			// A received copy, though only FETCH feeds it until a later widening opens SUBSCRIBE.
			hooks.historyTrack(producer);
			if (ok.largest) hooks.reportedGroup(producer, ok.largest.groupId);
			staged.commit();
			const subscribing = hooks.subscribing(producer);
			// Held while any reader is, a fetch apart from the demand included: the demand's ranges
			// only say what to ask upstream.
			const wanted = producer.demand().wanted;
			for (;;) {
				if (hooks.trackReleased(producer).peek() !== undefined) return;
				if (!wanted.peek()) {
					hooks.releaseTrack(producer);
					return;
				}
				const edge = (producer.largest()?.group ?? ok.largest?.groupId ?? -1n) + 1n;
				if (this.#needsLive(producer, edge)) {
					await this.#runSubscribe(broadcast, request, signal, { producer, edge });
					continue;
				}
				await untilAborted(
					Promise.resolve(
						Signal.race(hooks.requested(producer), subscribing, wanted, hooks.trackReleased(producer)),
					),
					signal,
				);
			}
		} catch (cause) {
			const err = await sessionCause(this.#quic, cause);
			stream?.abort(err);
			hooks.failRequest(request, err);
		} finally {
			stop.abort();
			revoked?.();
			if (producer) hooks.releaseTrack(producer);
			await fills;
		}
	}

	// One handler per received track. Each fill owns its network request, and cancellation of
	// the track stops and joins every job before releasing the handler.
	async #runFills(
		broadcast: Path.Valid,
		producer: track.Producer,
		requests: Requests,
		valid?: AbortSignal,
		learning?: Learning,
		fetches: Signal<number> | undefined = learning?.fetches,
	) {
		const stop = new AbortController();
		const signal = valid ? AbortSignal.any([valid, stop.signal]) : stop.signal;
		const released = hooks
			.trackReleased(producer)
			.subscribe(() => stop.abort(hooks.trackReleased(producer).peek()));
		const jobs = new Set<Promise<void>>();
		try {
			for (;;) {
				const fill = await untilAborted(requests.requestedFill(), signal);
				if (!fill) break;
				const run = async () => {
					try {
						// The join may already bring a miss in this run. Let it answer first instead
						// of fetching the same head twice.
						const join = this.#joins.get(producer);
						if (join && fill.start <= join.key && fill.end > join.key) {
							await untilAborted(join.settled, signal);
							// A failed join costs that head. Retrying it as standalone would hide a publisher bug.
							if (fill.isWanted(join.key))
								fill.refuseGroups(
									join.key,
									join.key + 1n,
									new NotFound("joining FETCH did not provide the head"),
								);
						}
						for (let run = wantedRuns(fill)[0]; run; run = wantedRuns(fill)[0]) {
							// Keep ascending order, splitting before a group requested on its own.
							const alone = askedAlone(fill, run.start, run.end)[0]?.start;
							const end = alone === run.start ? alone + 1n : (alone ?? run.end);
							await this.#runRangeFetch(broadcast, producer, {
								fill,
								start: run.start,
								end,
								signal,
								learning,
							});
						}
					} catch (cause) {
						fill.refuseGroups(fill.start, fill.end, error(cause));
					} finally {
						fill.close();
					}
				};
				const job = run();
				jobs.add(job);
				fetches?.set(jobs.size);
				void job.then(() => {
					jobs.delete(job);
					fetches?.set(jobs.size);
				});
			}
		} catch (cause) {
			if (!signal.aborted) hooks.abortTrack(producer, error(cause));
		} finally {
			stop.abort();
			released();
			requests.close();
			await Promise.all(jobs);
		}
	}

	async #runRangeFetch(
		broadcast: Path.Valid,
		producer: track.Producer,
		options: { fill: FillGroups; start: bigint; end: bigint; signal: AbortSignal; learning?: Learning },
	) {
		const { fill, start, end: until, signal, learning } = options;
		const version = this.#session.version;
		let stream: RequestStream | undefined;
		let id: bigint | undefined;
		let receiving: RangeFetch | undefined;
		const accepted = Promise.withResolvers<RangeFetch | undefined>();
		const stop = new AbortController();
		const active = AbortSignal.any([signal, stop.signal]);
		const abandoned = async (): Promise<never> => {
			while (!receiving) {
				if (!wantedRuns(fill).some((run) => run.start < until && run.end > start))
					throw new StreamError(StreamCode.Cancel);
				await untilAborted(Promise.resolve(fillChanged(fill)), active);
			}
			await untilAborted(receiving.unwanted(), active);
			throw new StreamError(StreamCode.Cancel);
		};
		const run = async () => {
			id = await this.#session.nextRequestId(active);
			active.throwIfAborted();
			if (id === undefined) throw await this.#closedSession();
			this.#ranges.set(id, accepted.promise);
			stream = new RequestStream(await this.#session.openBi({ signal: active }), this.#session, this.#quic);
			if (active.aborted) {
				stream.abort(active.reason);
				active.throwIfAborted();
			}
			const last = until - 1n;
			const namespace = { trackNamespace: broadcast, trackName: producer.name };
			await Message.write(
				stream.writer,
				Fetch.id,
				new Fetch({
					requestId: id,
					subscriberPriority: toWire(fill.priority),
					groupOrder: "ascending",
					token: this.#credential(),
					type: isDraft20(version)
						? {
								kind: "filtered",
								...namespace,
								filter: { kind: "absolute", startGroup: start, startObject: 0n, endGroup: last },
							}
						: {
								kind: "standalone",
								...namespace,
								start: { group: start, object: 0n },
								end: { group: last, object: 0n },
							},
				}),
				version,
			);
			const response = await stream.next();
			if (response?.type === RequestError.id) {
				const err = await RequestError.decode(response.reader, version);
				const refusal = new Error(requestReason(err.errorCode, err.reasonPhrase, "fetch", version));
				// A reader may have joined after the request went out. A refusal of the
				// wider FETCH says nothing about a group the publisher could serve alone.
				const spared = askedAlone(fill, start, until);
				for (const gap of runGaps(spared, start, until)) fill.refuseGroups(gap.start, gap.end, refusal);
				stream.abort(refusal);
				return;
			}
			// FETCH_OK through draft-22, REQUEST_OK from draft-23 on; each refuses the other's.
			if (response?.type !== FetchOk.idFor(version)) throw new ProtocolViolation("expected FETCH_OK");
			let ok: FetchOk;
			try {
				ok = await FetchOk.decode(response.reader, version);
			} catch (err) {
				throw new ProtocolViolation(`malformed FETCH_OK: ${reason(error(err))}`);
			}
			checkProperties(ok.properties, stream);
			active.throwIfAborted();
			const end = ok.endLocation;
			// Draft-23 has no End Location: the answer ends at its LARGEST_OBJECT, inclusive like
			// draft-22's End Location, or without one at the end this FETCH asked for (section 3.2).
			const requested = isDraft23(version) && ok.largest === undefined;
			// Before draft-20, Object 0 covers the whole named group (draft-18 section 10.13), which
			// may fall short of the last one asked for.
			const whole =
				requested || (!isDraft20(version) && end.object === 0n && end.group >= start && end.group <= last);
			if (isDraft20(version) && !requested && (end.group < start || end.group > last))
				throw new ProtocolViolation("FETCH_OK's End Location is outside the requested range");
			if (!requested && end.group < start) throw new NotFound("empty FETCH");
			const covered = requested ? last : min(end.group, last);
			const bound = whole || end.group > last ? undefined : end.object + (isDraft20(version) ? 1n : 0n);
			if (bound !== undefined && bound > BigInt(Number.MAX_SAFE_INTEGER))
				throw new ProtocolViolation("FETCH_OK Object ID exceeds the model's safe range");
			const at = ok.largest;
			if (learning?.track.peek() === undefined)
				learning?.track.set({
					largest: at && { groupId: at.group, objectId: at.object },
					properties: ok.properties,
				});
			const info = await producer.info();
			active.throwIfAborted();
			if (ok.endOfTrack)
				hooks.endTrack(producer, {
					group: end.group + (whole || isDraft20(version) || end.object > 0n ? 1n : 0n),
					frame: 0,
				});
			if (covered < last)
				fill.refuseGroups(covered + 1n, until, new NotFound("FETCH ended before the requested range"));
			receiving = new RangeFetch({
				fill,
				first: start,
				track: producer,
				timescale: ok.properties.timescale ?? info.timescale ?? undefined,
				last: covered,
				bound: bound === undefined ? undefined : Number(bound),
				requireGroupEnd: isDraft23(version) && ok.largest?.group === covered,
				version,
			});
			accepted.resolve(receiving);
			const ended = stream.next().then((message) => {
				if (message !== undefined) throw new ProtocolViolation("unexpected message after FETCH_OK");
				return receiving?.done;
			});
			await race([receiving.done, ended]);
			stream.close();
		};
		try {
			await untilAborted(race([run(), abandoned()]), signal);
		} catch (cause) {
			const err = await sessionCause(this.#quic, cause);
			receiving?.cancel(err);
			fill.refuseGroups(start, until, err);
			stream?.abort(err);
			if (err instanceof ProtocolViolation) this.#fail(err.code, err.message);
		} finally {
			stop.abort();
			accepted.resolve(undefined);
			if (id !== undefined) this.#ranges.delete(id);
		}
	}

	/**
	 * Read the PUBLISH_DONE that ends a subscription, then wait for the data streams it counts.
	 *
	 * An error status aborts the track with it. A clean one leaves streams in flight, since
	 * QUIC does not order them, so wait until the Stream Count many have been read, or a
	 * bounded grace for the ones that never arrive (the draft says to use a timeout). The count
	 * is only a hint: a peer may send 0 regardless, so 0 waits out the grace. A request
	 * stream that FINs without PUBLISH_DONE is a protocol violation.
	 */
	async #runPublishDone(
		stream: RequestStream,
		subscription: Subscription,
		broadcast: Path.Valid,
		unanswered: Signal<{ token?: Uint8Array } | undefined>,
	): Promise<void> {
		const version = this.#session.version;
		// A refused update is followed by PUBLISH_DONE, which ends the subscription, so no
		// further answer is owed.
		let refused = false;
		let framed: Framed | undefined;
		for (;;) {
			framed = await stream.next();
			if (framed === undefined) throw new ProtocolViolation("subscribe stream ended without PUBLISH_DONE");
			const { type } = framed;
			if (type === PublishDone.id) break;
			const answer =
				(type === RequestOk.id || type === RequestError.id) && !refused && unanswered.peek() !== undefined;
			if (!answer) throw new ProtocolViolation(`unexpected message on a subscription: 0x${type.toString(16)}`);
			if (type === RequestOk.id) {
				await RequestOk.decode(framed.reader, version);
				unanswered.set(undefined);
			} else {
				const err = await RequestError.decode(framed.reader, version);
				this.#refused(unanswered.peek()?.token, err);
				console.debug(`subscription update refused: ${err.reasonPhrase}`);
				refused = true;
			}
		}
		const done = await PublishDone.decode(framed.reader, version);
		// A revocation reads the same as one from a moq-lite peer.
		// Draft-23's EXPIRED_AUTH_TOKEN reads as the UNAUTHORIZED an earlier publisher sends for
		// the same end. Before draft-23 the value is unassigned and stays the peer's code.
		if (
			done.statusCode === PublishDoneStatus.UNAUTHORIZED ||
			(done.statusCode === PublishDoneStatus.EXPIRED_AUTH_TOKEN && isDraft23(version))
		)
			throw unauthorized(broadcast);
		// The peer's code, as a moq-lite MALFORMED_TRACK reset reads, so a consumer can tell a
		// malformed upstream apart from a relay bug.
		if (done.statusCode === PublishDoneStatus.MALFORMED_TRACK) {
			throw new StreamError(StreamCode.MalformedTrack, {
				message: `publish done: malformed track reason=${done.reasonPhrase}`,
			});
		}
		if (!publishDoneClean(done.statusCode, version)) {
			throw new Error(`publish done: status=0x${done.statusCode.toString(16)} reason=${done.reasonPhrase}`);
		}
		const count = done.streamCount;

		const { tail, track, join } = subscription;
		const complete = () => this.#streamsEnded || (count > 0n && BigInt(tail.streams) >= count);
		await tail.settle(complete, hooks.trackReleased(track));
		// SUBSCRIPTION_ENDED ends just this subscription, so the copy fails rather than declare an
		// end the track may run past: a later reader subscribes afresh, and its groups continue.
		// A head nothing claimed may be run past the same way, so it is cancelled, not finished.
		if (done.statusCode !== PublishDoneStatus.TRACK_ENDED) {
			throw new Error(`publish done: subscription ended reason=${done.reasonPhrase}`);
		}
		if (subscription.datagrams) {
			await this.#datagramsRouted();
			subscription.datagrams.producer.finish();
		}
		// The track ended and every stream is accounted for, so no tail is coming: a head nothing
		// claimed is its whole group. A draft-18 joining FETCH is not in the Stream Count; its
		// head held the settle.
		if (hooks.trackReleased(track).peek() === undefined) join?.end();
	}

	/**
	 * Follow the aggregate subscriber priority upstream until `done` settles with REQUEST_UPDATE,
	 * each under a Request ID of its own. The answer comes back on this stream, so one update is
	 * in flight at a time and changes meanwhile coalesce. No draft lets an update change the
	 * group order, so it stays as asked.
	 *
	 * A subscription that went out carrying the session credential renews it the same way once
	 * it changes, since a previous-release acceptor renews only the request a token arrives on.
	 */
	async #runUpdates(
		stream: RequestStream,
		requestId: bigint,
		producer: track.Producer,
		{ priority: sent, token: held }: { priority: number; token: Uint8Array | undefined },
		unanswered: Signal<{ token?: Uint8Array } | undefined>,
		done: Promise<unknown>,
	): Promise<void> {
		const version = this.#session.version;
		const stopped = done.then(
			() => null,
			() => null,
		);
		const stop = new AbortController();
		void stopped.then(() => stop.abort());

		for (;;) {
			// With no subscriber left there is nothing to follow: the subscription is ending, or
			// keeps what it last asked for until one returns, as on lite and in Rust.
			const subscription = hooks.requested(producer).peek();
			const wanted = toWire(rangesPolicy(subscription?.ranges ?? []).priority);
			const reprice = subscription !== undefined && wanted !== sent;
			const credential = this.#credential();
			const renew =
				held !== undefined && credential !== undefined && credential !== held ? credential : undefined;
			if ((!reprice && !renew) || unanswered.peek() !== undefined) {
				const disposes: Dispose[] = [];
				const wake = new Promise<void>((resolve) => {
					disposes.push(
						hooks.requested(producer).changed(() => resolve()),
						unanswered.changed(() => resolve()),
					);
					if (held !== undefined && this.#auth)
						disposes.push(this.#auth.sessionCredential.changed(() => resolve()));
				});
				await race([wake, stopped]);
				for (const dispose of disposes) dispose();
				if (stop.signal.aborted) return;
				continue;
			}

			let own: bigint | undefined;
			try {
				own = await this.#session.nextRequestId(stop.signal);
			} catch {
				return;
			}
			if (own === undefined) return;

			const parameters = new Parameters();
			if (reprice) parameters.subscriberPriority = wanted;
			if (renew) tokenIntoRequest(parameters, renew);
			const update = new SubscribeUpdate({ requestId: own, parameters });
			let message: Uint8Array;
			try {
				message = await Message.frame(stream.writer.version, SubscribeUpdate.id, update, version);
			} catch (err) {
				// Nothing reached the wire, but the track can no longer follow its subscribers.
				console.warn(`subscribe update failed: id=${requestId} error=${reason(error(err))}`);
				hooks.abortTrack(producer, error(err));
				return;
			}
			// Counted before writing: the answer can be read before the write's promise resolves.
			unanswered.set({ token: renew });
			try {
				await stream.writer.write(message);
			} catch {
				// The publisher stopped reading; its responses decide how the track ends.
				return;
			}
			if (reprice) sent = wanted;
			if (renew) held = renew;
			console.debug(`subscribe update: id=${requestId} priority=${wanted} renewed=${renew !== undefined}`);
		}
	}

	/**
	 * Fetch the head of a draft-18 join's group, and keep the request open until the head is
	 * in or the subscription ends.
	 *
	 * It asks for the group SUBSCRIBE_OK names as Largest, from object 0 up to Largest, with a
	 * Relative Joining FETCH (offset 0) on its own request, outside PUBLISH_DONE's Stream Count.
	 * The objects arrive on a fetch stream that {@link handleFetch} writes into the
	 * {@link Join}. As in the Rust subscriber, a refusal or a failed request costs only the
	 * head, and the request has no deadline of its own: it lives as long as the subscription.
	 * A malformed answer closes the session, as on any request.
	 */
	async #runJoiningFetch(subscription: Subscription, subscribeId: bigint, priority: number, signal: AbortSignal) {
		const join = subscription.join;
		if (!join) return;
		const version = this.#session.version;
		let request: RequestStream | undefined;
		try {
			const fetchId = await this.#session.nextRequestId(signal);
			if (fetchId === undefined) throw await this.#closedSession();
			// Registered before the FETCH goes out: its stream can overtake FETCH_OK. It stays
			// until the subscription ends, so a head that lands after a whole group won the
			// key is read away rather than refused.
			this.#fetches.set(fetchId, Promise.resolve(subscription));
			subscription.fetchIds.push(fetchId);

			request = new RequestStream(await this.#session.openBi({ signal }), this.#session, this.#quic);
			if (signal.aborted) {
				request.abort(signal.reason);
				signal.throwIfAborted();
			}
			const msg = new Fetch({
				requestId: fetchId,
				type: { kind: "relativeJoining", subscription: subscribeId, offset: 0n },
				subscriberPriority: priority,
				groupOrder: "ascending",
				token: this.#credential(),
			});
			await Message.write(request.writer, Fetch.id, msg, version);
			console.debug(`joining fetch: id=${fetchId} group=${join.key}`);

			const response = await untilAborted(request.next(), signal);
			if (response === undefined) throw new Error("joining FETCH ended before its response");
			if (response.type === RequestError.id) {
				const err = await RequestError.decode(response.reader, version);
				const why = requestReason(err.errorCode, err.reasonPhrase, "fetch", version);
				throw new Error(`joining FETCH refused: ${why}`);
			}
			if (response.type !== FetchOk.idFor(version)) {
				throw new ProtocolViolation(`unexpected answer to FETCH: 0x${response.type.toString(16)}`);
			}
			let ok: FetchOk;
			try {
				ok = await FetchOk.decode(response.reader, version);
			} catch (err) {
				throw new ProtocolViolation(`malformed FETCH_OK: ${reason(error(err))}`);
			}
			checkProperties(ok.properties, request);

			// The answer is in; the head arrives on the fetch stream, or never. The request stays
			// read meanwhile: a reset means its fetch stream cannot be trusted to come, while a
			// FIN only ends the publisher's half.
			const ended = request.next().then((framed) => {
				if (framed !== undefined) {
					throw new ProtocolViolation(`unexpected message after FETCH_OK: 0x${framed.type.toString(16)}`);
				}
				return join.settled;
			});
			await untilAborted(Promise.race([join.settled, ended]), signal);
			request.close();
		} catch (err) {
			const e = error(err);
			if (e instanceof ProtocolViolation) {
				request?.abort(e);
				this.#fail(e.code, e.message);
			} else if (signal.aborted) {
				request?.cancel();
				request?.close();
			} else {
				request?.abort(e);
				console.debug(`joining FETCH failed, joining at the next whole group: ${reason(e)}`);
			}
			join.refuse(e);
		}
	}

	// Opens the subscribe stream, sends SUBSCRIBE, and reads the response.
	// `state` is populated as soon as the stream opens and again when the
	// trackAlias is registered, so the caller can clean both up once it gives up,
	// even before this promise settles.
	async #openSubscribe(
		state: SubscribeSetupState,
		broadcast: Path.Valid,
		request: track.Request,
		requestId: bigint,
		deadline: Deadline,
		known?: track.Producer,
	): Promise<{
		stream: RequestStream;
		subscription: Subscription;
		binding: Binding;
		alias: bigint;
		priority: number;
		token: Uint8Array | undefined;
	}> {
		const version = this.#session.version;

		const cancelled = state.cancel.signal;
		state.stream = await RequestStream.open(this.#session, deadline, { quic: this.#quic, signal: cancelled });

		// Cleanup can run as the open hands over its stream, with nothing to release. Bail now
		// that the stream is recorded, so settling this promise hands it back to be torn down.
		if (cancelled.aborted) throw new Error("subscribe cancelled before it was sent");

		this.#aliases.resubscribe({ broadcast, name: request.name });
		// A live join already placed starts at its group, as a time start would.
		const held = wireHeld(request.subscription ?? {});
		const ranges = placedAsTimes(held.ranges, held.placed);
		const bounds = wireSpan(ranges);
		const start = wireStart(ranges);
		const msg = new Subscribe({
			requestId,
			trackNamespace: broadcast,
			trackName: request.name,
			// Read now, since a subscriber can join while the stream opened. Updates follow it.
			subscriberPriority: toWire(request.priority),
			// Fixed for the subscription's life: no REQUEST_UPDATE parameter carries it.
			groupOrder: rangesPolicy(request.subscription?.ranges ?? []).order,
			// A known start is absolute, except group 0, which joins live with no filter. A Next
			// Object join recovers its head through a fetch stream (see {@link Join}). Fixed for
			// the subscription's life.
			...joinFilter(version, start),
			token: this.#credential(),
		});
		if (msg.fill) {
			// The fill names this request and can overtake SUBSCRIBE_OK, so it waits on it here.
			const accepted = Promise.withResolvers<Subscription | undefined>();
			this.#fetches.set(requestId, accepted.promise);
			state.fill = accepted.resolve;
		}
		await Message.write(state.stream.writer, Subscribe.id, msg, version);

		// The caller may have given up while that write was in flight, resetting the request
		// under it.
		if (cancelled.aborted) throw new Error("subscribe cancelled while it was being sent");
		console.debug(`subscribe written: id=${requestId} broadcast=${broadcast} track=${request.name}`);

		const response = await state.stream.next();
		if (response === undefined) throw new Error("subscription ended before its response");
		if (response.type !== SubscribeOk.id) {
			let refused: RequestError | undefined;
			try {
				if (response.type === RequestError.id) {
					refused = await RequestError.decode(response.reader, version);
					// Only a well-formed refusal ended the request; cleanup resets anything else.
					state.rejected = true;
				}
			} catch {
				// Decoding error response failed, use default message
			}
			if (!refused) throw new Error("SUBSCRIBE error: unknown error");
			throw new SubscribeRefused(refused.errorCode, refused.reasonPhrase, refused.retryInterval, version);
		}

		const ok = await SubscribeOk.decode(response.reader, version);
		if (cancelled.aborted) throw new Error("subscribe cancelled before acceptance");
		const maxCacheDuration = ok.properties.maxCacheDuration;
		try {
			checkProperties(ok.properties, state.stream);
			if (maxCacheDuration !== undefined && maxCacheDuration > BigInt(Number.MAX_SAFE_INTEGER)) {
				throw new RangeError("max cache duration exceeds safe milliseconds");
			}
		} catch (err) {
			// Its groups may have overtaken this answer; they are dropped rather than left waiting.
			this.#aliases.refuse(ok.trackAlias, { broadcast, name: request.name });
			throw err;
		}
		// Staged until the answer is written in below, so no reader sees the track before its
		// Largest and start.
		const staged = known
			? undefined
			: hooks.stageRequest(request, {
					// No TIMESCALE means no timeline, and the track must not claim one when served onward.
					timescale: ok.properties.timescale,
					priority: fromWire(ok.properties.priority ?? DEFAULT_WIRE),
					// No MAX_CACHE_DURATION sets no publisher limit, not the authored default.
					maxAge: maxCacheDuration === undefined ? null : Duration.millis(Number(maxCacheDuration)),
					ietf: version,
				});
		const producer = known ?? staged?.producer;
		if (!producer) throw new Error("subscription has no track");
		hooks.receiveTrack(producer);
		// Its publisher starts a time anchor at the first group at or after it, so its readers do
		// too, rather than at an earlier group the copy happens to hold.
		hooks.startsAtKeys(producer);
		if (!known) state.requests = producer.requests();
		const tail = new Tail();
		const subscription: Subscription = {
			track: producer,
			tail,
			timescale: ok.properties.timescale,
			fetchIds: [],
		};
		const binding = subscription;
		state.binding = binding;
		// A live join starts at Largest's group: a filterless one from its first object, and Next
		// Object after Largest, so the joining FETCH or the fill brings that group's head. With no
		// Largest the track is empty and every group whole. A draft-22 fill is one of the
		// subscription's own streams, so the Stream Count already waits for it.
		const live = msg.filter.kind !== "absolute";
		if (msg.filter.kind === "nextObject" && ok.largest) {
			subscription.join = new Join(ok.largest.groupId, tail, { counted: msg.fill !== undefined });
			const join = subscription.join;
			this.#joins.set(producer, join);
			void join.settled.then(() => {
				if (this.#joins.get(producer) === join) this.#joins.delete(producer);
			});
		}
		if (msg.fill) subscription.fetchIds.push(requestId);
		state.subscription = subscription;
		if (ok.largest) {
			// Object IDs can start past zero or skip, while readers see frame ordinals, so only
			// the group carries over: its first frame is the edge a reader can count on. It names
			// no object, so a Next Object join served onward still starts at the group's first.
			hooks.reportedGroup(producer, ok.largest.groupId);
		}
		// Absolute subscriptions keep their prefix even when the answer follows its first data. A
		// live join's earlier start is left to the copy's fills, one range FETCH per run. The
		// publisher placed that start at its edge, so the groups below stay fillable for whatever
		// each reader's budget reaches, even one from the oldest group, which names none of them,
		// and one that joins after this SUBSCRIBE, which no update re-asks.
		hooks.startTrack(producer, {
			start: live ? (ok.largest?.groupId ?? 0n) : (start ?? 0n),
			requested: bounds.start,
			resolved: live && ok.largest !== undefined,
		});
		// Its Largest, or none for a track with nothing yet, says where the live feed is.
		hooks.answerEdge(producer);
		const source = this.#streamSources.get(request);
		if (source)
			subscription.datagrams = this.#bindDatagrams(source, producer, {
				priority: fromWire(ok.properties.priority ?? DEFAULT_WIRE),
				timescale: ok.properties.timescale,
			});
		staged?.commit();
		state.fill?.(subscription);

		try {
			this.#aliases.set(ok.trackAlias, binding, { broadcast, name: request.name });
			const timescale = ok.properties.timescale;
			if (timescale !== undefined) {
				this.#timing.set(ok.trackAlias, timescale);
			}
		} catch (err) {
			// Only one alias naming two different tracks is the session's problem. A publisher
			// sharing an alias between subscriptions to one track is allowed to do that, and
			// disconnecting over it would drop every other broadcast on the session.
			if (err instanceof DuplicateTrackAlias) this.#fail(SessionCode.ProtocolViolation, err.message);
			throw err;
		}
		state.registeredAlias = ok.trackAlias;
		return {
			stream: state.stream,
			subscription,
			binding,
			alias: ok.trackAlias,
			priority: msg.subscriberPriority,
			token: msg.token,
		};
	}

	/**
	 * Handles an incoming PUBLISH_NAMESPACE on a bidi stream.
	 * Tracks announced broadcasts and notifies consumers.
	 *
	 * @internal
	 */
	runPublishNamespace(msg: PublishNamespace, stream: Stream): Promise<void> {
		const request = new RequestStream(stream, this.#session, this.#quic);
		return request.serve(this.#runPublishNamespace(msg, request));
	}

	async #runPublishNamespace(msg: PublishNamespace, request: RequestStream) {
		const peer = await race([this.#peerSetup, request.ended.then(() => undefined)]);
		if (!peer) return;
		this.#applyPeer(peer);
		if (Namespace.reserved(msg.trackNamespace, this.#session.version)) {
			await refuseReserved(request);
			return;
		}
		const version = this.#session.version;
		const path = msg.trackNamespace;

		// A path that already ran through us looped back. Refuse it rather than holding an
		// advertisement we could never subscribe through. The peer knows our Hop ID, so a
		// conforming one never offers it; 0 as the retry interval says not to come back.
		if (this.#reflected(msg.params.cluster)) {
			console.debug(`dropping reflected publish_namespace: broadcast=${path}`);
			await request.refuse("publish_namespace", {
				condition: "uninterested",
				reasonPhrase: "route loops back",
			});
			return;
		}

		// A path this session already knows is not refused: the same namespace can reach us
		// twice, and each advertisement is tracked apart from news. This request owns exactly
		// one of those references, named by its id while attached, and gives it back when the
		// stream ends.
		this.#announceSlots.acquire();
		let attached: number | undefined;
		// Set once the peer ends the request, by FIN or reset, which withdraws the
		// advertisement; a violation or a refused update here loses it instead.
		let withdrawn = false;

		try {
			// Send OK first. This must complete before notifying consumers,
			// because consumers may trigger Subscribe writes.
			await Message.write(request.writer, RequestOk.id, new RequestOk(), version);

			// Only now is the advertisement ours to announce, for the reason above: a
			// consumer reacting with a SUBSCRIBE must not interleave with that OK.
			attached = this.#attachAnnounce(path, this.#route(msg.params));

			// An advertisement is updated in place with REQUEST_UPDATE on the stream that
			// already carries it, so read until the stream ends rather than waiting on the
			// close. Nothing else would deliver a re-parented route. What the peer holds
			// is kept current, since an update carries only what changed.
			let held = msg.params.cluster;
			for (;;) {
				const framed = await race([request.next(), request.ended.then(() => undefined)]);
				if (framed === undefined) {
					// FIN cancels only on some drafts; on the rest the request lasts until reset.
					await request.ended;
					withdrawn = true;
					break;
				}

				// A repeated PUBLISH_NAMESPACE lands here too: a second request on the
				// stream is the base draft's duplicate request ID.
				if (framed.type !== PublishNamespaceUpdate.id) {
					throw new ProtocolViolation(
						`unexpected message on publish_namespace stream: 0x${framed.type.toString(16)}`,
					);
				}

				let update: PublishNamespaceUpdate;
				try {
					update = await PublishNamespaceUpdate.decode(framed.reader, version);
				} catch (err) {
					if (!(err instanceof MalformedAuthToken)) throw err;
					// Section 8.9 rejects the update, which withdraws the advertisement as any
					// refused update does.
					await refuseUpdate(request.writer, version, "publish_namespace", {
						condition: "malformed_auth_token",
						reasonPhrase: err.message,
					});
					request.close();
					break;
				}

				// A different original publisher applies in place too, as it does inline. The
				// parameters mean nothing on a session that negotiated no extension, so they are
				// ignored there.
				if (held !== undefined) held = Cluster.apply(held, update.update);

				// A path that now runs through us is unusable, so give it back. The update
				// itself is accepted, and reading continues: this stream is the
				// advertisement's only channel, so a later clean path arrives here or
				// nowhere.
				if (this.#reflected(held)) {
					if (attached !== undefined) {
						console.debug(`publish_namespace now loops back, detaching: broadcast=${path}`);
						this.#detachAnnounce(path, attached, false);
						attached = undefined;
					}
				} else if (attached === undefined) {
					// Re-attach: a clean path replaced the reflected one we detached from.
					attached = this.#attachAnnounce(path, this.#route({ cluster: held }));
				} else {
					this.#updateAnnounce(path, attached, this.#route({ cluster: held }));
				}

				// Nothing here can fail to apply, so every update is acknowledged. A leaf
				// routes nothing, so a repricing changes nothing it holds; consumers still
				// hear the new route so a forwarder can reprice.
				await Message.write(request.writer, RequestOk.id, new RequestOk(), version);
			}
		} finally {
			this.#announceSlots.release();

			// Give back exactly what was taken: a request that never got its OK out never
			// referenced the path, and retracting there would drop someone else's count.
			if (attached !== undefined) {
				this.#detachAnnounce(path, attached, withdrawn);
			}
		}
	}

	/**
	 * Handles an incoming PUBLISH on a bidi stream.
	 * We don't support reverse publish, so send error.
	 *
	 * @internal
	 */
	runPublish(msg: Publish, stream: Stream): Promise<void> {
		const request = new RequestStream(stream, this.#session, this.#quic);
		// We decline the method itself rather than this particular track, which would be
		// UNINTERESTED.
		//
		// The alias the message carries is deliberately not recorded. Nothing will ever bind
		// it, and a rejected request has no lifetime of ours to hang the cleanup on.
		return request.serve(
			Namespace.reserved(msg.trackNamespace, this.#session.version)
				? refuseReserved(request)
				: request.refuse("publish", {
						condition: "not_supported",
						reasonPhrase: "publish not supported",
					}),
		);
	}

	/**
	 * Handles an ObjectStream message (group + frames on uni stream).
	 *
	 * @internal
	 */
	async handleGroup(group: GroupMessage, stream: Reader) {
		if (group.subGroupId !== 0n) {
			throw new Error("subgroups are not supported");
		}

		let binding: Binding;
		try {
			// The control message establishing this alias can arrive after the data stream.
			binding = await this.#aliases.get(group.trackAlias);
		} catch (err: unknown) {
			if (err instanceof ProtocolViolation) this.#fail(err.code, err.message);
			const e = await sessionCause(this.#quic, err);
			// Ours: we cancelled the subscription and the publisher has not stopped yet.
			// Anything else on this alias is the publisher sending data for a track it never
			// acknowledged, which is worth seeing.
			if (e instanceof RetiredTrackAlias) {
				console.debug(`dropping group for a cancelled subscription: alias=${group.trackAlias}`);
			}
			stream.stop(e);
			return;
		}

		const subscription = binding;

		const { track, tail } = subscription;
		// Every data stream counts toward PUBLISH_DONE's Stream Count, even one dropped below.
		const read = tail.open(group.groupId);

		// Created on the first object rather than the header: an END_OF_TRACK at object 0
		// means the group does not exist at all.
		let producer: netGroup.Producer | undefined;
		const open = () => {
			if (!producer) {
				// The publisher contradicted its own end, which no later group can repair.
				if (subscription.end !== undefined && group.groupId >= subscription.end) {
					throw new ProtocolViolation(
						`group ${group.groupId} is at or past the declared end ${subscription.end}`,
					);
				}
				// A group the copy already holds arrived twice, which the received path refuses.
				producer = hooks.receiveGroup(track, { start: group.groupId, offset: 0 });
			}
			return producer;
		};
		// A group that will never arrive whole is dropped, so readers stop owing it.
		const dropHeadless = () => hooks.dropTrackGroups(track, group.groupId, group.groupId + 1n, dropHole());
		// After an END_OF_GROUP or END_OF_TRACK status only the stream's end may follow: an
		// object past the group's final one makes the track malformed.
		const last = async () => {
			const done = await race([stream.done(), producer?.closed ?? hooks.trackReleased(track)]);
			if (done === false) {
				throw new StreamError(StreamCode.MalformedTrack, {
					message: `data past the group's final object: group=${group.groupId}`,
				});
			}
		};

		try {
			// The alias binds after SUBSCRIBE_OK commits the track property; an omitted
			// header priority inherits it (draft-22 section 10.4).
			if (!group.flags.hasPriority) group.publisherPriority = toWire((await track.info()).priority);

			const timescale = this.#timing.get(group.trackAlias);
			// A timed track's Object IDs are timestamp offsets, which skip ticks.
			const sparse = timescale !== undefined;
			// A stream for the group a join is fetching the head of may start partway
			// through it, at or past the Object ID the head ends before (see Join).
			const join = subscription.join?.key === group.groupId ? subscription.join : undefined;
			let first = join?.outstanding === true;
			// Only the first object's ID names a compact stream's subgroup; later ones are deltas.
			let flags = group.flags;
			const decode = (c: Cursor) => Frame.decode(c, flags, first, sparse);
			let priorObject: bigint | undefined;
			let endTime: bigint | undefined;
			// A publisher that declared no end leaves the group without one.
			const finish = (group: netGroup.Producer) =>
				endTime === undefined ? group.finish() : group.finishAt(endTime);
			// A Prior Group ID Gap is applied once per group.
			let gapped = false;
			for (;;) {
				// Every object already buffered is written without an await, so the reader wakes
				// once per batch rather than once per object. Only the group's own stream ends it:
				// a track that closes first has already closed (or aborted) this group through its
				// cache.
				const frame =
					stream.tryDecode(decode) ??
					(await race([stream.decodeMaybe(decode), producer?.closed ?? hooks.trackReleased(track)]));
				if (flags.hasSubgroupObject) flags = { ...flags, hasSubgroupObject: false };
				if (!producer && (frame === null || frame instanceof Error)) {
					stream.stop(frame ?? new StreamError(StreamCode.Cancel));
					return;
				}
				if (first && join) {
					first = false;
					const suspend = () => tail.suspend();
					// No producer yet, so a closing group or track already returned above.
					const object = frame instanceof Error ? undefined : (frame ?? undefined);
					// The first object's ID is absolute: where in the group this stream starts. An End
					// of Group there names where the group ends, past the head's last object.
					const start =
						object?.isObject || object?.endOfTrack || (object?.idDelta ?? 0) > 0
							? object?.idDelta
							: undefined;
					if (object?.isObject && (group.flags.firstObject ? sparse || start === 0 : start === 0)) {
						// The whole group: it stands alone unless the head already took the key.
						if (!join.whole()) {
							stream.stop(new Error("the group's head was served twice"));
							return;
						}
					} else if (start === undefined || !group.flags.firstObject || start > 0) {
						// A tail with no objects ends the group wherever the head did.
						const head = await join.claim(start, suspend, sparse);
						if (head) {
							producer = head.producer;
							if (!sparse) {
								if (head.next > 0) priorObject = BigInt(head.next - 1);
								if (object) object.idDelta = 0;
							}
						} else if (start !== undefined && !object?.endOfTrack) {
							console.debug(
								`dropping a group with no head: alias=${group.trackAlias} group=${group.groupId} start=${start}`,
							);
							dropHeadless();
							stream.stop(new Error("no head to stitch a mid-group stream onto"));
							return;
						}
					}
				}
				if (!frame || frame instanceof Error) {
					// FIRST_OBJECT clear on a stream that ends with no object: it starts partway
					// through its group and carries none of it, so drop it like any headless
					// stream.
					if (!producer && !group.flags.firstObject) {
						console.debug(
							`dropping a group with no head: alias=${group.trackAlias} group=${group.groupId}`,
						);
						dropHeadless();
						stream.stop(new Error("a group must start at object 0"));
						return;
					}
					break;
				}

				if (frame.endOfTrack) {
					if (frame.hasProperties) throw new EndOfTrackProperties();
					// No object at or past this location exists: after the group's last object
					// the track ends with it, and at object 0 it ends before it.
					if (producer && !sparse && frame.idDelta !== 0) throw new ObjectIdGap(frame.idDelta);
					await last();
					const wireObject =
						priorObject === undefined ? BigInt(frame.idDelta) : priorObject + 1n + BigInt(frame.idDelta);
					// A timed Object ID is not a frame count. A marker-only group exists,
					// so frame 0 (before that group) cannot represent its exclusive end.
					const placed =
						timescale !== undefined && wireObject > 0n
							? producer
								? hooks.groupFrameCount(producer)
								: hooks.finishedTimedFrame(track, group.groupId, wireObject, timescale)
							: undefined;
					const end =
						sparse && wireObject > 0n && !placed
							? { group: group.groupId + 1n, frame: 0 }
							: { group: group.groupId, frame: placed ?? Number(wireObject) };
					if (producer) finish(producer);
					try {
						hooks.endTrack(track, end);
					} catch (err: unknown) {
						throw new ProtocolViolation(`invalid END_OF_TRACK: ${reason(error(err))}`);
					}
					subscription.end ??= finalKey(end);
					return;
				}
				if (!frame.isObject) {
					await last();
					break;
				}
				// A stream with FIRST_OBJECT clear that wasn't stitched to a head is headless:
				// drop it before opening a producer, even on a timed track where deltas are allowed.
				if (!producer && !group.flags.firstObject && (frame.idDelta > 0 || !sparse)) {
					if (frame.idDelta > 0) {
						console.debug(
							`dropping a group with no head: alias=${group.trackAlias} group=${group.groupId}`,
						);
						dropHeadless();
						stream.stop(new Error("a group must start at object 0"));
						return;
					}
				}

				if (frame.groupGap && !gapped) {
					gapped = true;
					skipPrior(track, group.groupId, frame.groupGap);
				}
				const head = priorObject === undefined;
				const objectId =
					priorObject === undefined ? BigInt(frame.idDelta) : priorObject + 1n + BigInt(frame.idDelta);
				priorObject = objectId;
				const timestamp = objectTime(timescale, group.groupId, objectId, frame.tie ?? 0n);
				if (endTime !== undefined || (frame.groupFin && !sparse))
					throw new StreamError(StreamCode.MalformedTrack, { message: "invalid GROUP_FIN" });
				if (frame.groupFin) {
					open();
					endTime = BigInt(timestamp.value);
					continue;
				}
				// A timed group starts at its first object's time: one this stream carries, by
				// FIRST_OBJECT or at Object ID 0, sits at the Group ID.
				if (sparse && head && (group.flags.firstObject || objectId === 0n) && objectId !== (frame.tie ?? 0n)) {
					throw new TimestampMismatch();
				}
				if (frame.payload) open().writeFrame({ payload: frame.payload, timestamp });
				else if (!(await receiveFrame(stream, open(), { size: frame.streamed ?? 0, timestamp }))) break;
			}

			// A group with no objects still exists.
			finish(open());
		} catch (err: unknown) {
			if (err instanceof ProtocolViolation) this.#fail(err.code, err.message);
			const e = await sessionCause(this.#quic, err);
			// The compact form names the subgroup by its first Object ID, so a nonzero one is
			// subgroup N: stop the stream before any group exists for it.
			if (producer === undefined && e instanceof ObjectIdGap && group.flags.hasSubgroupObject) {
				console.warn(`subgroups are not supported: alias=${group.trackAlias} group=${group.groupId}`);
				stream.stop(new Error("subgroups are not supported"));
				return;
			}
			// The producer is still unopened only when the first object failed. With FIRST_OBJECT
			// clear, that non-zero delta is a headless group: drop the stream and leave the
			// subscription up for the next group. Delivering the object would renumber a P-frame
			// as the keyframe the group opens with.
			if (producer === undefined && e instanceof ObjectIdGap && !group.flags.firstObject) {
				console.debug(`dropping a group with no head: alias=${group.trackAlias} group=${group.groupId}`);
				dropHeadless();
				stream.stop(new Error("a group must start at object 0"));
				return;
			}
			if (e instanceof ObjectIdGap) console.warn(`unsupported object gap: ${reason(e)}`);
			if (e instanceof EndOfTrackProperties) {
				// The group before the marker is complete; only the track's end can't be carried.
				producer?.finish();
				hooks.abortTrack(track, e);
			} else if (
				e instanceof ProtocolViolation ||
				(e instanceof StreamError && e.code === StreamCode.MalformedTrack)
			) {
				// The publisher broke the track's end or its content, which no later group can repair.
				if (producer) hooks.abortGroup(producer, e);
				hooks.abortTrack(track, e);
			} else {
				// Even before its first object, the stream names a failed live slot that
				// a front may be able to recover from another route.
				try {
					hooks.abortGroup(open(), e);
				} catch {
					// The track has already closed or ended below this group.
				}
			}
			stream.stop(e);
		} finally {
			read.done();
		}
	}

	/**
	 * Handles a fetch stream, with its type already read: a standalone range, a draft-18
	 * joining FETCH, or a draft-22 fill.
	 *
	 * A joining FETCH or fill asked for one group from object 0, so its first object must spell
	 * `{G, 0}` and every later one follow it in that group. The head is created as soon as its
	 * first object arrives and written as the objects do, so readers see it at once; the live
	 * tail takes the group over through the {@link Join}. Anything the head cannot stitch,
	 * another group or a gap among them, drops it, which costs only that group's head.
	 *
	 * @internal
	 */
	async handleFetch(stream: Reader) {
		const version = this.#session.version;
		const { requestId } = await FetchHeader.decode(stream, version);
		const range = this.#ranges.get(requestId);
		if (range) {
			const receiving = await range;
			if (!receiving) {
				stream.stop(new StreamError(StreamCode.Cancel));
				return;
			}
			try {
				await receiving.receive(stream);
			} catch (err) {
				if (err instanceof ProtocolViolation) this.#fail(err.code, err.message);
			}
			return;
		}
		const subscription = await this.#fetches.get(requestId);
		// Nothing of ours asked: the publisher is answering a FETCH or fill we never sent.
		if (!subscription?.join) throw new Error(`unexpected fetch stream: request=${requestId}`);
		const { join, track, tail, timescale } = subscription;
		// A draft-22 fill is one of the subscription's own data streams, which PUBLISH_DONE
		// counts. A draft-18 joining FETCH is a request of its own; the join holds the end for it.
		const read = isDraft20(version) ? tail.open(join.key) : undefined;

		let producer: netGroup.Producer | undefined;
		// A whole group took the key first, or the join gave up: read the rest away.
		let discarding = false;
		let next = 0;
		let endTime: bigint | undefined;
		// The prior entry was an End of Group, so the head's group takes no more objects.
		let ended = false;
		try {
			const decode = (c: Cursor) => decodeFetchObject(c);
			for (let first = true; ; first = false) {
				const object =
					stream.tryDecode(decode) ??
					(await race([stream.decodeMaybe(decode), producer?.closed ?? hooks.trackReleased(track)]));
				if (object === null || object instanceof Error) {
					join.fail(object ?? new Error("the track closed under the head"), producer);
					stream.stop(object ?? new StreamError(StreamCode.Cancel));
					return;
				}
				if (object === undefined) break;
				if (discarding) {
					if (object.kind === "object" && !object.payload) await skipPayload(stream, object.size);
					continue;
				}

				if (object.kind === "endOfRange") {
					// Draft-23 spells a later entry's group against the prior one (section 11.4.2.1).
					const group = !first && hasGroupEnd(version) ? join.key + object.group : object.group;
					// A suffix never produced leaves the head whole, and nothing to follow in its group.
					// Any other range leaves it with a hole. Mirrors the Rust `RunFill::end_range`.
					if (first || ended || group !== join.key || object.reason !== EndOfRange.NonExistent)
						throw new JoinUnsupported("the head is missing objects");
					ended = true;
					continue;
				}
				// A fill ends where its subscription starts, which then says where the group ends.
				if (object.kind === "endOfGroup") {
					if (first) throw new ProtocolViolation("a fetch stream starts with an End of Group");
					ended = true;
					continue;
				}
				// Past an End of Group only an object that names another group can follow, which a
				// head of one group then refuses below.
				if (ended && object.group === undefined)
					throw new ProtocolViolation("a fetch object continues a group past its End of Group");
				const inherits =
					object.group === undefined ||
					object.object === undefined ||
					object.priority === undefined ||
					object.subgroup === "prior" ||
					object.subgroup === "next";
				if (first && inherits) throw new ProtocolViolation("the first fetch object refers to a prior object");
				if (object.subgroup === "datagram") throw new JoinUnsupported("a datagram group is not fetchable");
				if (object.subgroup === "next" || (object.subgroup === "explicit" && object.subgroupId !== 0n)) {
					throw new JoinUnsupported("subgroups are not supported");
				}

				// The first object names its group and Object ID outright; a later Group ID names
				// another group, which a head of one group does not have. A later Object ID Delta
				// is added to the prior ID. On a timed track, Object IDs encode DTS offsets.
				let oid: bigint;
				if (first) {
					if (object.group !== join.key) {
						throw new JoinUnsupported(`the head answered group ${object.group}, not ${join.key}`);
					}
					if (timescale === undefined && object.object !== 0) {
						throw new JoinUnsupported("the head does not start at object 0");
					}
					oid = BigInt(object.object ?? 0);
				} else if (object.group !== undefined) {
					throw new JoinUnsupported("a head spanning several groups cannot be stitched");
				} else if (object.object === undefined) {
					oid = BigInt(next);
				} else {
					const step = object.object + objectDeltaBias(version);
					if (timescale === undefined && step !== 1) {
						throw new JoinUnsupported("a gap in the head cannot be stitched");
					}
					if (step < 1) {
						throw new JoinUnsupported("non-increasing Object ID in fetch head");
					}
					oid = BigInt(next - 1 + step);
				}

				const timestamp = objectTime(timescale, join.key, oid, object.tie ?? 0n);
				// The head starts the group, so on a timed track its first object sits at the Group ID.
				if (first && !object.groupFin && timescale !== undefined && oid !== (object.tie ?? 0n))
					throw new TimestampMismatch();
				if (first) {
					producer = join.open(() => hooks.receiveGroup(track, { start: join.key, offset: 0 }));
					if (!producer) {
						discarding = true;
						if (!object.payload) await skipPayload(stream, object.size);
						continue;
					}
				}
				if (endTime !== undefined || (object.groupFin && timescale === undefined))
					throw new StreamError(StreamCode.MalformedTrack, { message: "invalid GROUP_FIN" });
				if (object.groupFin) endTime = BigInt(timestamp.value);
				else if (object.payload) producer?.writeFrame({ payload: object.payload, timestamp });
				else if (producer && !(await receiveFrame(stream, producer, { size: object.size, timestamp }))) break;
				next = Number(oid) + 1;
				join.wrote(next);
			}
			console.debug(`join head: group=${join.key} objects=${next}`);
			join.finish(producer, endTime);
		} catch (err: unknown) {
			const e = await sessionCause(this.#quic, err);
			if (e instanceof JoinUnsupported) console.warn(`${e.message}, joining at the next whole group`);
			join.fail(e, producer);
			if (e instanceof ProtocolViolation) this.#fail(e.code, e.message);
			// As for a subgroup object: the track is malformed, not just its head.
			if (e instanceof StreamError && e.code === StreamCode.MalformedTrack) hooks.abortTrack(track, e);
			stream.stop(e);
		} finally {
			read?.done();
		}
	}

	/**
	 * Receive QUIC datagrams, each an OBJECT_DATAGRAM for one of our subscriptions.
	 *
	 * Returns at once on a transport without datagrams, and once the datagram stream ends or
	 * fails. A malformed datagram throws a {@link ProtocolViolation}, which ends the session.
	 *
	 * @internal
	 */
	async runDatagrams(): Promise<void> {
		if (!this.#quic || DatagramStream.maxDatagramSize(this.#quic) === 0) return;
		const reader = DatagramStream.datagramReader(this.#quic);
		if (!reader) return;

		const budget = new Budget();
		try {
			for (;;) {
				const yielded = budget.poll();
				if (yielded !== undefined) await this.#yieldDatagrams(yielded);
				// The stream errors once the session closes, which ends this loop like any other.
				const next = await reader.read().catch(() => undefined);
				if (!next || next.done) return;
				await this.#recvDatagram(next.value);
			}
		} finally {
			reader.releaseLock();
		}
	}

	async #yieldDatagrams(yielded: Promise<void>): Promise<void> {
		this.#receiveYield = yielded;
		await yielded;
		this.#receiveYield = undefined;
	}

	// A clean end waits for datagrams already received with it. A budget yield or an
	// unanswered alias can interrupt that drain; each next host task lets it continue.
	async #datagramsRouted(): Promise<void> {
		await yieldNow();
		while (this.#receiveYield !== undefined) {
			await this.#receiveYield;
			await yieldNow();
		}
	}

	/**
	 * Route one OBJECT_DATAGRAM.
	 *
	 * An undefined Object Status is a protocol violation on every subscription kind.
	 * A defined status is not a payload and does not end the track. Only object ID 0
	 * reaches the datagram model; the stream model never receives datagrams.
	 */
	async #recvDatagram(data: Uint8Array): Promise<void> {
		const datagram = await ObjectDatagram.decode(data, this.#session.version);
		if ("status" in datagram.body && !statusDefined(datagram.body.status)) {
			throw new ProtocolViolation(`undefined object status ${datagram.body.status}`);
		}

		let alias = this.#aliases.peek(datagram.trackAlias);
		if (!alias) {
			// The answer can arrive in the same packet, behind its datagram. Keep only
			// this receive slot while the control stream decodes, then drop an unknown alias.
			await this.#yieldDatagrams(yieldNow());
			alias = this.#aliases.peek(datagram.trackAlias);
		}
		const binding = alias?.datagrams && {
			producer: alias.datagrams.producer,
			timescale: alias.timescale,
		};
		if (!binding) {
			console.debug(`dropping a datagram for an unknown alias: alias=${datagram.trackAlias}`);
			return;
		}

		if ("status" in datagram.body) {
			console.debug(`dropping a datagram status: alias=${datagram.trackAlias} group=${datagram.groupId}`);
			return;
		}
		const objectId = datagram.objectId ?? 0n;
		if (objectId !== 0n) {
			console.debug(
				`dropping a datagram with a nonzero object id: alias=${datagram.trackAlias} group=${datagram.groupId} object=${objectId}`,
			);
			return;
		}

		let tie = 0n;
		if (datagram.properties) {
			try {
				const decoded = await new Reader(undefined, datagram.properties, this.#session.version).decode(
					decodeObjectProperties,
				);
				if (decoded.groupFin) return;
				tie = decoded.tie ?? 0n;
			} catch (err) {
				console.debug(`dropping a datagram with unreadable object properties: ${reason(err)}`);
				return;
			}
		}
		// Its time is its key (with optional tie), as a group's is its ID.
		let timestamp: Timestamp;
		try {
			timestamp = objectTime(binding.timescale, datagram.groupId, 0n, tie);
		} catch {
			console.debug(
				`dropping a datagram whose key no timestamp holds: alias=${datagram.trackAlias} group=${datagram.groupId}`,
			);
			return;
		}
		try {
			// The Group ID rides beside the datagram, so a relay forwards it unchanged.
			hooks.writeDatagramWire(binding.producer, { timestamp, payload: datagram.body.payload }, datagram.groupId);
		} catch (err) {
			console.debug(`dropping a datagram the track refused: ${reason(err)}`);
		}
	}

	/** Bind both kinds to the same upstream response, without adding stream demand for passive forwarding. */
	#bindDatagrams(source: broadcast.Consumer, track: track.Producer, info: Partial<datagram.Info>) {
		const pending = this.#datagramRequests.get(source);
		const entry = pending?.get(track.name);
		let producer: datagram.Producer | undefined;
		try {
			producer = entry ? entry.request.accept(info) : wireOf(source).createDatagrams(track.name, info, false);
		} catch (err) {
			entry?.request.reject(error(err));
			console.debug(`serving the stream track without datagrams: ${reason(err)}`);
			return;
		}
		// A live datagram track already holds the name.
		if (!producer) return;
		pending?.delete(track.name);
		entry?.accepted.set(true);
		let held: track.Subscriber | undefined;
		const sync = () => {
			const priority = producer.priority.peek();
			if (priority === undefined) {
				held?.close();
				held = undefined;
			} else if (held) held.update(latestAt(priority));
			else held = hooks.parked(track.subscribe(latestAt(priority)));
		};
		const dispose = producer.priority.subscribe(sync);
		sync();
		return {
			producer,
			dispose: () => {
				dispose();
				held?.close();
			},
		};
	}

	/** Ask through the stream model's shared lookup, so either kind opens the same SUBSCRIBE. */
	async #runDatagram(source: broadcast.Consumer, request: datagram.Request, valid?: AbortSignal): Promise<void> {
		if (!this.#quic || DatagramStream.maxDatagramSize(this.#quic) === 0) {
			request.reject(new Error("transport does not support datagrams"));
			return;
		}
		let pending = this.#datagramRequests.get(source);
		if (!pending) {
			pending = new Map();
			this.#datagramRequests.set(source, pending);
		}
		const entry = { request, accepted: new Once<true>() };
		pending.set(request.name, entry);
		const subscriber = wireOf(source).subscribe(request.name, latestAt(request.priority.peek() ?? 0));
		const dispose = request.priority.subscribe((priority) => {
			if (priority !== undefined) subscriber.update(latestAt(priority));
		});
		try {
			await untilAborted(
				race([
					// Cached stream metadata alone does not accept a returning datagram request.
					Promise.all([subscriber.info(), entry.accepted]),
					Promise.resolve(request.closed).then((): never => {
						throw new StreamError(StreamCode.Cancel);
					}),
				]),
				valid,
			);
		} catch (err) {
			if (pending.get(request.name) === entry) request.reject(error(err));
		} finally {
			dispose();
			subscriber.close();
			if (pending.get(request.name) === entry) pending.delete(request.name);
		}
	}
}

// The protected broadcast constructor keeps network-backed consumers package-private.
class ConsumeBroadcast extends broadcast.Consumer {
	constructor(state?: never) {
		super(state);
	}
	override clone(): ConsumeBroadcast {
		return new ConsumeBroadcast(this.shareState());
	}
}
