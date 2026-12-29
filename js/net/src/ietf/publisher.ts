import { Duration, type Instant, now, sleep, sleepUntil } from "@moq/clock";
import { type Dispose, type Getter, Once, race, Signal } from "@moq/signals";
import { affected, RouteCursor } from "../advertisements.ts";
import type { Credential, Grant } from "../auth.ts";
import { Gate } from "../auth_gate.ts";
import type { AuthSession } from "../auth_session.ts";
import { enforceGrant } from "../auth_session.ts";
import { changes } from "../auth_tally.ts";
import type { Audience } from "../bandwidth.ts";
import type * as broadcast from "../broadcast.ts";
import type { WebTransportLike } from "../connection/transport.ts";
import { Withdrawal } from "../connection/withdrawal.ts";
import type * as datagram from "../datagram.ts";
import * as DatagramStream from "../datagram_stream.ts";
import {
	controlTimeout,
	error,
	NotFound,
	ProtocolViolation,
	reason,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	servedError,
	unauthorized,
} from "../error.ts";
import type * as group from "../group.ts";
import { Cost, type Hop, type WireRoute } from "../hop.ts";
import {
	claiming,
	datagramTrackInfo,
	firstEligible,
	hiddenBelow,
	hooks,
	presented,
	type ReadGroupFrame,
} from "../internal.ts";
import type { Consumer as OriginConsumer } from "../origin.ts";
import * as Path from "../path.ts";
import { sendPayload } from "../payload.ts";
import { Priority, sendOrder } from "../priority.ts";
import { routeFailed } from "../resume.ts";
import { type Stream, Writer } from "../stream.ts";
import { floorAt, type Timescale } from "../time.ts";
import {
	type Groups,
	type Info,
	type Range,
	type Subscription,
	type Position as TrackPosition,
	Producer as TrackProducer,
	type Subscriber as TrackSubscriber,
} from "../track.ts";
import { raceAborted, untilAborted } from "../util/abort.ts";
import { toNumber } from "../util/bigint.ts";
import { nextChange } from "../util/change.ts";
import type { Count } from "../util/count.ts";
import { Deadline, REQUEST_TIMEOUT_MS } from "../util/deadline.ts";
import { GivenUp } from "../util/given_up.ts";
import { max, min, saturatingSub } from "../util/key.ts";
import { TimeoutError, withTimeout } from "../util/timeout.ts";
import { latestAt, liveStart, type Policy, rangesPolicy, withPolicy } from "../window.ts";
import { type Advertised, type Advertisements, type FetchOptions, sameIdentity, wireOf } from "../wire.ts";
import * as Cluster from "./cluster.ts";
import { encodeDatagram } from "./datagram.ts";
import { type RequestCondition, requestReason, SubscribeRefused } from "./error.ts";
import { type Fetch, FetchHeader, FetchOk } from "./fetch.ts";
import { fetchBounds, findLast, type ReadHistory, type Selection, selectFetch, settleFetch } from "./fetch_serve.ts";
import * as Filter from "./filter.ts";
import * as Message from "./message.ts";
import * as Namespace from "./namespace.ts";
import {
	EndOfRange,
	encodeFetchEnd,
	FetchEndOfRange,
	FetchFrame,
	Frame,
	Group as GroupMessage,
	timestampObjectId,
	WHOLE_GROUP,
} from "./object.ts";
import { type MessageLocation, Parameters } from "./parameters.ts";
import type { PeerSetup } from "./peer.ts";
import { fromWire, toWire } from "./priority.ts";
import * as Properties from "./properties.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { type AdvertParams, PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { RequestError, RequestOk } from "./request.ts";
import {
	type Framed,
	malformed,
	namespaceUpdate,
	type Refusal,
	RequestStream,
	refuseReserved,
	refuseUpdate,
} from "./request_stream.ts";
import type { Session } from "./session.ts";
import { GroupOrder, type Subscribe, SubscribeOk } from "./subscribe.ts";
import {
	type SubscribeNamespace,
	SubscribeNamespaceEntry,
	SubscribeNamespaceEntryDone,
} from "./subscribe_namespace.ts";
import { MalformedAuthToken } from "./token.ts";
import { TrackStatusOk, type TrackStatusRequest } from "./track.ts";
import { type IetfVersion, isDraft23 } from "./version.ts";

/** First wait before re-offering a namespace the peer refused or we couldn't open for. */
const RETRY_BASE = 100;

/** Ceiling on that wait. The loop retries for the life of the session, so it must not spin. */
const RETRY_MAX = 5000;

/**
 * First wait before offering again a namespace the peer refused with a retry interval of 0.
 * The peer asked not to be asked, so this is far slower than {@link RETRY_BASE}, yet short
 * enough that a name another session was letting go of is taken up within the handover.
 */
const REOFFER_BASE = 5000;

/** Ceiling on that wait: a peer that never wants the namespace hears of it once a minute. */
const REOFFER_MAX = 60_000;

/** Cluster parameters for one snapshot: the advertised hops, then our own id last. */
function clusterFor(base: Cluster.Advert | undefined, route: WireRoute): Cluster.Advert | undefined {
	if (!base) return undefined;
	const self = base.hops.at(-1);
	if (self === undefined) return undefined;
	const hops = route.hops.at(-1) === self ? [...route.hops] : [...route.hops, self];
	return { hops, cost: route.cost };
}

/**
 * What it takes to move the peer from `held` to `next`.
 *
 * - `"same"`: the peer would decode the same advertisement. The route without Cluster
 *   never reaches the wire, so a change there sends nothing.
 * - `"restart"`: nothing is held, nothing is wanted, or a different broadcast, which is
 *   withdrawn and advertised again.
 * - Otherwise the same broadcast at a new hop chain or static cost: the cluster parameters
 *   the peer holds and the ones it should, for the target to update.
 */
function change(
	base: Cluster.Advert | undefined,
	held: Advertised | undefined,
	next: Advertised | undefined,
): "same" | "restart" | Reprice {
	// Another publisher identity: moq-transport has no restart, so the peer sees the namespace
	// end and start again, and resubscribes.
	if (held === undefined || next === undefined || !sameIdentity(held, next)) return "restart";
	const from = clusterFor(base, held.route);
	const to = clusterFor(base, next.route);
	if (from === undefined || to === undefined) return from === to ? "same" : "restart";
	if (from.cost === to.cost && sameHops(from.hops, to.hops)) return "same";
	return { from, to };
}

/**
 * What changed for a namespace the peer holds: its cluster parameters (from what it holds
 * to what it should), its token, or both.
 */
interface Reprice {
	from?: Cluster.Advert;
	to?: Cluster.Advert;
	/** The token the request should carry instead, when it changed. */
	token?: Credential;
}

/** Whether two hop paths list the same hops in the same order. */
function sameHops(a: Hop[], b: Hop[]): boolean {
	return a.length === b.length && a.every((hop, i) => hop === b[i]);
}

/**
 * How long one advertisement may take to be answered. Accepting the stream is only half
 * the exchange: one it never answers on holds the
 * loop just as effectively as one it never grants.
 */
const ADVERTISE_TIMEOUT_MS = REQUEST_TIMEOUT_MS;
const ADVERTISE_TIMEOUT = Duration.millis(ADVERTISE_TIMEOUT_MS);

/** `delay` from now, jittered, so a relay's namespaces don't all retry on the same tick. */
function retryAt(delay: number): Instant {
	return now().saturatingAdd(Duration.millis(delay * (0.5 + Math.random() / 2)));
}

/**
 * What prevents re-offering the namespace.
 *
 * A peer answers a request it declines with a retry interval, and ignoring it is how a
 * permanent refusal (unauthorized, uninterested) turns into a request every few seconds
 * for the life of the session. `"never"` is an interval past the clock's range or a
 * terminal local failure; an instant is when we may come back.
 */
type Refused = "never" | Instant;

/**
 * How the peer answered an advertisement or an update: it holds the namespace, it does
 * not and said nothing about coming back (`"dropped"`), it refused with a retry interval
 * of 0 (`"declined"`), or it refused otherwise.
 *
 * An interval of 0 asks not to be offered the namespace again. It is also all a relay can
 * say when another session still holds the name, as the old one does for a moment when a
 * publisher moves between sessions, and it sends nothing when the name frees up. Read as
 * forever, the name is then published by nobody for the rest of the session, so it is
 * honored as a long wait instead ({@link REOFFER_BASE}, doubling to {@link REOFFER_MAX}).
 */
type Answer = "held" | "dropped" | "declined" | Refused;

/** One open PUBLISH_NAMESPACE request. */
type NamespaceRequest = {
	path: Path.Valid;
	requestId: bigint;
	stream: RequestStream;
	auth?: Credential;
	reply?: Promise<Framed | undefined>;
	updating?: boolean;
};

/** The open PUBLISH_NAMESPACE request per advertised path. */
type Requests = Map<Path.Valid, NamespaceRequest>;

/** What one announce loop knows about the peer, keyed the way that loop names namespaces. */
class Namespaces {
	/** What the peer holds, by ref plus route. */
	readonly active = new Map<Path.Valid, Advertised>();
	/** Missing offers still eligible for retry, including requests dropped without a refusal. */
	readonly pending = new Set<Path.Valid>();

	/** What the peer refused, and whether coming back is worth anything. */
	readonly refused = new Map<Path.Valid, Refused>();

	/** The advertisement each refusal was about, so a republish or new epoch at the same path clears it. */
	readonly offered = new Map<Path.Valid, Advertised>();

	/**
	 * How long, in milliseconds, to stay away the next time the peer refuses each namespace
	 * with a retry interval of 0. Cleared with the refusal it belongs to.
	 */
	readonly reoffer = new Map<Path.Valid, number>();
}

/** The bytes a request carries for a token this session issued. */
interface Carrier {
	carried(token: Credential | undefined): Uint8Array | undefined;
	/** Bumps whenever one of the session's tokens ends, so a request carrying it drops it. */
	readonly ended: Getter<number>;
}

/** Where one announce loop sends its advertisements. */
interface Target {
	/** Advertise a namespace the peer does not hold. */
	advertise(key: Path.Valid, next: Advertised): Promise<Answer>;

	/** Reprice a namespace the peer holds: the same broadcast at a new hop chain or cost. */
	update(key: Path.Valid, next: Advertised, reprice: Reprice): Promise<Answer>;

	/** Withdraw a namespace the peer holds. */
	withdraw(key: Path.Valid): Promise<void>;

	/** The token the peer holds a namespace under, or undefined when its advertisement carries none. */
	held(key: Path.Valid): Credential | undefined;

	/** The token an advertisement naming `auth` carries: only a request can carry one. */
	carry(auth: Credential | undefined): Credential | undefined;
}

/** What {@link Publisher.runGroup} needs to serve one group. */
interface RunGroup {
	/** The source retaining the exact terminal independently of cached groups. */
	track: TrackSubscriber;
	/** The subscription's request ID, doubling as the track alias. */
	requestId: bigint;

	/** The group to serve. */
	group: group.Consumer;

	/** The publisher's tie-break priority, already converted to the IETF wire convention. */
	publisherPriority: number;

	/** The subscription's ranking, which orders its group streams by priority and GROUP_ORDER. */
	ranking: Priority;

	/** The objects of this group the subscription's filter selects, marked once a narrowing retires them. */
	live: LiveGroup;
	/** The requested range, whose narrowing may give this stream up. */
	bounds: Getter<ServeRange>;

	/** Settles when the subscriber leaves, dropping a group still queued for a stream slot. */
	unsubscribed: Promise<void>;

	/** The subscription's data stream count, which PUBLISH_DONE reports. */
	streams: StreamCount;
	/** The track's timescale when this subscription carries moq-timestamp Object IDs and TIMESTAMP_TIE. */
	timescale?: Timescale;
}

/** How many data streams a subscription opened, fill streams included. */
type StreamCount = { opened: number; terminalSent?: boolean };

/** Stop forwarding without ending the subscription. */
class Paused extends Error {
	/** Whether an update asked for the pause, which is answered once forwarding stopped. */
	readonly answer: boolean;

	constructor(answer = false) {
		super("paused");
		this.answer = answer;
	}
}

/** What {@link Publisher.runFill} needs to serve one subscription's backfill. */
interface RunFill {
	/** The initial SUBSCRIBE or producing update's request ID, which the fetch stream names. */
	requestId: bigint;

	/** The subscriber's delivery priority, applied to the cache subscription the fill reads. */
	priority: number;

	/** The track's Publisher Priority on the wire, which the fill's first object states. */
	publisherPriority: number;

	/**
	 * The subscription's ranking. The fill joins it as the group it fills, so backfill goes out
	 * in the subscription's GROUP_ORDER rather than ahead of the live groups or behind them all.
	 */
	ranking: Priority;

	/** The range the fill resolved to. */
	fill: FillServe;

	/**
	 * An independent view of the same track, used to read the cached group without consuming
	 * anything the subscription will deliver.
	 */
	cache: TrackSubscriber;

	/** Settles when the subscriber leaves, releasing a fill still waiting on its group. */
	unsubscribed: Promise<void>;
	/** Interrupts a fill's pending reads and flow-controlled writes. */
	cancelled: AbortSignal;

	/** The subscription's data stream count, which PUBLISH_DONE reports. */
	streams: StreamCount;
	/** The track's timescale when this subscription carries moq-timestamp Object IDs and TIMESTAMP_TIE. */
	timescale?: Timescale;
}

// The condition a request that failed for `err` is refused with, mirroring Rust's `to_code`: a
// verdict stays one, so the peer is never invited to retry it.
function refusedAs(err: Error): RequestCondition {
	// Upstream credential failures say nothing about our reader's token.
	if (err instanceof SubscribeRefused) return err.condition === "expired" ? "internal" : err.condition;
	if (err instanceof SessionError) {
		switch (err.code) {
			case SessionCode.Unauthorized:
				return "unauthorized";
			case SessionCode.Expired:
				return "internal";
			case SessionCode.Timeout:
				return "timeout";
			case SessionCode.Version:
			case SessionCode.Unsupported:
				return "not_supported";
		}
	} else if (err instanceof StreamError) {
		switch (err.code) {
			case StreamCode.Unauthorized:
				return "unauthorized";
			case StreamCode.DeliveryTimeout:
				return "timeout";
			case StreamCode.MalformedTrack:
				return "malformed_track";
			case StreamCode.GoingAway:
				return "going_away";
			case StreamCode.NotSupported:
				return "not_supported";
			case StreamCode.NotFound:
			case StreamCode.Skip:
			case StreamCode.Unroutable:
				return "does_not_exist";
		}
	}
	return "internal";
}

// A draft-18 SUBSCRIBE saves exactly what its SUBSCRIBE_OK promised, independent of
// later appends, cache eviction and the producer going away after PUBLISH_DONE.
/** Fetches a group of a served track through its source. */
type JoinFetch = (key: bigint, options: FetchOptions) => Promise<group.Consumer>;

type Join =
	| Refusal
	| {
			namespace: Path.Valid;
			info: Info;
			key: bigint;
			until: bigint;
			ranking: Priority;
			track: TrackSubscriber;
			head?: group.Consumer;
			/** Fetches the joined group through the serving copy when neither the head nor the cache holds it yet. */
			fetch?: JoinFetch;
			closed: AbortController;
	  };
const missingJoin: Refusal = { condition: "invalid_joining_request_id", reasonPhrase: "no such subscription" };
const emptyJoin: Refusal = { condition: "invalid_range", reasonPhrase: "no objects at subscription start" };

/**
 * Handles publishing broadcasts using moq-transport protocol.
 * Uses the stream-per-request pattern (real bidi streams for v17, virtual for v14-v16).
 *
 * @internal
 */
export class Publisher {
	#withdrawal = new Withdrawal();
	#joins = new Map<bigint, Join | "pending">();
	#waiting = new Map<bigint, Set<Once<Join>>>();
	#closed = new Once<true>();

	withdraw(): Promise<void> {
		return this.#withdrawal.close();
	}
	#quic: WebTransportLike;
	#datagramWriter?: ReturnType<typeof DatagramStream.datagramWriter>;
	#session: Session;
	#requiresSolicitation: boolean;

	#hidden: boolean;
	// Whether a SUBSCRIBE_NAMESPACE's REQUEST_OK counts the NAMESPACEs that follow it (MoQ Active Count).
	#activeCount: boolean;
	// What the peer's SETUP declared, awaited before advertising or answering namespace subscriptions.
	#peerSetup: Promise<PeerSetup | undefined>;

	// The origin this session serves, borrowed: it outlives the session, and closing the
	// session leaves its broadcasts alone. Namespaces go out as an unsolicited
	// PUBLISH_NAMESPACE (see {@link runPublishNamespaces}) unless the peer asked to be
	// told on request. On draft-16 and later {@link runSubscribeNamespace} also carries
	// every match: a NAMESPACE is discovery, not a second route.
	#advertised: Getter<Advertisements | undefined>;
	// What the session carries, and this side's hold there once it announced a namespace.
	#work?: Count;
	#announced?: Dispose;
	// Paths where an idle draft-18+ advertisement ended without an update, so the announce
	// loop re-offers it instead of holding a request the peer dropped.
	#lapsed = new Signal(new Set<Path.Valid>());
	#publish?: OriginConsumer;

	// What every advertisement carries on a session that negotiated the MoQ Cluster
	// extension: a hop path holding our own id, so the peer can tell that what it hears
	// back came from us. `undefined` when nothing negotiated it.
	#advert?: Cluster.Advert;

	// Our grant: only what it lets us publish is advertised and served, and a
	// shrink withdraws what it no longer covers. Undefined until the peer answers, which
	// allows everything.
	#grant: Getter<Grant | undefined>;
	// Holds every incoming request to that grant from dispatch to its end.
	#gate: Gate;

	// The bytes a request carries for a route's token, for only the tokens this session issued.
	#auth?: Carrier;

	// The connection this session serves for, whose allocator counts its subscriptions.
	#audience?: Audience;

	/**
	 * Creates a new Publisher instance.
	 *
	 * @internal
	 */
	constructor({
		quic,
		session,
		publish,
		requiresSolicitation,
		hidden = false,
		activeCount = false,
		cluster,
		peerSetup,
		grant = new Signal<Grant | undefined>(undefined),
		auth,
		audience,
		work,
	}: {
		/** The WebTransport session, for uni streams. */
		quic: WebTransportLike;
		/** The session abstraction for bidi streams and request IDs. */
		session: Session;
		/** The origin whose broadcasts this session serves; omit to publish nothing. */
		publish?: OriginConsumer;
		/** Whether the peer's SETUP asked to be told on request (MoQ Solicit). */
		requiresSolicitation: boolean;
		/** Whether the peer declared MoQ Hidden. */
		hidden?: boolean;
		/** Whether both SETUPs declared MoQ Active Count. */
		activeCount?: boolean;
		/** The Hop IDs the SETUP exchange settled (MoQ Cluster). */
		cluster?: Cluster.Hops;
		/** Deferred peer SETUP, resolved once the peer's SETUP stream is read. */
		peerSetup?: Promise<PeerSetup | undefined>;
		/** The union of our tokens' grants, which bounds what we publish. */
		grant?: Getter<Grant | undefined>;
		/** This session's tokens, which a route names for its request to carry. */
		auth?: Carrier;
		/** The connection this session serves for, whose allocator counts its subscriptions. */
		audience?: Audience;
		/** What the session carries, which announcing a namespace joins for as long as it lasts. */
		work?: Count;
	}) {
		this.#quic = quic;
		this.#work = work;
		this.#audience = audience;
		this.#datagramWriter = DatagramStream.datagramWriter(quic);
		this.#grant = grant;
		this.#gate = new Gate(grant);
		this.#auth = auth;
		this.#session = session;
		const origin = publish && wireOf(publish);
		this.#advertised = origin?.advertised ?? new Signal(new Map());
		this.#publish = publish;
		this.#requiresSolicitation = requiresSolicitation;
		this.#hidden = hidden;
		this.#activeCount = activeCount;
		this.#advert = Cluster.advertise(cluster);
		this.#peerSetup =
			peerSetup ??
			Promise.resolve({
				solicit: requiresSolicitation,
				hidden,
				activeCount,
				cluster,
				linkCost: Cost.zero,
			});
	}

	#applyPeer(peer: PeerSetup): void {
		this.#requiresSolicitation = peer.solicit ?? false;
		this.#hidden = peer.hidden;
		this.#activeCount = peer.activeCount;
		this.#advert = Cluster.advertise(peer.cluster);
	}

	/** The origin owns broadcasts; transport teardown ends this publisher's served requests. @internal */
	close(): void {
		if (!this.#closed.peek()) this.#closed.set(true);
		this.#datagramWriter?.close();
		this.#datagramWriter = undefined;
	}

	/**
	 * Handles an incoming SUBSCRIBE request on a bidi stream.
	 * Owns the full lifecycle: sends response, serves track data, waits for close.
	 *
	 * @internal
	 */
	runSubscribe(msg: Subscribe, stream: Stream): Promise<void> {
		const request = new RequestStream(stream, this.#session, this.#quic);
		return request.serve(this.#runSubscribe(msg, request));
	}

	async #runSubscribe(msg: Subscribe, request: RequestStream) {
		const joining = !Filter.isDraft20(this.#session.version);
		if (joining) this.#setJoin(msg.requestId, "pending");
		try {
			if (Namespace.reserved(msg.trackNamespace, this.#session.version)) {
				await refuseReserved(request);
				return;
			}
			await this.#serveSubscribe(msg, request);
		} finally {
			if (joining) this.#setJoin(msg.requestId, undefined);
		}
	}

	async #serveSubscribe(msg: Subscribe, request: RequestStream) {
		const version = this.#session.version;
		const name = msg.trackNamespace;
		let broadcast: broadcast.Consumer | undefined;
		let refusal: Refusal | undefined;

		// The requester leaving while the broadcast and track resolve ends the request, so a
		// cancelled subscription gives back its slot instead of holding it until the track
		// is answered, which may be never.
		const left = new AbortController();
		const cancel = new StreamError(StreamCode.Cancel, { message: "cancel" });
		void request.ended.then(() => left.abort(cancel));

		// Legal requests we can't honor are refused one at a time: serving a Range Filter
		// unfiltered would deliver objects it excluded.
		const rendezvous = msg.rendezvous;

		if (msg.rangeFilters) {
			refusal = { condition: "invalid_filter", reasonPhrase: "range filters not supported" };
		} else if (countsBack(msg.filter)) {
			refusal = { condition: "not_supported", reasonPhrase: "relative filter past the current group" };
		} else if (!this.#gate.allows(name)) {
			// Serve only what our grant lets us publish. Checked before resolving, so a denied
			// request never reaches the origin.
			refusal = { condition: "unauthorized", reasonPhrase: "not granted" };
		} else {
			try {
				broadcast = await this.#resolve(name, left.signal);
			} catch (err: unknown) {
				// Nobody is left to refuse.
				if (left.signal.aborted) {
					request.abort(cancel);
					return;
				}
				refusal = this.#failed(err, rendezvous);
			}
		}

		if (refusal) {
			await request.refuse("subscribe", refusal);
			return;
		}
		if (!broadcast) return;

		const subscribe = (source: broadcast.Consumer) => {
			// A range that resolves without the live edge has a fixed start, which is no join:
			// bound the subscription before subscribing so the refresh ratio never judges it.
			const fixed = filterRange(msg.filter, {});
			// Parked past a bounded window's end: the peer reads this stream's end as the track's.
			// Every other filter starts at the live edge, which resolves once subscribed.
			return hooks.serves(
				hooks.consumeIn(
					source.track(msg.trackName),
					atPolicy(fixed.start ? serveRequest(fixed).request : joinRequest("latest"), {
						priority: fromWire(msg.subscriberPriority),
						order: msg.groupOrder,
					}),
					this.#audience,
				),
			);
		};
		// Before any await, so a subscriber waiting on this priority is not stuck behind setup.
		// A transport without datagrams never asks: the lookup would open an upstream
		// subscription nothing here can carry.
		// Set once the stream track answers a source that keeps the kinds apart: this draft keys
		// a datagram and a group the same way, so the stream track alone answers its name.
		let suppressed = false;
		const datagramOf = () => {
			if (suppressed || DatagramStream.maxDatagramSize(this.#quic) === 0) return;
			const local = wireOf(broadcast).localDatagrams;
			const consumer = local
				? broadcast.datagrams(msg.trackName)
				: wireOf(broadcast).liveDatagrams(msg.trackName);
			if (local) consumer?.setPriority(fromWire(msg.subscriberPriority));
			return consumer;
		};
		let datagrams = datagramOf();
		let track = subscribe(broadcast);
		// A joining FETCH reads the joined group through the same source as the subscription.
		const fetchOf = (source: broadcast.Consumer): JoinFetch | undefined => {
			const wire = wireOf(source);
			const fetchGroup = wire.fetchGroup?.bind(wire);
			if (!fetchGroup) return;
			return (key, options) => fetchGroup(msg.trackName, key, options);
		};

		// A relayed name's datagram track is asked for only once its stream track is not found
		// at a source that keeps the kinds apart, as a lite-05/06 publisher does: one carrying
		// both kinds on a subscription already refused both. The stream track's refusal stands
		// when the datagram track fails too.
		const relayedDatagrams = async (err: unknown) => {
			if (
				// Withdrawn while the stream track resolved: nothing is owed, so nothing is asked.
				left.signal.aborted ||
				!hooks.trackAbsent(track) ||
				wireOf(broadcast).localDatagrams ||
				!wireOf(broadcast).distinguishesKinds ||
				DatagramStream.maxDatagramSize(this.#quic) === 0
			)
				throw err;
			datagrams?.close();
			datagrams = undefined;
			try {
				const asked = broadcast.datagrams(msg.trackName);
				datagrams = asked;
				asked.setPriority(fromWire(msg.subscriberPriority));
				return { kind: "datagram" as const, info: await untilAborted(asked.info(), left.signal) };
			} catch {
				datagrams?.close();
				datagrams = undefined;
				throw err;
			}
		};
		let datagramTrack: TrackProducer | undefined;
		const resolve = async () => {
			// A relay learns both halves from the same stream response. Only local
			// application handlers can answer either kind independently.
			const streamInfo = track.info().then((info) => ({ kind: "stream" as const, info }));
			const consumer = datagrams;
			// A name its source already publishes as a stream track is answered by that track alone,
			// so the datagram metadata never races it.
			const selected = await untilAborted(
				consumer && wireOf(broadcast).localDatagrams && !wireOf(broadcast).publishesTrack(msg.trackName)
					? Promise.any([
							streamInfo,
							consumer.info().then((info) => ({ kind: "datagram" as const, info })),
						]).catch(() => streamInfo)
					: streamInfo,
				left.signal,
			).catch((err: unknown) => relayedDatagrams(err));
			if (selected.kind === "stream" && wireOf(broadcast).distinguishesKinds) {
				suppressed = true;
				datagrams?.close();
				datagrams = undefined;
			}
			if (selected.kind === "datagram") {
				track.close();
				datagramTrack = new TrackProducer(msg.trackName, selected.info);
				track = hooks.serves(datagramTrack.subscribe(latestAt(fromWire(msg.subscriberPriority))));
				return datagramTrackInfo(selected.info);
			}
			return selected.info;
		};
		try {
			const info = await resolve().catch(async (err) => {
				if (left.signal.aborted) request.abort(cancel);
				else {
					const refusal = this.#failed(err, rendezvous, true);
					// An upstream's refusal goes on with the Retry Interval it asked for.
					if (err instanceof SubscribeRefused) refusal.retryInterval = err.retryInterval;
					await request.refuse("subscribe", refusal);
				}
				return undefined;
			});
			if (!info) return;
			datagrams ??= datagramOf();
			// Every subscription a resume makes counts toward the same PUBLISH_DONE.
			const streams: StreamCount = { opened: 0 };
			let paused = await this.#forward({
				msg,
				request,
				track,
				info,
				streams,
				datagrams,
				// A datagram-only answer's reader is this subscription's own demand.
				datagramDemand: wireOf(broadcast).localDatagrams || datagramTrack !== undefined,
				datagramTrack,
				fetch: datagramTrack ? undefined : fetchOf(broadcast),
			});
			// A pause drops the subscription, and its demand with it; a resume subscribes again as
			// a new SUBSCRIBE would, so nothing carries across but the request.
			while (paused) {
				track.close();
				if (datagramTrack) hooks.abortTrack(datagramTrack, cancel);
				datagramTrack = undefined;
				datagrams?.close();
				datagrams = undefined;
				if (paused.answer) await Message.write(request.writer, RequestOk.id, new RequestOk(), version);
				const answer = await this.#pausedSubscribe(msg, request, streams);
				if (!answer) return;
				track = subscribe(broadcast);
				// A fresh lookup, as a new SUBSCRIBE would make: the stream track may be gone.
				suppressed = false;
				datagrams = datagramOf();
				let resumed: Info;
				try {
					resumed = await resolve();
					datagrams ??= datagramOf();
					// A resume answers with the live edge, which only a granted subscriber learns.
					if (!this.#gate.allows(name)) throw unauthorized(name);
				} catch (err) {
					if (left.signal.aborted) return;
					const refusal = this.#failed(err);
					if (err instanceof SubscribeRefused) refusal.retryInterval = err.retryInterval;
					await refuseUpdate(request.writer, version, "subscribe", refusal);
					await this.#publishFailed(request, streams);
					request.close();
					return;
				}
				paused = await this.#forward({
					msg,
					request,
					track,
					info: resumed,
					streams,
					answer,
					datagrams,
					datagramDemand: wireOf(broadcast).localDatagrams || datagramTrack !== undefined,
					datagramTrack,
					fetch: datagramTrack ? undefined : fetchOf(broadcast),
				});
			}
		} finally {
			track.close();
			if (datagramTrack) hooks.abortTrack(datagramTrack, cancel);
			datagrams?.close();
		}
	}

	/**
	 * Hold a paused SUBSCRIBE, answering its updates, until one resumes it: the update to
	 * answer then, or none once the request ended.
	 *
	 * A paused subscription holds nothing upstream, so only its priority and max age change
	 * while it waits. It still ends once our grant stops covering it, as a forwarding one does.
	 */
	async #pausedSubscribe(
		msg: Subscribe,
		request: RequestStream,
		streams: StreamCount,
	): Promise<{ requestId: bigint } | undefined> {
		const version = this.#session.version;
		for (;;) {
			const revoked = new Once<true>();
			const gate = this.#gate.watch(msg.trackNamespace, () => revoked.set(true));
			if (gate.revoked()) revoked.set(true);
			let framed: Framed | undefined | true;
			try {
				framed = await race([request.next(), revoked]);
			} finally {
				gate.dispose();
			}
			if (framed === true) {
				const done = new PublishDone({
					statusCode: PublishDoneStatus.UNAUTHORIZED,
					streamCount: BigInt(streams.opened),
					reasonPhrase: "not granted",
				});
				await Message.write(request.writer, PublishDone.id, done, version);
				request.close();
				return undefined;
			}
			if (framed === undefined) {
				await request.ended;
				return undefined;
			}
			let update: SubscriptionUpdate;
			try {
				update = await this.#decodeUpdate(request, framed);
			} catch (err) {
				if (!(err instanceof UpdateFailed)) throw err;
				await this.#publishFailed(request, streams);
				request.close();
				return undefined;
			}
			this.#applyPublished(msg, update);
			if (update.params.forward === true) return { requestId: update.requestId };
			await Message.write(request.writer, RequestOk.id, new RequestOk(), version);
		}
	}

	/**
	 * Decode a SUBSCRIBE's REQUEST_UPDATE. One this publisher cannot apply is refused on the
	 * wire, and the thrown {@link UpdateFailed} ends the subscription.
	 */
	async #decodeUpdate(request: RequestStream, framed: Framed): Promise<SubscriptionUpdate> {
		const version = this.#session.version;
		if (framed.type !== 0x02)
			throw new ProtocolViolation(`unexpected message on a subscription: 0x${framed.type.toString(16)}`);
		const refused = async (condition: "not_supported" | "malformed_auth_token", reasonPhrase: string) => {
			await refuseUpdate(request.writer, version, "subscribe", { condition, reasonPhrase });
			return new UpdateFailed();
		};
		let params: Parameters;
		let requestId: bigint;
		try {
			({ params, requestId } = await Message.decode(framed.reader, async (body) => {
				const requestId = await body.u62();
				const params = await Parameters.decode(body, version, "request-update");
				return { params, requestId };
			}));
		} catch (err) {
			// Section 8.9 rejects the update, which says more than that we do not support it.
			if (err instanceof MalformedAuthToken) throw await refused("malformed_auth_token", err.message);
			throw malformed(err, "REQUEST_UPDATE");
		}
		if (params.trackPropertyFilter)
			throw new ProtocolViolation("TRACK_PROPERTY_FILTER is only allowed on SUBSCRIBE_TRACKS updates");
		const unsupported =
			[...params.bytes.keys()].some((key) => key !== 0x21n && key !== 0x23n) ||
			params.rangeFilters ||
			[...params.vars.keys()].some((key) => key !== 0x02n && key !== 0x06n && key !== 0x20n && key !== 0x22n);
		if (unsupported) throw await refused("not_supported", "REQUEST_UPDATE parameters not supported");
		try {
			const fill = params.fillParameters ? Filter.decodeFill(params.fillParameters, version) : undefined;
			return { params, requestId, fill };
		} catch (err) {
			throw malformed(err, "FILL_PARAMETERS");
		}
	}

	async #forward({
		msg,
		request,
		track,
		info,
		streams = { opened: 0 },
		answer,
		datagrams,
		datagramDemand,
		datagramTrack,
		fetch,
	}: {
		msg: Subscribe;
		request: RequestStream;
		track: TrackSubscriber;
		info: Awaited<ReturnType<TrackSubscriber["info"]>>;
		/** The data streams opened over every time the subscription forwarded. */
		streams?: StreamCount;
		/** The update a resumed SUBSCRIBE answers with REQUEST_OK instead of SUBSCRIBE_OK. */
		answer?: { requestId: bigint };
		/** A datagram track of the same name, forwarded as OBJECT_DATAGRAM beside the groups. */
		datagrams?: datagram.Consumer;
		datagramDemand: boolean;
		/** Metadata-only track whose lifetime follows the datagram sender. */
		datagramTrack?: TrackProducer;
		/** Fetches a group of the served track through its source; absent where the source cannot fetch. */
		fetch?: JoinFetch;
	}): Promise<Paused | undefined> {
		const version = this.#session.version;
		const name = msg.trackNamespace;
		const priority = fromWire(msg.subscriberPriority);
		const datagramPriority = new Signal(priority);
		const order = msg.groupOrder;
		let cache: TrackSubscriber | undefined;
		let ranking: Priority | undefined;
		// Assigned once forwarding starts. An early pause returns before that, and the finally
		// still waits so a task begun on another path cannot outlive the subscription.
		let datagramTask: Promise<void> = Promise.resolve();
		// Only violations decoding this request's frames and updates close the session. A served
		// track can carry a violation from an entirely different session.
		let violation: ProtocolViolation | undefined;
		const decodeFailed = (err: unknown): never => {
			if (err instanceof ProtocolViolation) violation = err;
			throw err;
		};
		try {
			// The model ranks higher-first, the IETF wire lower-first. Every group this
			// subscription serves carries the same publisher priority, which is what lets a
			// relay prefer catalog and audio over video when it has no subscriber preference
			// to go on.
			const publisherPriority = toWire(info.priority);

			// The filter and any fill are relative to the live edge, so snapshot it once: the
			// fill ends exactly where a Next Object subscription begins, which is what lets
			// the draft's current-group join (Next Object plus a StartGroup=1 fill) cover the
			// group with no gap and no overlap. A timed track's Object IDs are timestamp offsets
			// whether or not the request asked for track properties, so an Object ID names one frame.
			const timescale = info.timescale ?? undefined;
			// An unfiltered stream carries the entire head itself. A joining FETCH or a fill
			// needs a head we can serve now, even if the upstream already named a newer object.
			const edge =
				msg.filter.kind === "unfiltered" && !msg.fill
					? reportedEdge(track, timescale)
					: liveEdge(track, timescale);
			const fill =
				msg.fill && msg.forward && Filter.isDraft20(version)
					? fillRange(msg.fill, msg.filter, edge.largest)
					: undefined;
			const requested = filterRange(msg.filter, edge);
			// A copy, since an update moves the cursor in place and must not move the bounds too.
			const range = { ...afterFill(requested, fill, edge) };
			// What the subscriber asked for, which only a narrowing changes: the fill's split
			// moves the cursor alone, so it never gives up a stream still in range.
			const bounds = new Signal(requested);

			// The wire request tells an upstream what we need; the cursor is what actually
			// trims this subscriber, since the producer fans every cached group out to every
			// sink regardless. An absent start joins at the latest group, which is what
			// moq-lite means by joining a live track. The range's end is the inclusive last
			// group; the model's `endGroup` is exclusive.
			const asked = serveRequest(range, msg.filter, edge);
			track.update(atPolicy(asked.request, { priority, order }));
			// The live join it asks for, undefined once an absolute filter names its start.
			let join = asked.join;
			const startGroup = range.start ? range.start.group : hooks.latestKey(track);
			if (startGroup !== undefined) track.withRange({ ...rangeGroups(range), start: { included: startGroup } });
			// The live cursor's lowest group, which a fill-only update never lowers.
			let floor = startGroup ?? 0n;
			// Keep a live join where the track placed it; see `LiveJoin`. Mirrors the Rust
			// `TrackServe::keep_joined`.
			const keepJoined = () => {
				if (join !== "latest") return;
				const [resolved] = hooks.servingResolvedKeys(track, [0n]);
				if (!resolved) return;
				// The latest group may be one its upstream only reported, still on its way.
				const reported = hooks.peekLargest(track).largest?.group ?? 0n;
				join = max(resolved.start, min(floor, reported));
				const held = track.subscription.peek() ?? { ranges: [] };
				track.update(atPolicy({ ...held, ...joinRequest(join) }, rangesPolicy(held.ranges ?? [])));
			};

			// A fill reads the group cache through its own consumer, independent of the
			// subscription's cursor. Forked from this subscriber rather than resolved through
			// the broadcast again: a dynamic serve is one request per peer subscription, so
			// asking the broadcast would mint a second producer nobody has accepted.
			cache =
				fill && fill.kind !== "empty" ? track.fork(atPolicy({ ranges: [{}] }, { priority, order })) : undefined;

			const ranked = new Priority(track, info.priority);
			ranking = ranked;
			const properties = trackProperties(info, msg.propertiesWanted);

			// Where a draft-18 joining FETCH takes over the Largest group this subscription joined:
			// that FETCH carries the objects below it, so no range serves them here, even once an
			// update widens the range below the join. Mirrors the Rust `TrackServe::joined`.
			let joined: { group: bigint; object: bigint } | undefined;
			if (!Filter.isDraft20(version)) {
				const largest = edge.largest;
				let join: Join;
				if (!msg.forward) join = emptyJoin;
				else if (msg.filter.kind !== "nextObject")
					join = { condition: "not_supported", reasonPhrase: "joining filter not supported" };
				else if (!largest) join = emptyJoin;
				else {
					joined = { group: largest.group, object: largest.object + 1n };
					join = {
						namespace: name,
						info,
						key: largest.group,
						until: largest.object + 1n,
						ranking: ranked,
						track,
						head: hooks.cachedGroup(track, largest.group),
						fetch,
						closed: new AbortController(),
					};
				}
				this.#setJoin(msg.requestId, join);
			}

			if (answer) {
				// The resuming update learns where the subscription now joins.
				const parameters = new Parameters();
				if (edge.largest) parameters.largest = { groupId: edge.largest.group, objectId: edge.largest.object };
				await Message.write(request.writer, RequestOk.id, new RequestOk({ parameters }), version);
			} else {
				// Send SUBSCRIBE_OK
				const ok = new SubscribeOk({
					trackAlias: msg.requestId,
					// Required once the track has content. A Next Object subscription starts right
					// after it and recovers the group's head with a FILL from draft 20, which ends
					// here. Draft 18 recovers that same prefix with a joining FETCH.
					largest: edge.largest && { groupId: edge.largest.group, objectId: edge.largest.object },
					properties,
				});
				await Message.write(request.writer, SubscribeOk.id, ok, version);
				// A SUBSCRIBE may start paused, forwarding nothing until an update resumes it.
				if (!msg.forward) {
					msg.forward = true;
					return new Paused();
				}
			}
			console.debug(`publish ok: broadcast=${name} track=${track.name}`);

			// Groups are served below; datagrams ride beside them and must not fail this subscription.
			// A burst stays behind the group's send order, so it cannot starve the groups.
			datagramTask = datagrams
				? this.#sendDatagrams(datagrams, {
						alias: msg.requestId,
						priority: datagramPriority,
						beside: datagramTrack === undefined,
					}).then(
						() => {
							datagramTrack?.finish();
						},
						(err: unknown) => {
							if (datagramTrack) hooks.abortTrack(datagramTrack, error(err));
							else console.debug(`stopping datagrams on this subscription: ${reason(err)}`);
						},
					)
				: Promise.resolve();

			// Cancels groups still queued for a stream slot. Only the subscriber leaving counts:
			// a track that ran out of groups still has to flush the ones already queued, and we
			// close the stream ourselves below to say so.
			let forwarding = true;
			let unsubscribe!: () => void;
			const fillAbort = new AbortController();
			const unsubscribed = new Promise<void>((resolve) => {
				unsubscribe = () => {
					fillAbort.abort(
						new StreamError(StreamCode.Cancel, { message: "unsubscribed before the fill finished" }),
					);
					resolve();
				};
			});
			// The fill in flight. It never rejects.
			let filling: Promise<void> | undefined;
			const startFill = (requestId: bigint, selected: FillServe, source: TrackSubscriber) => {
				const fill: Promise<void> = this.#runFill({
					requestId,
					priority: fromWire(msg.subscriberPriority),
					publisherPriority,
					ranking: ranked,
					fill: selected,
					cache: source,
					unsubscribed,
					cancelled: fillAbort.signal,
					streams,
					timescale,
				}).finally(() => {
					if (filling === fill) filling = undefined;
				});
				filling = fill;
			};
			// The update being applied, from its decode until it is answered or fails.
			let updating: Promise<void> | undefined;
			if (fill && cache) startFill(answer?.requestId ?? msg.requestId, fill, cache);

			// Every group started, until its stream finishes or resets, and the data streams
			// opened for PUBLISH_DONE to report.
			const groups = new Set<Promise<void>>();
			// The stream serving the highest group, where a widening fill's tail resumes.
			let live: LiveGroup | undefined;
			const serveGroup = (group: group.Consumer, slice: GroupSlice) => {
				const stream: LiveGroup = { key: group.start, slice, retired: false };
				if (!live || group.start >= live.key) live = stream;
				const task = this.#runGroup({
					track,
					requestId: msg.requestId,
					group,
					publisherPriority,
					ranking: ranked,
					live: stream,
					bounds,
					unsubscribed,
					streams,
					timescale,
				});
				groups.add(task);
				void task.finally(() => groups.delete(task));
			};

			const updates = (async () => {
				for (;;) {
					const framed = await request.next().catch(decodeFailed);
					// The requester sent its last message, which ends the request only where FIN cancels.
					if (framed === undefined) return request.ended;
					// Crossed updates after PUBLISH_DONE must drain without reopening the track.
					if (!forwarding) continue;
					// A drained track waits this out, decode included, since the update may reopen its range.
					const applied = Promise.withResolvers<void>();
					updating = applied.promise;
					try {
						const update = await this.#decodeUpdate(request, framed).catch(decodeFailed);
						const { params, requestId: ownRequestId } = update;
						// update() replaces every option, so carry the rest over as Rust does.
						if (params.subscriberPriority !== undefined) {
							const priority = fromWire(params.subscriberPriority);
							const held = track.subscription.peek() ?? { ranges: [] };
							track.update(atPolicy(held, { ...rangesPolicy(held.ranges ?? []), priority }));
							datagramPriority.set(priority);
							if (datagramDemand) datagrams?.setPriority(priority);
						}
						// A fill holds one cache view. At most this decoded update waits behind
						// it; request parsing then backpressures any further fill requests.
						if (update.fill) await filling;
						const snapshot = liveEdge(track, timescale);
						this.#applyPublished(msg, update);
						const selected =
							msg.fill && Filter.isDraft20(version)
								? fillRange(msg.fill, msg.filter, snapshot.largest)
								: undefined;
						// Refused as the SUBSCRIBE would have been, and ending the subscription as Rust's does.
						if (params.subscriptionFilter !== undefined && countsBack(msg.filter)) {
							throw new StreamError(StreamCode.Internal, {
								message: "relative filter past the current group",
							});
						}
						if (params.subscriptionFilter !== undefined || selected) {
							// An update's unfiltered range explicitly lowers the floor to zero;
							// an initial unfiltered subscription still joins the live group. A
							// fill-only update keeps the range it already has.
							const requested: ServeRange =
								params.subscriptionFilter === undefined
									? bounds.peek()
									: msg.filter.kind === "unfiltered"
										? { start: { group: 0n, object: 0n } }
										: filterRange(msg.filter, snapshot);
							const tail = afterFill(requested, selected, snapshot);
							range.start = tail.start;
							range.end = tail.end;
							bounds.set(requested, true);
							// Only a new filter moves the request: the edge an old one resolved against has moved.
							if (params.subscriptionFilter !== undefined) {
								const asked = serveRequest(range, msg.filter, snapshot, join);
								join = asked.join;
								track.update({ ...track.subscription.peek(), ...asked.request });
							}
							// Below its floor the live cursor already passed every group or never owned it,
							// so lowering it for a fill-only update would hand those groups out a second time.
							let start = range.start ? range.start.group : 0n;
							if (params.subscriptionFilter === undefined) start = max(start, floor);
							floor = start;
							track.withRange({ ...rangeGroups(range), start: { included: start } });
							// The fill took the current group's head. The cursor never hands a group out
							// twice, so what its stream no longer carries resumes from the cache.
							const next = tail !== requested ? tail.start : undefined;
							const at = next?.group;
							if (next && at !== undefined && hooks.handedOut(track, at)) {
								const slice = groupSlice(range, at);
								// A stream still serving this group from the fill's edge keeps what it
								// covers, so the tail resumes where that stream stops.
								const streaming =
									live?.key === at &&
									live.slice.skip <= slice.skip &&
									!live.retired &&
									!excludes(requested, at, live.slice)
										? live
										: undefined;
								const resume = streaming ? streaming.slice.until : slice.skip;
								if (resume !== undefined && resume > slice.skip) slice.skip = resume;
								const group =
									resume !== undefined &&
									(!range.end || range.end.group >= next.group) &&
									(slice.until === undefined || slice.until > slice.skip)
										? hooks.cachedGroup(track, at)
										: undefined;
								if (group) serveGroup(group, slice);
							}
						}
						if (params.groupOrder !== undefined) {
							const held = track.subscription.peek() ?? { ranges: [] };
							track.update(atPolicy(held, { ...rangesPolicy(held.ranges ?? []), order: msg.groupOrder }));
						}
						// Every data stream closes before the pause is answered.
						if (params.forward === false) {
							if (!Filter.isDraft20(version)) this.#setJoin(msg.requestId, emptyJoin);
							throw new Paused(true);
						}
						const parameters = new Parameters();
						if (snapshot.largest)
							parameters.largest = { groupId: snapshot.largest.group, objectId: snapshot.largest.object };
						const source =
							selected && selected.kind !== "empty"
								? track.fork(
										atPolicy(
											{ ranges: [{}] },
											{ priority: fromWire(msg.subscriberPriority), order: msg.groupOrder },
										),
									)
								: undefined;
						try {
							await Message.write(request.writer, RequestOk.id, new RequestOk({ parameters }), version);
						} catch (err) {
							source?.close();
							throw err;
						}
						if (selected && source) startFill(ownRequestId, selected, source);
					} finally {
						updating = undefined;
						applied.resolve();
					}
				}
			})();
			const requestEnded = race([updates, request.ended]);
			void requestEnded.then(
				() => {
					if (forwarding) unsubscribe();
				},
				// A reset is always the peer.
				() => unsubscribe(),
			);

			// Serve groups until the track ends or the requester cancels. Serving ends with the
			// track only once no update or fill is in flight: an update may reopen the range, and
			// a reopened group the cursor never handed out is still the cursor's to serve.
			const serving = (async () => {
				for (;;) {
					const group = await servingGroup(track, keepJoined);
					if (group) {
						const slice = groupSlice(range, group.start);
						if (joined?.group === group.start && joined.object > slice.skip) {
							// The joining FETCH carries everything the range wants of this group.
							if (slice.until !== undefined && slice.until <= joined.object) {
								group.close();
								continue;
							}
							slice.skip = joined.object;
						}
						serveGroup(group, slice);
						continue;
					}
					const pending = updating ?? filling;
					if (!pending) return;
					await pending;
				}
			})();

			// Losing the grant ends the subscription, leaving the session alone.
			let revoke!: () => void;
			const revoked = new Promise<"revoked">((resolve) => {
				revoke = () => resolve("revoked");
			});
			const watch = this.#gate.watch(name, revoke);
			// The grant may have shrunk during setup, before this watcher existed.
			if (watch.revoked()) revoke();

			let publishError: Error | undefined;
			let unauthorized = false;
			let ended = false;
			try {
				const served = Symbol("served");
				const end = await race([serving.then(() => served), requestEnded, revoked]);
				if (end === "revoked") {
					console.info(`subscription no longer authorized: broadcast=${name} track=${track.name}`);
					unauthorized = true;
					unsubscribe();
				}
				ended = end === served;
			} catch (err: unknown) {
				publishError = servedError(error(err));
				// Stop forwarding at once: a pause answers only after every data stream closed.
				if (publishError instanceof Paused) {
					unsubscribe();
					track.close();
				}
			} finally {
				watch.dispose();
			}
			if (publishError || !ended) unsubscribe();
			await filling;
			if (violation) throw violation;

			// PUBLISH_DONE waits until every stream this subscription will open is closed, as
			// the draft requires, so its count is final. The subscriber leaving cancels the
			// ones still queued instead.
			await race([Promise.all(groups), unsubscribed]);
			if (publishError instanceof Paused) {
				track.close();
				await Promise.all(groups);
				return publishError;
			}

			// PUBLISH_DONE has no end location: an END_OF_TRACK object is what tells the
			// subscriber where the track ended. A range that stopped short of the end never saw
			// it, and claiming it would end the subscriber's track early.
			const final = hooks.subscriberEnd(track);
			const wireEnd = final !== undefined ? this.#wireEnd(track, final, timescale) : undefined;
			const reached =
				wireEnd !== undefined &&
				(range.end === undefined ||
					(wireEnd.object === 0n
						? range.end.group >= wireEnd.group ||
							(range.end.group + 1n === wireEnd.group &&
								(range.end.object === undefined ||
									this.#objectCapReachesEnd(track, range.end.group, range.end.object, timescale)))
						: range.end.group > wireEnd.group ||
							(range.end.group === wireEnd.group &&
								(range.end.object === undefined || range.end.object + 1n >= wireEnd.object))));
			if (!datagramTrack && ended && !publishError && wireEnd !== undefined && reached && !streams.terminalSent) {
				await this.#runEndOfTrack({
					requestId: msg.requestId,
					group: wireEnd.group,
					wireObject: wireEnd.object,
					publisherPriority,
					unsubscribed,
					streams,
				});
			}

			console.debug(`publish done: broadcast=${name} track=${track.name}`);
			if (publishError) {
				console.warn(`publish error: broadcast=${name} track=${track.name} error=${reason(publishError)}`);
			}

			// A revocation bridged from upstream, such as a moq-lite UNAUTHORIZED reset, is one here too.
			// Before draft-23 PUBLISH_DONE's EXPIRED means the subscription's own lifetime ran out,
			// so an expired token is reported as no longer granted. Draft-23 registers
			// EXPIRED_AUTH_TOKEN for it (section 12.4).
			const tokenExpired = publishError instanceof SessionError && publishError.code === SessionCode.Expired;
			if (
				(publishError instanceof StreamError && publishError.code === StreamCode.Unauthorized) ||
				(publishError instanceof SessionError &&
					(publishError.code === SessionCode.Unauthorized || publishError.code === SessionCode.Expired))
			) {
				unauthorized = true;
			}

			// PUBLISH_DONE is required for every supported draft. The peer may have already
			// closed its side to unsubscribe, in which case there is nowhere to send it.
			const updateFailed = publishError instanceof UpdateFailed;
			// A malformed upstream, such as a moq-lite MALFORMED_TRACK reset, is passed on as one.
			const malformed = publishError instanceof StreamError && publishError.code === StreamCode.MalformedTrack;
			try {
				const done = new PublishDone({
					statusCode: unauthorized
						? tokenExpired && isDraft23(version)
							? PublishDoneStatus.EXPIRED_AUTH_TOKEN
							: PublishDoneStatus.UNAUTHORIZED
						: updateFailed
							? PublishDoneStatus.UPDATE_FAILED
							: malformed
								? PublishDoneStatus.MALFORMED_TRACK
								: publishError
									? PublishDoneStatus.INTERNAL_ERROR
									: PublishDoneStatus.TRACK_ENDED,
					streamCount: BigInt(streams.opened),
					reasonPhrase: unauthorized
						? tokenExpired
							? "token expired"
							: "not granted"
						: updateFailed
							? "update failed"
							: malformed
								? "malformed track"
								: publishError
									? "internal error"
									: "track ended",
				});
				// The update reader remains the sole owner of the input during retention.
				forwarding = false;
				await Message.write(request.writer, PublishDone.id, done, version);
				const join = this.#joins.get(msg.requestId);
				if (
					ended &&
					done.statusCode === PublishDoneStatus.TRACK_ENDED &&
					join &&
					join !== "pending" &&
					"key" in join
				) {
					// Closing the request sends STOP_SENDING and can strand a late joining FETCH.
					track.close();
					datagrams?.close();
					const retain = this.#gate.watch(name, revoke);
					try {
						if (!retain.revoked()) await race([request.ended, revoked, this.#closed, this.#quic.closed]);
					} finally {
						retain.dispose();
					}
				}
			} catch {
				// Stream might already be closed by peer.
			}

			// Our close follows PUBLISH_DONE; it must not cancel data still queued for delivery.
			request.close();
		} catch (err: unknown) {
			if (violation) throw violation;
			const e = servedError(error(err));
			console.warn(`publish error: broadcast=${name} track=${track.name} error=${reason(e)}`);
			request.abort(e);
		} finally {
			// Groups still draining keep being ranked until they finish.
			ranking?.close();
			datagrams?.close();
			await datagramTask;
			track.close();
			// Idempotent, and the backstop for a throw between the fork and the fill starting:
			// #runFill closes it itself on every path it reaches.
			cache?.close();
		}
		return undefined;
	}

	/**
	 * Forward one datagram track as OBJECT_DATAGRAM beside a stream subscription.
	 *
	 * Best-effort: a missing track, an oversized payload, or a datagram the draft cannot
	 * encode is dropped. The datagram track ending does not end the stream subscription.
	 */
	async #sendDatagrams(
		datagrams: datagram.Consumer,
		options: { alias: bigint; priority: Signal<number>; beside: boolean },
	): Promise<void> {
		let info: datagram.Info;
		try {
			info = await datagrams.info();
		} catch (err) {
			console.debug(`serving the stream track without datagrams: ${reason(err)}`);
			return;
		}
		const opened = this.#datagramWriter;
		if (!opened) return;
		const publisher = info.priority;
		const rank = () => sendOrder({ priority: options.priority.peek(), publisher, position: 2 ** 36 - 1 });
		const sender = opened.open(rank());
		const dispose = options.priority.subscribe(() => sender.setPriority(rank()));
		const version = this.#session.version;
		const max = DatagramStream.maxDatagramSize(this.#quic);
		const left = hooks.datagramClosed(datagrams);
		try {
			for (;;) {
				const next = await hooks.recvDatagramWire(datagrams);
				if (!next) return;
				// Only lite-05/06 and IETF carry both kinds on one subscription. Both supply
				// a wire key, even if the route has since moved or been retracted.
				if (options.beside && next.wire === undefined) continue;
				const { datagram, wire } = next;
				let body: Uint8Array;
				try {
					body = await encodeDatagram(
						datagram,
						{
							trackAlias: options.alias,
							publisherPriority: toWire(publisher),
							wire,
						},
						version,
					);
				} catch (err) {
					console.debug(`dropping a datagram this draft cannot encode: ${reason(err)}`);
					continue;
				}
				if (body.byteLength > max) {
					console.debug(
						`dropping datagram larger than the transport limit: size=${body.byteLength} max=${max}`,
					);
					continue;
				}
				// A paused subscription must release its consumer even when transport writes stall.
				await race([sender.writer.ready, left]);
				if (left.peek() !== undefined) return;
				if (hooks.datagramExpired(next)) continue;
				await race([sender.writer.write(body), left]);
				if (left.peek() !== undefined) return;
			}
		} finally {
			dispose();
			await race([sender.close(), left]);
		}
	}

	/**
	 * Runs a group and sends its frames using ObjectStream (Subgroup delivery mode).
	 */
	async #runGroup(options: RunGroup) {
		const { requestId, track, group, publisherPriority, ranking, live, bounds, unsubscribed, streams, timescale } =
			options;
		const { slice } = live;
		const excluded = Promise.withResolvers<void>();
		let rangeError: Error | undefined;
		// Set once the FIN is written, which keeps what the stream delivered.
		let finished = false;
		const narrowed = () => {
			if (excludes(bounds.peek(), group.start, slice)) {
				if (!finished) live.retired = true;
				rangeError = new StreamError(StreamCode.Cancel, { message: "group excluded by range update" });
				hooks.releaseGroupReader(group, rangeError);
				excluded.resolve();
			}
		};
		const changed = bounds.subscribe(narrowed);
		narrowed();
		// The subscription's budget, or an eviction of what is left to read, may give up on the
		// group mid-write, which abandons the stream. A group already given up never starts the write.
		const givenUp = new GivenUp(group);
		try {
			// Opens wait for stream credit in send order, and the place ranks this one against
			// the subscription's other groups while it waits.
			// Watch the group while the open waits, and release that watch once it settles.
			const place = ranking.reserve(group.start, frameBound(slice.skip));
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
					version: this.#session.version,
					sendOrder: place.rank,
					cancel: race([unsubscribed, abandoned, excluded.promise]),
					group: true,
					carried: { track: hooks.subscriberDemand(track), group: group.start },
				});
			} finally {
				opened.resolve();
				place.release();
			}
			if (!stream) {
				hooks.releaseGroupReader(group, failure ?? new Error("unsubscribed while waiting for a stream"));
				return;
			}
			streams.opened += 1;
			// A REQUEST_UPDATE re-ranks the subscription, so a group already on the wire follows it.
			ranking.add(stream, group.start, frameBound(slice.skip));

			// Object 0 names the keys just below this group the track declared skipped, a
			// best-effort drop signal; a stream starting past object 0 carries no object 0.
			// The relay may still be waiting for the head carrying the gap.
			const canHaveGap = slice.skip === 0n && group.start > 0n;
			const groupGap = () => (canHaveGap ? hooks.skippedBelow(track, group.start) : 0n);
			const header = new GroupMessage({
				trackAlias: requestId,
				groupId: group.start,
				subGroupId: 0n,
				publisherPriority,
				flags: {
					// A timed frame can carry TIMESTAMP_TIE. Object 0 can learn its gap after this header.
					hasExtensions: timescale !== undefined || group.frameCount === 0 || canHaveGap,
					hasSubgroup: false,
					hasSubgroupObject: false,
					// A FIN never claims the group's end: an explicit END_OF_GROUP does, once the
					// group finished, as in Rust.
					hasEnd: false,
					hasPriority: true,
					// Only honest when the stream really starts at the group's first object;
					// a trimmed head starts partway through. A timed slice past Object 0 may still
					// start at frame 0, which its first read below settles.
					firstObject: slice.skip === 0n,
				},
			});

			// A pause or the subscriber leaving resets the stream, even mid-write: a write
			// parked on flow control would otherwise hold the pause's answer indefinitely.
			// CANCELLED, as the draft asks of a reset the subscriber caused: 0 would read as our failure.
			let left: StreamError | undefined;
			const cancelled = unsubscribed.then(() => {
				left = new StreamError(StreamCode.Cancel, { message: "unsubscribed while serving the group" });
			});
			// Either ends serving the group: made once, so each read and write races one promise for both.
			const stopped = race([cancelled, excluded.promise]).then(() => false as const);
			// The stream closing ends the read too, told apart from the group finishing. Made once,
			// so a long group's reads all race the same promise.
			const closed = stream.closed.then(() => false as const);
			// A reset with no read left to race it is handled where the stream is.
			closed.catch(() => {});
			// Writing the group stops for the pause too; the drain below answers it without a reset.
			// One race covers the budget and both, rather than racing the budget's race again.
			const send = async (op: () => Promise<unknown>) => {
				const stop = await givenUp.write(op, stopped);
				if (stop) throw stop;
				if (left) throw left;
				if (rangeError) throw rangeError;
			};

			try {
				const ids = timescale && new TimedIds(group.start, timescale);
				// Reading from the filter's start drops the objects below it: they are outside the
				// requested range, so skipping them is not a gap. A moq-timestamp ID follows the
				// one before it, so a timed read walks from frame 0.
				const readNext = () =>
					race([hooks.readGroupFrame(group, false, ids ? 0 : frameBound(slice.skip)), closed, stopped]);
				// A timed slice past Object 0 starts at frame 0 only when frame 0's ID reaches it, so its
				// header waits on the first read, which the loop below then sends, as the Rust
				// `describe` waits for a write. A slice that selects nothing needs no frame.
				let held: { read: Awaited<ReturnType<typeof readNext>> } | undefined;
				if (
					timescale !== undefined &&
					slice.skip > 0n &&
					(slice.until === undefined || slice.until > slice.skip)
				) {
					const read = await readNext();
					// Frame 0's ID counts from the group's start alone.
					if (read && read.index === 0) {
						const dts = BigInt(floorAt(read.frame.timestamp, timescale));
						header.flags.firstObject = timestampObjectId(group.start, undefined, dts).id >= slice.skip;
					} else if (read === undefined && group.frameCount === 0 && group.end !== undefined) {
						// A whole empty group starts with GROUP_FIN.
						header.flags.firstObject =
							timestampObjectId(group.start, undefined, group.end).id >= slice.skip;
					}
					held = { read };
				}
				await send(() => header.encode(stream, this.#session.version));
				let priorObject: bigint | undefined;
				let next = slice.skip;
				// Whether the group finished, rather than the range or a stop ending the read.
				let ended = false;

				for (;;) {
					// The filter ends inside this group: everything at `until` and beyond is
					// outside the requested range, so stop without waiting for the group's end.
					if (slice.until !== undefined && next >= slice.until) break;

					const read = held ? held.read : await readNext();
					held = undefined;
					if (left) throw left;
					if (rangeError) throw rangeError;
					if (read === undefined) ended = true;
					if (!read) break;

					const { id, tie } = ids ? ids.next(read) : { id: BigInt(read.index), tie: undefined };
					next = id + 1n;
					if (slice.until !== undefined && id >= slice.until) break;
					if (id < slice.skip) continue;

					// A frame written in pieces streams its payload after the header.
					const chunks = read.chunks;
					const gap = read.index === 0 ? groupGap() : undefined;
					const obj = chunks?.size
						? new Frame({ streamed: chunks.size, groupGap: gap, tie })
						: new Frame({ payload: chunks ? new Uint8Array(0) : read.frame.payload, groupGap: gap, tie });
					const delta = priorObject === undefined ? id : id - priorObject - 1n;
					priorObject = id;
					await send(() => obj.encode(stream, header.flags, this.#session.version, delta));
					// Even an empty one: it is an object only once committed, and may still be aborted.
					if (chunks) await send(() => sendPayload(chunks, (chunk) => stream.write(chunk), stream.closed));
					if (read.index === 0) stream.markHead();
				}

				if (ended && ids && group.end !== undefined) {
					const { id, tie } = ids.finish(group.end);
					if (id >= slice.skip && (slice.until === undefined || id < slice.until)) {
						const delta = priorObject === undefined ? id : id - priorObject - 1n;
						const fin = new Frame({
							payload: new Uint8Array(0),
							groupFin: true,
							tie,
							groupGap: group.frameCount === 0 ? groupGap() : undefined,
						});
						await send(() => fin.encode(stream, header.flags, this.#session.version, delta));
						priorObject = id;
					}
				}

				// The track ends right after this group's last object, so the marker rides this
				// stream rather than a separate one.
				const last = ids ? ids.nextMin() : BigInt(group.frameCount);
				const end = hooks.subscriberEnd(track);
				const inRange = last >= slice.skip && (slice.until === undefined || last < slice.until);
				const marked = ended && inRange && end?.group === group.start && end.frame === group.frameCount;
				// A finished group ends with END_OF_GROUP one past its last object, unless the
				// END_OF_TRACK below marks that place or the range misses it: a filter starting
				// past the group's end, or one stopping short of it. One that ended only since no
				// route held more of it may be short, so its FIN alone ends the stream, as in Rust.
				if (ended && !marked && inRange && !hooks.groupEndedShort(group)) {
					const endDelta = priorObject === undefined ? last : last - priorObject - 1n;
					await send(() => new Frame().encode(stream, header.flags, this.#session.version, endDelta));
				} else if (marked) {
					const endDelta = priorObject === undefined ? last : last - priorObject - 1n;
					await send(() =>
						new Frame({ endOfTrack: true }).encode(stream, header.flags, this.#session.version, endDelta),
					);
				}

				stream.close();
				finished = true;
				// The stream holds every byte it owes, so frames past a range's end failing upstream
				// can no longer give it up: release the read, leaving the budget.
				group.close();
				// Its bytes still hold the connection until acknowledged, so a group gone stale
				// meanwhile is reset like one still serving, as the Rust `GroupServe` does, unless
				// only the FIN remains: a reset then could turn clean EOF into loss. Awaited even
				// without a marker: PUBLISH_DONE waits on this group, so the track, whose timeline
				// judges the budget, stays open until the stream settles.
				const settled = async () => {
					const stop = await givenUp.write(() => stream.closed);
					if (stop) {
						if (!(await stream.acknowledged())) throw stop;
						await stream.closed;
					}
				};
				const delivered = await race([
					settled().then(() => true),
					unsubscribed.then(() => false),
					excluded.promise.then(() => false),
				]);
				// Only a stream that closed cleanly delivered the marker: one reset after its FIN
				// may not have, which leaves the standalone fallback in place, as in Rust.
				if (marked) streams.terminalSent = delivered === true;
			} catch (err: unknown) {
				stream.reset(servedError(error(err)));
			} finally {
				// A closed stream may still have data queued behind its FIN, so it keeps
				// competing at its rank until the stream settles.
				void stream.closed.catch(() => {}).then(() => ranking.remove(stream));
			}
		} catch (err: unknown) {
			// A failed open has no stream to reset, but still ends only this group.
			hooks.releaseGroupReader(group, error(err));
		} finally {
			changed();
			givenUp.close();
			group.close();
		}
	}

	/**
	 * Where the track ends on this subscription's wire: past the moq-timestamp ID of the last frame
	 * before `final` when `timescale` is set, else `final` itself. Undefined when this copy cannot
	 * prove that ID, which is no end to declare. Mirrors the Rust `wire_end`.
	 */
	#wireEnd(track: TrackSubscriber, final: TrackPosition, timescale: Timescale | undefined): Location | undefined {
		if (!timescale || final.frame <= 0) return { group: final.group, object: BigInt(final.frame) };
		const cached = hooks.cachedGroup(track, final.group);
		if (!cached) return undefined;
		try {
			const settled = hooks.groupSettledFrames(cached);
			// An empty finished group was delivered, moving the subscriber's live edge past it.
			if (settled === 0) return { group: final.group + 1n, object: 0n };
			const frame = settled === undefined ? final.frame : Math.min(final.frame, settled);
			const id = hooks.groupTimedId(cached, frame - 1, timescale);
			if (id === undefined) return undefined;
			const last =
				frame === settled && cached.end !== undefined ? timestampObjectId(cached.start, id, cached.end).id : id;
			return { group: final.group, object: last + 1n };
		} finally {
			cached.close();
		}
	}

	/**
	 * Whether a range ending at object `cap` of `group` reaches that group's last object, on this
	 * subscription's wire. A timed group this copy cannot prove the last ID of doesn't.
	 */
	#objectCapReachesEnd(
		track: TrackSubscriber,
		group: bigint,
		cap: bigint,
		timescale: Timescale | undefined,
	): boolean {
		const cached = hooks.cachedGroup(track, group);
		if (cached) {
			try {
				const count = hooks.groupSettledFrames(cached) ?? cached.frameCount;
				if (count === 0) return !timescale || cached.end === undefined || cap >= cached.end - group;
				const last = timescale ? hooks.groupTimedId(cached, count - 1, timescale) : BigInt(count - 1);
				if (last === undefined) return false;
				return (
					cap >=
					(timescale && cached.end !== undefined ? timestampObjectId(group, last, cached.end).id : last)
				);
			} finally {
				cached.close();
			}
		}
		const largest = hooks.objectLargest(track);
		if (largest === undefined || largest.group < group) return true;
		// An ordinal only bounds a moq-timestamp ID from below.
		if (largest.group === group && !timescale) return cap >= BigInt(largest.frame);
		return false;
	}

	/** Preserve the original terminal on a separate stream when its group already sent FIN. */
	async #runEndOfTrack(options: {
		requestId: bigint;
		group: bigint;
		wireObject: bigint;
		publisherPriority: number;
		unsubscribed: Promise<void>;
		streams: StreamCount;
	}) {
		const { requestId, group, wireObject, publisherPriority, unsubscribed, streams } = options;
		const version = this.#session.version;
		const stream = await Writer.tryOpen(this.#quic, { cancel: unsubscribed, version }).catch(() => undefined);
		if (!stream) return;
		streams.opened += 1;

		try {
			const header = new GroupMessage({
				trackAlias: requestId,
				groupId: group,
				subGroupId: 0n,
				publisherPriority,
				flags: {
					hasExtensions: false,
					hasSubgroup: false,
					hasSubgroupObject: false,
					hasEnd: false,
					hasPriority: true,
					firstObject: wireObject === 0n,
				},
			});
			await header.encode(stream, version);
			await new Frame({ endOfTrack: true }).encode(stream, header.flags, version, wireObject);
			stream.close();
		} catch (err: unknown) {
			stream.reset(servedError(error(err)));
		}
	}

	/**
	 * Serve the largest group's head on its own draft-22 fetch stream.
	 *
	 * A fill is a promise once requested. An empty range opens no stream, but a range we
	 * cannot serve still opens one and resets it right after the FETCH_HEADER, the draft's
	 * fill-failure signal. Nothing here touches the subscription either way.
	 */
	async #runFill(options: RunFill) {
		const { requestId, ranking, fill, cache, publisherPriority, unsubscribed, cancelled, streams, timescale } =
			options;
		const version = this.#session.version;

		// Everything is inside the try so the cache fork is released on every path out,
		// including a transport failure while opening the stream.
		let stream: Writer | undefined;
		try {
			if (fill.kind === "empty") return;

			// A fill we cannot serve is reset right after its header, so it needs no rank.
			const key = fill.kind === "group" ? fill.start.group : undefined;
			const object = fill.kind === "group" ? frameBound(fill.start.object) : 0;
			stream = await Writer.tryOpen(this.#quic, {
				cancel: unsubscribed,
				version,
				sendOrder: key === undefined ? undefined : ranking.rank(key, object),
			});
			if (!stream) {
				console.debug(`fill stream failed to open: fill=${requestId}`);
				return;
			}
			streams.opened += 1;
			if (key !== undefined) ranking.add(stream, key, object);

			await untilAborted(new FetchHeader({ requestId }).encode(stream, version), cancelled);

			if (fill.kind !== "group") {
				throw new Error("fill is not supported");
			}

			const out = new FetchWriter({ stream, version, priority: publisherPriority });
			// Judged by the subscription's budget, as the Rust fill's fetched group is, so a fill
			// parked on flow control or awaiting its acknowledgement gives up once it goes stale.
			const group = hooks.judgedGroup(cache, fill.start.group);
			if (!group) throw new NotFound("fill group unavailable");
			const given = untilGivenUp(group, cancelled);
			try {
				await this.#writeFetchGroup({
					out,
					group,
					track: cache,
					slice: groupSlice(fill, group.start),
					timescale,
					cancelled: given.signal,
				});
				stream.close();
				// The stream holds every byte it owes, so frames past its range failing upstream can
				// no longer give it up: release the read, leaving the budget, as `#runGroup` does.
				group.close();
				// Its bytes still hold the connection until acknowledged, so a group gone stale
				// meanwhile, or the subscriber leaving, resets it, as the Rust `RunFill` does.
				await untilFin(
					stream,
					stream.closed.catch(() => undefined),
					given.signal,
					cancelled,
				);
			} finally {
				given.release();
				group.close();
			}
			console.debug(`fill complete: fill=${requestId}`);
		} catch (err: unknown) {
			// A fill never fails the subscription; its own stream carries the failure.
			const e = error(err);
			console.debug(`fill failed, resetting its stream: fill=${requestId} error=${reason(e)}`);
			stream?.reset(servedError(e));
		} finally {
			// Ranked until it settles, like a group stream.
			if (stream) {
				const opened = stream;
				void opened.closed.catch(() => {}).then(() => ranking.remove(opened));
			}
			cache.close();
		}
	}

	/** Serve one group, keeping a requester's FIN distinct from a cancellation. @internal */
	runFetch(msg: Fetch, stream: Stream): Promise<void> {
		const request = new RequestStream(stream, this.#session, this.#quic, { finCancels: false });
		return request.serve(this.#runFetch(msg, request));
	}

	async #runFetch(msg: Fetch, request: RequestStream) {
		const { type } = msg;
		const version = this.#session.version;
		if ("trackNamespace" in type && Namespace.reserved(type.trackNamespace, version))
			return refuseReserved(request);
		if (msg.rangeFilters)
			return request.refuse("fetch", {
				condition: "invalid_filter",
				reasonPhrase: "range filters not supported",
			});

		// FILL_TIMEOUT is advisory. Only cancellation, source failure, or losing the grant
		// can interrupt a historical fill or a write parked on flow control.
		const stop = new AbortController();
		const cancel = new StreamError(StreamCode.Cancel, { message: "FETCH cancelled" });
		void request.ended.then(() => stop.abort(cancel));
		void request.next().then(
			(framed) => framed && request.abort(new ProtocolViolation("unexpected message on a FETCH")),
			() => undefined,
		);
		const denied: Refusal = { condition: "unauthorized", reasonPhrase: "not granted" };
		let watch: ReturnType<Gate["watch"]> | undefined;
		let group: group.Consumer | undefined;
		let stream: Writer | undefined;
		let ranking: Priority | undefined;
		let read: ReadHistory | undefined;
		let answering = false;
		try {
			const join = "subscription" in type ? await this.#joinOf(type.subscription, stop.signal) : undefined;
			if (join && "condition" in join) return request.refuse("fetch", join);
			const name = "trackNamespace" in type ? type.trackNamespace : join?.namespace;
			if (name === undefined) return request.refuse("fetch", missingJoin);
			watch = this.#gate.watch(name, () => stop.abort(unauthorized(name)));
			if (watch.revoked()) return request.refuse("fetch", denied);
			const priority = fromWire(msg.subscriberPriority);
			let selection: Selection;
			let info: Info;
			let source: TrackProducer | undefined;
			if ("subscription" in type) {
				if (!join || this.#joins.get(type.subscription) !== join) return request.refuse("fetch", missingJoin);
				const { key } = join;
				if (type.kind === "absoluteJoining" && type.group > key)
					return request.refuse("fetch", {
						condition: "invalid_range",
						reasonPhrase: "past the joined group",
					});
				if (type.kind === "absoluteJoining" ? type.group < key : type.offset !== 0n)
					return request.refuse("fetch", {
						condition: "not_supported",
						reasonPhrase: "before the joined group",
					});
				info = join.info;
				ranking = join.ranking;
				selection = {
					kind: "joining",
					key,
					start: { group: key, object: 0n },
					end: { group: key, object: join.until ?? 0n },
				};
				// Transfer the detached head once. Further requests can use the ordinary cache, or fetch
				// a group the subscription learned of before it arrived, given up with the subscription.
				group = join.head ?? hooks.cachedGroup(join.track, key);
				join.head = undefined;
				if (!group && join.fetch)
					group = await join.fetch(key, {
						priority,
						signal: AbortSignal.any([stop.signal, join.closed.signal]),
						drain: stop.signal,
					});
			} else {
				const bounds = fetchBounds(type);
				if ("condition" in bounds) return request.refuse("fetch", bounds);
				const wire = wireOf(await this.#resolve(name, stop.signal));
				// A released copy can answer metadata from the head alone. For a range, hold
				// that copy only if it can also serve the requested history.
				const found = await wire.resolveTrackInfo(
					type.trackName,
					stop.signal,
					"start" in bounds && bounds.start.group !== bounds.end.group
						? {
								kind: "subscribe",
								ranges: [{ start: bounds.start.group, end: bounds.end.group }],
								placed: new Map([[0, bounds.start.group]]),
							}
						: undefined,
				);
				if (found === undefined) throw new NotFound(`track ${type.trackName}`);
				info = found;
				source = wire.cached?.(type.trackName);
				const state = source && hooks.fetchState(source);
				const range = selectFetch(bounds, state);
				if ("condition" in range) return request.refuse("fetch", range);
				read = (start, end, order) => {
					const reader = wire.subscribe(type.trackName, {
						ranges: [{ start, end, priority, order }],
						placed: new Map([[0, start]]),
					});
					hooks.fetches(reader, true);
					return reader;
				};
				const last = await findLast({ range, source, read, signal: stop.signal });
				if ("condition" in last) return request.refuse("fetch", last);
				const { key } = last;
				try {
					if (msg.groupOrder === "descending" && range.start.group !== key)
						return request.refuse("fetch", {
							condition: "not_supported",
							reasonPhrase: "descending range",
						});
					selection = { ...range, key };
					// The wire lookup takes a cached group synchronously or asks the track's history
					// responder. A copy without a FETCH path can still serve what it holds.
					group = wire.fetchGroup
						? await wire.fetchGroup(type.trackName, key, {
								priority,
								signal: stop.signal,
								drain: stop.signal,
							})
						: state?.group(key)?.mirror();
				} finally {
					last.release();
				}
			}
			if (!group)
				return request.refuse("fetch", { condition: "does_not_exist", reasonPhrase: "group unavailable" });
			const { key, start } = selection;
			const given = untilGivenUp(group, stop.signal);
			try {
				const signal = given.signal;
				// Until FETCH_OK the join still depends on its subscription. Once answered,
				// the stream owns the head and only cancellation or grant loss may cut it short.
				const preparing = join ? AbortSignal.any([signal, join.closed.signal]) : signal;
				const result = await settleFetch({ selection, group, info, source, version, signal: preparing });
				if ("condition" in result) return request.refuse("fetch", result);
				const ok = new FetchOk({ ...result, properties: trackProperties(info, msg.propertiesWanted) });
				preparing.throwIfAborted();
				answering = true;
				await untilAborted(Message.write(request.writer, FetchOk.idFor(version), ok, version), signal);
				const stopped = new Promise<void>((resolve) => {
					if (signal.aborted) resolve();
					else signal.addEventListener("abort", () => resolve(), { once: true });
				});
				stream = await Writer.tryOpen(this.#quic, {
					version,
					sendOrder: ranking?.rank(key, 0) ?? sendOrder({ priority }),
					cancel: stopped,
				});
				if (!stream) throw signal.reason;
				ranking?.add(stream, key, 0);
				await untilAborted(new FetchHeader({ requestId: msg.requestId }).encode(stream, version), signal);
				const out = new FetchWriter({ stream, version, priority: toWire(info.priority) });
				if (read && source && start.group < key)
					await this.#writeFetchBelow({ out, read, source, start, end: key, info, cancelled: signal });
				await this.#writeFetchGroup({
					out,
					group,
					track: join?.track ?? source,
					timescale: info.timescale ?? undefined,
					cancelled: signal,
					slice: {
						skip: start.group === key ? start.object : 0n,
						until: result.until,
					},
					tail: result.complete ? result.endOfTrack : undefined,
				});
				// Draft-20/22 still answer only through the actual last group. On draft-18
				// released readers reject markers, so keep dense prefixes free of them.
				const asked = selection.end;
				if (
					source &&
					msg.groupOrder !== "descending" &&
					!result.endOfTrack &&
					!result.largest &&
					key < asked.group &&
					(isDraft23(version) || (!Filter.isDraft20(version) && out.sparse)) &&
					out.wrote(key) &&
					asked.group - key <= hooks.fetchState(source).skippedBelow(asked.group + 1n)
				) {
					await out.missing(
						asked.group,
						EndOfRange.NonExistent,
						signal,
						asked.object === 0n ? WHOLE_GROUP : asked.object - 1n,
					);
				}
				stream.close();
				// Release the read at the cap, but keep judging Max Age until FIN is acknowledged.
				group.close();
				await untilFin(stream, stream.closed, signal, stop.signal);
			} finally {
				given.release();
				group.close();
			}
		} catch (err) {
			const revoked = watch?.revoked();
			if (answering || (stop.signal.aborted && !revoked)) {
				const failure = servedError(error(stop.signal.aborted ? stop.signal.reason : err));
				stream?.reset(failure);
				request.abort(failure);
			} else await request.refuse("fetch", revoked ? denied : this.#failed(err));
		} finally {
			if (stream) ranking?.remove(stream);
			watch?.dispose();
			stop.abort();
		}
	}

	#setJoin(id: bigint, join: Join | "pending" | undefined) {
		const prior = this.#joins.get(id);
		if (prior && prior !== "pending" && "key" in prior) {
			prior.closed.abort(new NotFound("subscription ended"));
			prior.head?.close();
		}
		if (join) this.#joins.set(id, join);
		else this.#joins.delete(id);
		if (join === "pending") return;
		const waiting = this.#waiting.get(id);
		if (!waiting) return;
		this.#waiting.delete(id);
		for (const waiter of waiting) waiter.set(join ?? missingJoin);
	}

	// A joining FETCH can beat SUBSCRIBE on its own stream. Only wake waiters for this ID,
	// and hold each one no longer than its request or the reordering deadline.
	async #joinOf(id: bigint, signal: AbortSignal): Promise<Join> {
		const current = this.#joins.get(id);
		if (current && current !== "pending") return current;
		const waiting = this.#waiting.get(id) ?? new Set<Once<Join>>();
		this.#waiting.set(id, waiting);
		const waiter = new Once<Join>();
		waiting.add(waiter);
		const done = new AbortController();
		const expired = sleep(Duration.millis(REQUEST_TIMEOUT_MS), { signal: done.signal }).catch(() => undefined);
		try {
			const result = await raceAborted([waiter, expired], signal);
			if (result) return result;
			return this.#joins.has(id) ? { condition: "timeout", reasonPhrase: "subscription not ready" } : missingJoin;
		} finally {
			done.abort();
			waiting.delete(waiter);
			if (!waiting.size && this.#waiting.get(id) === waiting) this.#waiting.delete(id);
		}
	}

	/**
	 * Stream the groups of a range FETCH below its last, `end`, in order. Each is read only once the
	 * one before it is written, and the keys between two are marked never produced when the track
	 * proves it, else unknown. Mirrors the Rust `FetchRangeWrite`.
	 */
	async #writeFetchBelow(options: {
		out: FetchWriter;
		read: ReadHistory;
		source: TrackProducer;
		start: Location;
		end: bigint;
		info: Info;
		cancelled: AbortSignal;
	}): Promise<void> {
		const { out, read, source, start, end, info, cancelled } = options;
		let next = start.group;
		const mark = async (key: bigint) => {
			if (key <= next) return;
			const skipped = key - next <= hooks.fetchState(source).skippedBelow(key);
			await out.missing(key - 1n, skipped ? EndOfRange.NonExistent : EndOfRange.Unknown, cancelled);
		};
		const reader = read(start.group, end - 1n, "ascending").ordered();
		try {
			for (;;) {
				const group = await untilAborted(race([reader.nextGroup(), out.stream.closed]), cancelled);
				if (!group) break;
				if (group.start < next || group.start >= end) {
					group.close();
					continue;
				}
				const given = untilGivenUp(group, cancelled);
				try {
					await mark(group.start);
					next = group.start + 1n;
					await this.#writeFetchGroup({
						out,
						group,
						timescale: info.timescale ?? undefined,
						cancelled: given.signal,
						track: source,
						slice: { skip: group.start === start.group ? start.object : 0n },
						tail: false,
					});
				} finally {
					given.release();
					group.close();
				}
			}
			await mark(end);
		} finally {
			reader.close();
		}
	}

	/**
	 * Stream one group's selected objects for a FETCH or subscription fill.
	 * A bound ends the response without waiting for the live group's end.
	 */
	async #writeFetchGroup({
		out,
		track,
		group,
		slice,
		timescale,
		cancelled,
		tail,
	}: {
		/** For a complete FETCH, whether the end is also the track's. */
		tail?: boolean;
		out: FetchWriter;
		track?: TrackProducer | TrackSubscriber;
		group: group.Consumer;
		slice: GroupSlice;
		timescale?: Timescale;
		cancelled: AbortSignal;
	}): Promise<void> {
		// A join can start before Object 0 arrives. Sample its gap only as we write it.
		const gap = (ordinal: number) => {
			if (!track || ordinal !== 0 || slice.skip !== 0n) return;
			return track instanceof TrackProducer
				? hooks.fetchState(track).skippedBelow(group.start)
				: hooks.skippedBelow(track, group.start);
		};
		let next = slice.skip;
		const from =
			timescale && slice.skip
				? (hooks.readerTimedFrame(group, slice.skip, timescale) ?? 0)
				: timescale
					? 0
					: frameBound(slice.skip);
		const prior = timescale && from > 0 ? hooks.groupTimedId(group, from - 1, timescale) : undefined;
		const ids = timescale && new TimedIds(group.start, timescale, from, prior);

		// The subscriber leaving has to end the fill too. An absolute filter ending below the
		// edge with no end object leaves `until` unset, so this reads until the group closes,
		// which a still-open past group may never do. Watching only the fetch stream would
		// then pin the group and the cache subscription behind it for the life of the track.
		for (;;) {
			// The group may keep growing, but everything at `until` and beyond belongs to the
			// subscription, so stop without waiting for the group's end.
			if (slice.until !== undefined && next >= slice.until) break;

			// Reading from the fill's start drops everything below it; see the same read in #runGroup.
			const frame = await untilAborted(
				race([hooks.readGroupFrame(group, false, from), out.stream.closed]),
				cancelled,
			);
			if (!frame) {
				if (ids && group.end !== undefined) {
					const { id, tie } = ids.finish(group.end);
					if (id >= slice.skip && (slice.until === undefined || id < slice.until))
						await out.object(group.start, undefined, cancelled, id, tie, gap(group.frameCount));
				}
				break;
			}
			const timed = ids?.next(frame);
			const oid = timed?.id ?? BigInt(frame.index);
			const tie = timed?.tie;
			next = oid + 1n;
			if (slice.until !== undefined && oid >= slice.until) break;
			if (oid < slice.skip) continue;
			await out.object(group.start, frame, cancelled, oid, tie, gap(frame.index));
		}
		if (tail !== undefined) await out.end(group.start, tail, cancelled);
	}

	/**
	 * Report each broadcast our origin publishes that our grant does not cover;
	 * see {@link enforceGrant}.
	 *
	 * @internal
	 */
	async runEnforce(setupAnswered: Promise<void>, auth?: AuthSession): Promise<void> {
		await enforceGrant({ quic: this.#quic, advertised: this.#advertised, grant: this.#grant, setupAnswered, auth });
	}

	/**
	 * Handles an incoming SUBSCRIBE_NAMESPACE on a bidi stream.
	 *
	 * On draft-16 and later every visible match is a NAMESPACE on this stream, whatever
	 * the peer's SETUP said. A NAMESPACE is discovery, not a route, so a peer that also
	 * hears the unsolicited PUBLISH_NAMESPACE still gets the match here.
	 *
	 * @internal
	 */
	runSubscribeNamespace(msg: SubscribeNamespace, stream: Stream): Promise<void> {
		const request = new RequestStream(stream, this.#session, this.#quic);
		return this.#withdrawal.track(request.serve(this.#runSubscribeNamespace(msg, request)));
	}

	async #runSubscribeNamespace(msg: SubscribeNamespace, request: RequestStream) {
		if (Namespace.reserved(msg.namespace, this.#session.version)) {
			await refuseReserved(request);
			return;
		}
		if (this.#withdrawal.closing.peek()) return;
		const peer = await race([
			this.#peerSetup,
			this.#withdrawal.closing.then(() => undefined),
			request.ended.then(() => undefined),
		]);
		if (!peer || this.#withdrawal.closing.peek()) return;
		this.#applyPeer(peer);
		const version = this.#session.version;
		let prefix = msg.namespace;

		const ending = request.ended;
		const readUpdate = () =>
			(async () => {
				const framed = await request.next();
				return { update: framed && (await namespaceUpdate(framed, version)) };
			})().catch((err: unknown) => ({ error: error(err) }));
		let updating: ReturnType<typeof readUpdate> | undefined = readUpdate();
		const cursor = new RouteCursor();
		const reset = changes(this.#grant)?.subscribe(() => cursor.reset());
		let dispose: Dispose | undefined;
		try {
			const answer = async (activeCount?: number) => {
				const parameters = new Parameters();
				parameters.activeCount = activeCount;
				await Message.write(request.writer, RequestOk.id, new RequestOk({ parameters }), version);
			};

			// MoQ Active Count: the OK counts what the first pass below sends, so it waits for
			// that pass. Otherwise answer now.
			let answered = !this.#activeCount;
			if (answered) await answer();

			// Hidden namespaces are left out unless the peer opted in (MoQ Hidden).
			const visible = (covered: Path.Valid) => !this.#hidden || msg.hidden || !hiddenBelow(prefix, covered);
			const carries = (covered: Path.Valid) => visible(covered) && this.#gate.allows(covered);

			// Inline entries always land, and the receiver treats a repeated NAMESPACE as a
			// replacement, so repricing one is just sending it again, a new original
			// publisher included, as Rust does.
			const namespace = async (suffix: Path.Valid, snap: Advertised): Promise<Answer> => {
				// MoQ Cluster puts the Parameters field on NAMESPACE.
				const params = this.#advert !== undefined ? this.#params(snap.route) : undefined;
				const entry = new SubscribeNamespaceEntry({ suffix, params });
				await Message.write(request.writer, SubscribeNamespaceEntry.id, entry, version);
				return "held";
			};
			const target: Target = {
				advertise: namespace,
				update: namespace,
				held: () => undefined,
				carry: () => undefined,
				withdraw: async (suffix) => {
					const done = new SubscribeNamespaceEntryDone({ suffix });
					await Message.write(request.writer, SubscribeNamespaceEntryDone.id, done, version);
				},
			};

			// Keyed by suffix, as the entries name them.
			const ns = new Namespaces();

			for (;;) {
				// Subscribe BEFORE reconciling, for the same reason as
				// {@link runPublishNamespaces}: a publish landing while an advertisement
				// waits for its reply only notifies listeners already registered.
				// A grant change re-diffs the same way, withdrawing what it no longer covers.
				// The loop top re-reads the table, so an ended origin still stops it there.
				const change = nextChange(this.#advertised, changes(this.#grant));
				dispose = change.dispose;
				const { changed } = change;
				const advertised = this.#advertised.peek();
				const origin = this.#publish && wireOf(this.#publish);
				const shows = (advertised: Advertised, path: Path.Valid) => origin?.shows(path, advertised) ?? true;
				const paths = cursor.read(advertised);
				const delta = advertised && paths && affected(advertised, prefix, paths);
				const updated = advertised
					? presented(prefix, delta?.rows ?? advertised, carries, { root: origin?.root, shows })
					: new Map<Path.Valid, Advertised>();
				// A fresh pass sends a NAMESPACE for every entry, ahead of any change.
				if (!answered) {
					answered = true;
					await answer(updated.size);
				}
				if (!advertised) {
					dispose();
					break;
				}

				// Inline entries are always accepted, so there is nothing to retry.
				await this.#reconcile(ns, updated, target, delta?.suffixes);
				const next = await race([
					changed,
					this.#withdrawal.closing,
					ending,
					...(updating !== undefined ? [updating] : []),
				]);
				dispose();
				if (!next || next === true) break;
				if (typeof next === "object" && "error" in next) throw next.error;
				if (typeof next === "object" && "update" in next) {
					const update = next.update;
					updating = undefined;
					if (!update) continue;
					if (update.refused || (update.prefix !== undefined && Namespace.reserved(update.prefix, version))) {
						await refuseUpdate(request.writer, version, "subscribe_namespace", {
							condition: update.refused ?? "does_not_exist",
							reasonPhrase: "namespace update refused",
						});
						break;
					}
					if (update.prefix !== undefined && update.prefix !== prefix) {
						for (const suffix of ns.active.keys()) await target.withdraw(suffix);
						ns.active.clear();
						ns.offered.clear();
						ns.refused.clear();
						ns.reoffer.clear();
						prefix = update.prefix;
						cursor.reset();
					}
					await Message.write(request.writer, RequestOk.id, new RequestOk(), version);
					updating = readUpdate();
				}
			}

			request.close();
			await request.writer.closed;
		} catch (err: unknown) {
			const e = error(err);
			console.debug(`subscribe_namespace stream error: ${reason(e)}`);
			request.abort(e);
			if (e instanceof ProtocolViolation || this.#withdrawal.closing.peek()) throw e;
		} finally {
			reset?.();
			dispose?.();
			// Closing stopped the read, which settles it.
			await updating;
		}
	}

	/**
	 * Advertise every published broadcast with an unsolicited PUBLISH_NAMESPACE, until
	 * the publisher is closed.
	 *
	 * The peers that never send SUBSCRIBE_NAMESPACE are exactly the ones expecting a
	 * publisher to announce itself, so announcing is the default. A peer that would
	 * rather ask says so in its SETUP (MoQ Solicit) and this does nothing.
	 * {@link runSubscribeNamespace} also carries every match, so a peer that
	 * did not ask hears each namespace both ways. A NAMESPACE is discovery only, not a
	 * second route.
	 *
	 * @internal
	 */
	runPublishNamespaces(): Promise<void> {
		return this.#withdrawal.track(this.#runPublishNamespaces());
	}

	async #runPublishNamespaces() {
		if (this.#withdrawal.closing.peek()) return;
		// The origin outlives the session and its signal never ends, so this loop needs the
		// session's own ending to stop: without it a closed connection leaves the loop parked
		// on a shared origin forever, waking on someone else's publish to fail on a dead
		// transport. `runSubscribeNamespace` gets this from the stream the peer asked on; an
		// unsolicited loop has no stream of its own, so the session is what it watches.
		const closed = this.#quic.closed.then(
			() => undefined,
			() => undefined,
		);
		const peer = await race([this.#peerSetup, this.#withdrawal.closing.then(() => undefined), closed]);
		if (!peer || this.#withdrawal.closing.peek()) return;
		this.#applyPeer(peer);
		if (this.#requiresSolicitation) {
			// The peer asked to be told on request; runSubscribeNamespace answers it.
			return;
		}

		// The open PUBLISH_NAMESPACE request per advertised path.
		const requests: Requests = new Map();
		const target: Target = {
			advertise: (path, snap) => this.#advertise(path, requests, snap.route),
			update: (path, _snap, reprice) => this.#update(path, requests, reprice),
			withdraw: (path) => this.#withdraw(path, requests),
			held: (path) => requests.get(path)?.auth,
			carry: (auth) => this.#carry(auth),
		};

		const cursor = new RouteCursor();
		const resetGrant = changes(this.#grant)?.subscribe(() => cursor.reset());
		const resetAuth = this.#auth?.ended.subscribe(() => cursor.reset());
		let dispose: Dispose | undefined;
		// The jittered backoff, armed on the edge so unrelated turns don't push it out.
		let backoff: Instant | undefined;
		let timer: { at: Instant; wake: Promise<"retry">; cancel: AbortController } | undefined;
		const disarm = () => {
			timer?.cancel.abort();
			timer = undefined;
		};
		try {
			// Keyed by path.
			const ns = new Namespaces();
			// How long to stay away the next time the peer ends each advertisement while idle,
			// and the identity that wait is about.
			const lapses = new Map<Path.Valid, { snap: Advertised; wait: number }>();
			let retry = 0;

			for (;;) {
				// Subscribe BEFORE reconciling. Each advertisement below waits a round trip
				// for the peer's reply, and a publish that lands in that window notifies
				// only the listeners already registered; one created afterwards would sleep
				// through it and leave the namespace unadvertised until something unrelated
				// changed. A grant change re-diffs the same way, withdrawing what it no longer
				// covers; the loop top re-reads the table, so an ended origin still stops it there.
				// A token that ended leaves the request carrying it to be made again without.
				const change = nextChange(this.#advertised, changes(this.#grant), this.#auth?.ended, this.#lapsed);
				dispose = change.dispose;

				// The peer no longer holds a namespace whose request ended while idle. The wait
				// before offering it again doubles each time, so a peer that ends every one it
				// accepts sees them on a backoff rather than in a loop.
				const lapsed = this.#lapsed.peek();
				for (const key of lapsed) {
					const snap = ns.active.get(key);
					if (!snap || requests.has(key)) continue;
					ns.active.delete(key);
					const wait = lapses.get(key)?.wait ?? RETRY_BASE;
					lapses.set(key, { snap, wait: Math.min(wait * 2, RETRY_MAX) });
					ns.refused.set(key, now().saturatingAdd(Duration.millis(wait)));
					ns.offered.set(key, snap);
					ns.pending.add(key);
				}
				lapsed.clear();

				const advertised = this.#advertised.peek();
				if (!advertised) {
					dispose?.();
					break;
				}

				const origin = this.#publish && wireOf(this.#publish);
				const paths = cursor.read(advertised);
				// Only revisit outstanding refusals when their retry wakes. Unrelated writes
				// must neither scan them nor keep postponing their timer.
				if (paths && timer === undefined) for (const key of ns.pending) paths.add(key);
				const updated = new Map<Path.Valid, Advertised>();
				for (const covered of paths ?? advertised.keys()) {
					const candidates = advertised.get(covered);
					if (!candidates) continue;
					// Only peers that declared MoQ Hidden filter unsolicited discovery, and
					// nothing our grant does not cover reaches the peer at all.
					if ((this.#hidden && hiddenBelow(Path.empty(), covered)) || !this.#gate.allows(covered)) continue;
					// A claim above the served root may serve only paths beneath it, not the root itself.
					const at = origin && Path.tryJoin(origin.root, covered);
					const best = firstEligible(at === undefined ? candidates : claiming(candidates, at));
					if (best) updated.set(covered, best);
				}
				// Another broadcast at the path starts its backoff fresh, as a refusal does.
				for (const key of paths ?? lapses.keys()) {
					const lapse = lapses.get(key);
					if (!lapse) continue;
					const snap = updated.get(key);
					if (snap === undefined || !sameIdentity(lapse.snap, snap)) lapses.delete(key);
				}

				await this.#reconcile(ns, updated, target, paths);
				const ready = this.#ready(ns);
				if (ready === undefined) {
					retry = 0;
					backoff = undefined;
					disarm();
				} else {
					if (backoff === undefined) {
						retry = Math.min(retry ? retry * 2 : RETRY_BASE, RETRY_MAX);
						backoff = retryAt(retry);
					}
					// Nothing goes out before the earliest wait a refusal named, so the retry
					// waits for that rather than waking for nothing and overshooting it.
					const at = backoff.max(ready);
					if (!timer?.at.eq(at)) {
						disarm();
						const cancel = new AbortController();
						const wake = sleepUntil(at, { signal: cancel.signal }).then(() => "retry" as const);
						// Rejects only once disarmed, when nothing awaits it.
						wake.catch(() => {});
						timer = { at, wake, cancel };
					}
				}

				const next = await race([
					change.changed,
					this.#withdrawal.closing,
					closed,
					...(timer !== undefined ? [timer.wake] : []),
				]);
				if (next === "retry") {
					timer = undefined;
					backoff = undefined;
				}
				dispose?.();
				if (!next || next === true) break;
			}
		} catch (err: unknown) {
			// Nothing restarts this loop, so whatever got us here cost the session its
			// discovery. Not a debug-level event.
			console.warn(`publish_namespace loop failed: ${reason(error(err))}`);
			if (this.#withdrawal.closing.peek()) throw err;
		} finally {
			disarm();
			dispose?.();
			resetGrant?.();
			resetAuth?.();
			// Close out every open PUBLISH_NAMESPACE request.
			for (const path of [...requests.keys()]) {
				await this.#withdraw(path, requests);
			}
		}
	}

	/**
	 * Bring the peer's view in line with `updated` for the touched paths (all paths on reset).
	 *
	 * Nothing the peer cannot see is sent, a reprice updates the namespace in place, and
	 * a changed identity is withdrawn before it is advertised again.
	 * `ns` records what the peer holds rather than what we attempted: a declined
	 * advertisement or update stays out of it, so the next turn offers it fresh instead
	 * of believing it is already up.
	 */
	async #reconcile(
		ns: Namespaces,
		updated: Map<Path.Valid, Advertised>,
		target: Target,
		paths?: Set<Path.Valid>,
	): Promise<void> {
		if (paths) {
			for (const key of paths) ns.pending.delete(key);
		} else ns.pending.clear();
		// A namespace that is gone, or that a republish replaced, takes its refusal with
		// it: the peer refused a broadcast, not a path forever, so a different one at the
		// same path is offered again. The origin swaps the front in one mutation, so the
		// path never leaves `updated` and only the front says they differ. Rust gets this
		// by rebuilding the watched entry.
		for (const key of paths ?? ns.refused.keys()) {
			if (!ns.refused.has(key)) continue;
			const snap = updated.get(key);
			const offered = ns.offered.get(key);
			// Another publisher identity is another broadcast too.
			if (snap === undefined || offered === undefined || !sameIdentity(offered, snap)) {
				ns.refused.delete(key);
				ns.offered.delete(key);
				ns.reoffer.delete(key);
			}
		}

		const held = ns.active;
		for (const key of paths ?? held.keys()) {
			const snap = held.get(key);
			if (!snap) continue;
			const next = updated.get(key);
			if (this.#change(key, snap, next, target) !== "restart") continue;
			await target.withdraw(key);
			held.delete(key);
		}

		for (const [key, snap] of updated) {
			const prev = held.get(key);
			const diff = this.#change(key, prev, snap, target);
			if (diff === "same") continue;

			let answer: Answer;
			if (prev !== undefined && diff !== "restart") {
				answer = await target.update(key, snap, diff);
			} else {
				// A fresh offer waits for what a refusal asked for, whatever brought us back.
				if (!this.#offerable(key, ns.refused)) {
					if (this.#pending(key, ns.refused)) ns.pending.add(key);
					continue;
				}
				// Nothing says when a session replacing this one has announced it too.
				this.#announced ??= this.#work?.hold();
				answer = await target.advertise(key, snap);
			}
			// `offered` pairs with `refused`, so a held or withdrawn path leaves nothing behind.
			if (answer === "held") {
				held.set(key, snap);
				ns.refused.delete(key);
				ns.offered.delete(key);
				// Taken: the next refusal starts its wait over.
				ns.reoffer.delete(key);
			} else {
				held.delete(key);
				if (answer === "declined") {
					// The wait doubles each time, so a peer that could not take the name yet is
					// asked again soon, and one that never wants it once a REOFFER_MAX.
					const wait = ns.reoffer.get(key) ?? REOFFER_BASE;
					ns.reoffer.set(key, Math.min(wait * 2, REOFFER_MAX));
					ns.refused.set(key, now().saturatingAdd(Duration.millis(wait)));
					ns.offered.set(key, snap);
				} else if (answer !== "dropped") {
					ns.refused.set(key, answer);
					ns.offered.set(key, snap);
				}
				if (this.#pending(key, ns.refused)) ns.pending.add(key);
			}
		}
	}

	/**
	 * What it takes to move the peer from `held` to `next` at `key`: {@link change}, plus
	 * the token the request carries.
	 *
	 * moq-transport renames a request's token with REQUEST_UPDATE, but cannot name one on a
	 * request that had none, nor drop one: those withdraw the request and make it again.
	 */
	#change(
		key: Path.Valid,
		held: Advertised | undefined,
		next: Advertised | undefined,
		target: Target,
	): "same" | "restart" | Reprice {
		const diff = change(this.#advert, held, next);
		if (diff === "restart" || held === undefined || next === undefined) return diff;
		const from = target.held(key);
		const to = target.carry(next.route.auth);
		if (from === to) return diff;
		if (from === undefined || to === undefined) return "restart";
		return { ...(diff === "same" ? {} : diff), token: to };
	}

	/** `auth` when a request of this session can carry it. */
	#carry(auth: Credential | undefined): Credential | undefined {
		return this.#auth?.carried(auth) === undefined ? undefined : auth;
	}

	/**
	 * Whether a namespace may be offered to the peer right now.
	 *
	 * A refusal there is no coming back from stays one, whatever brought us back; a peer
	 * that named a minimum wait gets it, even when our own backoff comes round sooner, and
	 * so does one that asked not to be offered the namespace again (see {@link Answer}).
	 */
	#offerable(key: Path.Valid, refused: Map<Path.Valid, Refused>): boolean {
		const entry = refused.get(key);
		if (entry === undefined) return true;
		return entry !== "never" && now().ge(entry);
	}

	/**
	 * Whether the loop should keep coming back to a namespace the peer does not hold.
	 *
	 * Distinct from {@link offerable}, and the difference is what arms the retry: a
	 * namespace waiting out a minimum is not offerable yet but is still pending, and
	 * gating the timer on offerable instead would disarm it for exactly the wait it is
	 * supposed to be counting. A terminal local failure or a refusal past the clock's range
	 * ends it.
	 */
	#pending(key: Path.Valid, refused: Map<Path.Valid, Refused>): boolean {
		return refused.get(key) !== "never";
	}

	/** The earliest instant a pending namespace may be offered again, or `undefined` if none is pending. */
	#ready(ns: Namespaces): Instant | undefined {
		let ready: Instant | undefined;
		for (const key of ns.pending) {
			const refused = ns.refused.get(key);
			if (refused === "never") continue;
			const at = refused ?? now();
			ready = ready === undefined ? at : ready.min(at);
		}
		return ready;
	}

	/**
	 * What a REQUEST_ERROR's retry interval, in milliseconds, says about re-offering the
	 * namespace: 0 means the peer does not want this again, which the caller turns into a
	 * long wait, and an interval past the clock's range has no coming back.
	 */
	#refusal(err: RequestError): Answer {
		if (err.retryInterval === 0n) return "declined";
		return now().checkedAdd(Duration.millis(toNumber(err.retryInterval))) ?? "never";
	}

	/**
	 * The extension parameters an advertisement of `route` carries.
	 */
	#params(route: WireRoute): AdvertParams {
		return { cluster: clusterFor(this.#advert, route) };
	}

	/**
	 * Advertise one namespace on its own PUBLISH_NAMESPACE request. A declined request
	 * is logged and skipped: a peer that wants none of this rejects each one and stays
	 * connected.
	 */
	async #advertise(path: Path.Valid, requests: Requests, route: WireRoute): Promise<Answer> {
		const params = this.#params(route);
		const auth = this.#carry(route.auth);
		const requestId = await this.#session.nextRequestId();
		if (requestId === undefined) return "dropped";

		// Opening is inside the try because it fails like any other advertisement does:
		// a peer that returns no stream credit rejects here, and letting that escape would
		// unwind the announce loop and take discovery down for the whole session, rather than
		// leaving this one namespace unadvertised. The loop waits on each advertisement, so
		// waiting on forever for credit would also hold back the withdrawals that free it.
		let request: RequestStream | undefined;
		try {
			const deadline = new Deadline(Duration.millis(ADVERTISE_TIMEOUT_MS));
			const answer = await deadline.wait(
				(async (): Promise<Answer> => {
					const opened = await RequestStream.open(this.#session, deadline, { quic: this.#quic, stall: true });
					request = opened;
					const version = this.#session.version;
					const token = this.#auth?.carried(auth);
					const msg = new PublishNamespace({ requestId, trackNamespace: path, params, token });
					await deadline.send(opened, async () => {
						await Message.write(opened.writer, PublishNamespace.id, msg, version);
					});

					// Read response
					const response = await opened.next();
					if (response === undefined) throw new Error("advertisement ended before its response");
					if (response.type === RequestError.id) {
						const err = await RequestError.decode(response.reader, this.#session.version);
						const why = requestReason(
							err.errorCode,
							err.reasonPhrase,
							"publish_namespace",
							this.#session.version,
						);
						console.warn(`announce refused: broadcast=${path} error=${why}`);
						opened.abort(new Error(`PublishNamespace rejected: ${why}`));
						return this.#refusal(err);
					}
					if (response.type !== RequestOk.id) {
						throw new Error(`PublishNamespace rejected: typeId=0x${response.type.toString(16)}`);
					}
					// Draft-14 sends PublishNamespaceOk (requestId only, no parameters)
					await RequestOk.decode(response.reader, this.#session.version);
					return "held";
				})(),
			);

			if (answer === "held" && request) {
				const held: NamespaceRequest = { path, requestId, stream: request, auth };
				requests.set(path, held);
				held.reply = this.#readAdvertisement(held, requests);
			}
			return answer;
		} catch (err: unknown) {
			// The peer never answered the advertisement: a control timeout, not late content.
			const e = err instanceof TimeoutError ? controlTimeout(err) : error(err);
			console.warn(`announce failed: broadcast=${path} error=${reason(e)}`);
			request?.abort(e);
			return e instanceof StreamError && e.code === StreamCode.ControlTimeout ? "never" : "dropped";
		}
	}

	/**
	 * Keep reading while an advertisement is idle, so an unexpected message never waits for an
	 * update. A stream that ends while idle drops the request, and the announce loop re-offers it
	 * after a backoff.
	 */
	#readAdvertisement(request: NamespaceRequest, requests: Requests): Promise<Framed | undefined> {
		const reply = request.stream.next().then((framed) => {
			if (framed !== undefined && !request.updating)
				throw new ProtocolViolation("unexpected message on an idle advertisement");
			return framed;
		});
		// A later update consumes an answer; an end is acted on as soon as it arrives.
		void reply.then(
			(framed) => framed === undefined && this.#lapse(request, requests),
			(err: unknown) => {
				if (err instanceof ProtocolViolation) request.stream.abort(err);
				this.#lapse(request, requests);
			},
		);
		return reply;
	}

	/** Drop an idle advertisement whose stream ended, unless an update already took it over. */
	#lapse(request: NamespaceRequest, requests: Requests) {
		if (request.updating || requests.get(request.path) !== request) return;
		requests.delete(request.path);
		request.stream.abort(new StreamError(StreamCode.Cancel, { message: "advertisement ended" }));
		this.#lapsed.mutate((paths) => paths.add(request.path));
	}

	/**
	 * Update a namespace the peer holds: REQUEST_UPDATE on the request that carries it,
	 * with only the parameters that changed, then its answer.
	 *
	 * Waiting for the answer keeps one update outstanding per stream, which satisfies any
	 * MAX_REQUEST_UPDATES the peer set without reading it; a change landing meanwhile waits
	 * for the next turn. The answer decides whether the peer still holds the namespace: a
	 * REQUEST_ERROR closes the peer's side and withdraws the advertisement, so ours is
	 * finished too, and an unanswered update is dropped, since a peer that
	 * ignored it cannot be assumed to hold either price. Either way the retry re-offers it fresh.
	 *
	 * A different original publisher is an update like any other: the receiver drains what
	 * it already serves from the old one and never splices the two.
	 */
	async #update(path: Path.Valid, requests: Requests, { from, to, token: auth }: Reprice): Promise<Answer> {
		const request = requests.get(path);
		if (!request) return "dropped";

		const update: Cluster.Update = {
			hops: from && to && !sameHops(from.hops, to.hops) ? to.hops : undefined,
			cost: from && to && from.cost !== to.cost ? to.cost : undefined,
		};
		const token = auth && this.#auth?.carried(auth);
		const version = this.#session.version;
		let answer: Answer;
		try {
			const requestId = await this.#session.nextRequestId();
			if (requestId === undefined) throw new Error("no request ID for the update");

			answer = await withTimeout(
				(async (): Promise<Answer> => {
					const writer = request.stream.writer;
					request.updating = true;
					const msg = new PublishNamespaceUpdate({ requestId, update, token });
					await Message.write(writer, PublishNamespaceUpdate.id, msg, version);

					const response = await (request.reply ?? request.stream.next());
					if (response === undefined) throw new Error("advertisement ended before its update response");
					if (response.type === RequestError.id) {
						const err = await RequestError.decode(response.reader, version);
						const why = requestReason(err.errorCode, err.reasonPhrase, "publish_namespace", version);
						console.warn(`publish_namespace update refused: broadcast=${path} error=${why}`);
						return this.#refusal(err);
					}
					if (response.type !== RequestOk.id) {
						throw new Error(`unexpected answer to the update: typeId=0x${response.type.toString(16)}`);
					}
					await RequestOk.decode(response.reader, version);
					request.updating = false;
					request.reply = this.#readAdvertisement(request, requests);
					return "held";
				})(),
				ADVERTISE_TIMEOUT,
				`update timed out after ${ADVERTISE_TIMEOUT_MS}ms waiting for the peer's answer`,
			);
		} catch (err: unknown) {
			const e = err instanceof TimeoutError ? controlTimeout(err) : error(err);
			console.warn(`publish_namespace update failed: broadcast=${path} error=${reason(e)}`);
			requests.delete(path);
			request.stream.abort(e);
			return "dropped";
		}

		if (answer === "held") {
			if (auth) request.auth = auth;
			return answer;
		}
		// The peer already closed out a refused request, and its STOP_SENDING can
		// reject the wait on our FIN. That is the withdrawal finishing, not a reason to end
		// the loop.
		await this.#withdraw(path, requests).catch(() => undefined);
		return answer;
	}

	async #withdraw(path: Path.Valid, requests: Requests) {
		const request = requests.get(path);
		if (!request) return;
		requests.delete(path);
		await this.#end(request);
	}

	/**
	 * Withdraw one PUBLISH_NAMESPACE request, already out of its map, by cancelling it in both
	 * directions: a FIN is only allowed to end SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS.
	 */
	async #end(request: NamespaceRequest) {
		request.stream.abort(new StreamError(StreamCode.Cancel, { message: "withdrawn" }));
	}

	/**
	 * Answers an incoming TRACK_STATUS with what a SUBSCRIBE_OK for the track would carry,
	 * without subscribing.
	 *
	 * The track resolves as it would for a SUBSCRIBE, dynamic handlers included, and the
	 * answer waits on its info. The Largest Location is whatever the cache holds now.
	 *
	 * @internal
	 */
	runTrackStatusRequest(msg: TrackStatusRequest, stream: Stream): Promise<void> {
		// Nothing can follow a TRACK_STATUS, so a FIN only ends the requester's input; a reset or
		// STOP_SENDING withdraws it.
		const request = new RequestStream(stream, this.#session, this.#quic, { finCancels: false });
		return request.serve(this.#runTrackStatusRequest(msg, request));
	}

	async #runTrackStatusRequest(msg: TrackStatusRequest, request: RequestStream) {
		if (Namespace.reserved(msg.trackNamespace, this.#session.version)) {
			await refuseReserved(request);
			return;
		}
		const version = this.#session.version;
		const name = msg.trackNamespace;
		const denied: Refusal = { condition: "unauthorized", reasonPhrase: "not granted" };

		// Answer only for what our grant lets us publish. Checked before the track resolves,
		// so a denied request never reaches the origin.
		if (!this.#gate.allows(name)) {
			await request.refuse("track_status", denied);
			return;
		}

		// Holds the track wanted until the answer is out. The requester leaving is owed
		// nothing, and lets go of the broadcast and track lookups.
		const hold = new AbortController();
		const cancel = new StreamError(StreamCode.Cancel, { message: "cancel" });
		void request.ended.then(() => hold.abort(cancel));
		// Nothing may follow the request.
		void request.next().then(
			(framed) => framed && request.abort(new ProtocolViolation("unexpected request stream message")),
			// The request ended, which the hold already heard.
			() => undefined,
		);

		// A grant that narrows abandons the lookup, and resets an answer the transport has
		// not taken yet rather than delivering it.
		let answering = false;
		const watch = this.#gate.watch(name, () => {
			hold.abort();
			if (answering) request.abort(unauthorized(name));
		});

		try {
			let answer: TrackStatusOk;
			try {
				const broadcast = await this.#resolve(name, hold.signal);
				let info: Info;
				let largest: MessageLocation | undefined;
				const found = await wireOf(broadcast).resolveTrackInfo(msg.trackName, hold.signal);
				if (found !== undefined) {
					info = found;
					largest = wireOf(broadcast).largest(msg.trackName, info.timescale ?? undefined);
				} else {
					// A name with no stream track at a source that keeps the kinds apart is answered
					// from its datagram track, as a SUBSCRIBE is served; the stream track's refusal
					// stands when that fails too.
					const missing = new NotFound(`track ${msg.trackName}`);
					// Without datagrams on this session, a SUBSCRIBE could not be served from it either.
					if (!wireOf(broadcast).distinguishesKinds || DatagramStream.maxDatagramSize(this.#quic) === 0)
						throw missing;
					let asked: datagram.Consumer | undefined;
					try {
						asked = broadcast.datagrams(msg.trackName);
						info = datagramTrackInfo(await untilAborted(asked.info(), hold.signal));
					} catch {
						throw missing;
					} finally {
						asked?.close();
					}
				}
				answer = new TrackStatusOk({
					largest,
					properties: trackProperties(info, msg.propertiesWanted),
				});
			} catch (err: unknown) {
				if (hold.signal.reason === cancel) {
					request.abort(cancel);
					return;
				}
				const refusal = !this.#gate.allows(name) ? denied : this.#failed(err);
				await request.refuse("track_status", refusal);
				return;
			}

			answering = true;
			await Message.write(request.writer, TrackStatusOk.id, answer, version);
			// The answer is all this stream carries.
			request.close();
			await request.writer.closed.catch(() => undefined);
		} finally {
			watch.dispose();
			hold.abort();
		}
	}

	/** End a subscription whose update failed. */
	async #publishFailed(request: RequestStream, streams: StreamCount) {
		await Message.write(
			request.writer,
			PublishDone.id,
			new PublishDone({
				statusCode: PublishDoneStatus.UPDATE_FAILED,
				streamCount: BigInt(streams.opened),
				reasonPhrase: "update failed",
			}),
			this.#session.version,
		);
	}

	#applyPublished(msg: Subscribe, { params, fill }: SubscriptionUpdate) {
		msg.subscriberPriority = params.subscriberPriority ?? msg.subscriberPriority;
		msg.groupOrder =
			params.groupOrder === undefined
				? msg.groupOrder
				: params.groupOrder === GroupOrder.Ascending
					? "ascending"
					: "descending";
		msg.filter = params.subscriptionFilter ?? msg.filter;
		msg.fill = fill;
	}

	/**
	 * What a request that failed to resolve is refused with. A missing publisher a rendezvous
	 * waited for is a timeout, which, like Rust's `rendezvous_error`, invites no retry.
	 */
	#failed(err: unknown, wait = false, resolved = false): Refusal {
		const e = error(err);
		const reasonPhrase = reason(e);
		const missing =
			e instanceof StreamError &&
			(e.code === StreamCode.Unroutable || (e.code === StreamCode.NotFound && !resolved));
		if (wait && missing) return { condition: "timeout", reasonPhrase };
		return { condition: refusedAs(e), reasonPhrase, retryable: routeFailed(e) };
	}

	/**
	 * Resolve the broadcast a request names for serving: a local publish, or else the
	 * origin's routes and dynamic handlers. Rejects with the abort once `signal` aborts.
	 */
	async #resolve(name: Path.Valid, signal: AbortSignal): Promise<broadcast.Consumer> {
		const origin = this.#publish && wireOf(this.#publish);
		if (!origin) throw new StreamError(StreamCode.Unroutable, { message: "unroutable" });
		return origin.local(name) ?? (await origin.demand(name, undefined, signal));
	}
}

/** A `{group, object}` position, in the Location Filter's own units. */
interface Location {
	/** The group's sequence number. */
	group: bigint;
	/** The object's id within that group. */
	object: bigint;
}

/** Where a range ends, inclusive. An absent `object` includes the whole end group. */
interface EndLocation {
	/** The last group to serve. */
	group: bigint;
	/** The last object within it, or the whole group when absent. */
	object?: bigint;
}

/**
 * The live edge a SUBSCRIBE resolves against, snapshotted once so the subscription floor,
 * the fill cap, and the advertised LARGEST_OBJECT all agree on where it is.
 */
interface LiveEdge {
	/** The newest group key, absent before any group exists. */
	latest?: bigint;

	/**
	 * The precise Largest Object. Absent when the track has no readable frame, in which case
	 * nothing is advertised and no fill is servable.
	 */
	largest?: Location;

	/**
	 * One past the Largest Object, which is where a Next Object subscription begins. With no
	 * readable object anywhere this falls back to the newest group's start, which excludes
	 * nothing the cache can still name.
	 */
	next?: Location;
}

/** The Locations a SUBSCRIBE's Location Filter selects, resolved against the live edge. */
interface ServeRange {
	/** The first Location to serve, or the start of the latest group when absent. */
	start?: Location;

	/**
	 * Where the range ends, inclusive, or open ended when absent. The subscription stays open
	 * once the range is exhausted; draft-22 has no notion of a filter ending one.
	 */
	end?: EndLocation;
}

// Only frame ordinals and stream ranks are numbers. Timed Object IDs and
// their exclusive filter bounds can exceed the safe integer range.
function frameBound(object: bigint): number {
	return object > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(object);
}

/** Write a fetch stream's objects in order, inheriting the prior object's priority. */
class FetchWriter {
	readonly stream: Writer;
	readonly #version: IetfVersion;
	/** The track's Publisher Priority on the wire, which an object with none before it to inherit from states. */
	readonly #priority: number;
	/** The entry the next one's IDs count from: an object, or an End of Range naming a whole group. */
	#prior?: { group: bigint; object?: bigint };
	sparse = false;

	constructor({ stream, version, priority }: { stream: Writer; version: IetfVersion; priority: number }) {
		this.stream = stream;
		this.#version = version;
		this.#priority = priority;
	}

	/** Write `read` of group `key`, which is the prior object's group or a later one. */
	async object(
		key: bigint,
		read: ReadGroupFrame | undefined,
		stop: AbortSignal,
		object: bigint,
		tie?: bigint,
		groupGap?: bigint,
	): Promise<void> {
		const chunks = read?.chunks;
		const obj = new FetchFrame({
			groupFin: !read,
			groupGap,
			payload: chunks ? undefined : read?.frame.payload,
			streamed: chunks?.size || undefined,
			priority: this.#priority,
			tie,
		});
		const position = {
			group: key,
			object,
			// An End of Range leaves no object to inherit from.
			first: this.#prior?.object === undefined,
			previousGroup: this.#prior?.group === key ? undefined : this.#prior?.group,
			previousObject: this.#prior?.group === key ? this.#prior.object : undefined,
		};
		await untilAborted(obj.encode(this.stream, position, this.#version), stop);
		// Even an empty payload: the object exists only once committed, and may still be aborted.
		if (chunks)
			await untilAborted(
				sendPayload(chunks, (chunk) => this.stream.write(chunk), this.stream.closed),
				stop,
			);
		this.#prior = { group: key, object };
	}

	/** A marker after a silent group would skip that group too. */
	wrote(key: bigint): boolean {
		return this.#prior?.group === key && this.#prior.object !== undefined;
	}

	/** Leave out the range after the prior entry through the given inclusive Location. */
	async missing(group: bigint, reason: EndOfRange, stop: AbortSignal, object = WHOLE_GROUP): Promise<void> {
		// Draft-23 spells it against the prior entry (section 11.4.2.1).
		const base = isDraft23(this.#version) ? (this.#prior?.group ?? 0n) : 0n;
		const range = new FetchEndOfRange({ reason, group: group - base, object });
		await untilAborted(range.encode(this.stream, this.#version), stop);
		this.sparse ||= reason === EndOfRange.NonExistent;
		this.#prior = { group };
	}

	/** End group `key`, and with `track` the track, if the group wrote an object. */
	async end(key: bigint, track: boolean, signal: AbortSignal) {
		if (this.wrote(key) && isDraft23(this.#version)) await untilAborted(encodeFetchEnd(this.stream, track), signal);
	}
}

/**
 * Wait for `closed`, the finished `stream` settling, until `given` aborts. A stale group gives
 * up only a stream still holding unacknowledged bytes: a bare FIN holds none, and resetting it
 * can turn clean EOF into loss, so it keeps waiting unless `cancelled` aborts. Mirrors the
 * Rust `RunFill`.
 */
async function untilFin(stream: Writer, closed: Promise<unknown>, given: AbortSignal, cancelled: AbortSignal) {
	try {
		await untilAborted(closed, given);
	} catch (err: unknown) {
		if (!given.aborted || cancelled.aborted || !(await stream.acknowledged())) throw err;
		await untilAborted(closed, cancelled);
	}
}

/**
 * `signal`, also aborted with why `group` was given up: its copy failed with no route to continue
 * it, it was evicted, or it expired. A write parked on flow control never reads the group, so
 * without this a FETCH would hold its reader until the request ends. Release once nothing is
 * left to write.
 */
function untilGivenUp(group: group.Consumer, signal: AbortSignal): { signal: AbortSignal; release(): void } {
	const givenUp = new GivenUp(group);
	const failed = new AbortController();
	const released = Promise.withResolvers<void>();
	void givenUp
		.write(() => released.promise)
		.then((reason) => {
			if (reason) failed.abort(reason);
		});
	return {
		signal: AbortSignal.any([signal, failed.signal]),
		release: () => {
			givenUp.close();
			released.resolve();
		},
	};
}

/**
 * The Track Properties a SUBSCRIBE_OK, TRACK_STATUS, or FETCH_OK answers with.
 *
 * @internal Exported for tests.
 */
export function trackProperties(info: Info, wanted: boolean): Properties.Properties {
	// INCLUDE_PROPERTIES=0. The block stays present but empty.
	if (!wanted) return {};
	// ID_TIMESCALE declares the units of the track's Group IDs, which are its groups' starts.
	return {
		// An untimed track declares none, so it stays untimed downstream.
		timescale: info.timescale ?? undefined,
		priority: toWire(info.priority),
		// The publisher's default, newest first.
		groupOrder: Properties.DESCENDING,
		// No MAX_CACHE_DURATION: our max age expires only superseded groups, while that
		// property expires every object, the newest included, after the given time.
	};
}

/**
 * Read within a fixed filter, ending at its cap once the track itself finishes. `keepJoined` runs
 * before each read, so none is judged as past a join still at the latest group alone.
 */
async function servingGroup(track: TrackSubscriber, keepJoined: () => void): Promise<group.Consumer | undefined> {
	for (;;) {
		keepJoined();
		const recv = hooks.tryRecvGroup(track, false);
		if (recv.kind === "group") return recv.group;
		if (recv.kind === "error") throw recv.error;
		// A boundary only follows the source's real end. Its cached excluded groups
		// cannot delay PUBLISH_DONE; while the source is live the cursor reports idle.
		if (recv.kind === "done" || recv.kind === "boundary") return undefined;
		if (recv.kind === "drop") continue;
		await new Promise<void>((resolve) => {
			const dispose = hooks.groupChanged(track, () => {
				dispose();
				resolve();
			});
		});
	}
}

/**
 * How a SUBSCRIBE without an absolute start joins the live feed: at the latest group while no group
 * places it, then at the group it joined at.
 *
 * It asks for the latest group: a range reaching back would have a relay's route replay everything
 * it retains, and SUBSCRIBE_OK then name the oldest group replayed so far as Largest. Once the track
 * places it, it asks for every group from there on: moq-transport's SUBSCRIBE carries no max age, so
 * none expires short of the publisher's. Mirrors the Rust `LiveJoin`.
 */
type LiveJoin = "latest" | bigint;

/** What to ask for `join` alone. */
function joinRequest(join: LiveJoin): Pick<Subscription, "ranges"> {
	return { ranges: [{ start: join === "latest" ? liveStart(0) : join }] };
}

// `subscription` with every range at `policy`: moq-transport carries one priority and group order
// for a whole subscription.
function atPolicy(subscription: Subscription, policy: Policy): Subscription {
	return { ...subscription, ranges: (subscription.ranges ?? []).map((range) => withPolicy(range, policy)) };
}

/**
 * What to ask for a {@link ServeRange} resolved from `filter` against `edge`, and the live join
 * among it, if any. A filter other than an absolute one starting at the latest group or past it
 * stays a {@link LiveJoin}, where `joined` already is, which the serve's cursor trims to the range:
 * a time start there would also have the route replay what it retains. On a track with no group yet
 * it asks from the oldest group, since nothing is retained, and a live join would start at whichever
 * group lands first. Mirrors the Rust `ServeRange::request`.
 */
function serveRequest(
	range: ServeRange,
	filter?: Filter.Filter,
	edge?: LiveEdge,
	joined: LiveJoin = "latest",
): { request: Pick<Subscription, "ranges">; join?: LiveJoin } {
	const latest = edge?.latest;
	const live =
		filter !== undefined &&
		filter.kind !== "absolute" &&
		range.end === undefined &&
		latest !== undefined &&
		(range.start === undefined || range.start.group >= latest);
	if (live) return { request: joinRequest(joined), join: joined };
	// From time zero rather than with no start: replacing a live join's range with an equal one
	// would leave it where it already resolved.
	const out: Range = { start: range.start?.group ?? 0n };
	if (range.end) out.end = range.end.group;
	return { request: { ranges: [out] } };
}

function rangeGroups(range: ServeRange): Groups {
	return {
		start: range.start ? { included: range.start.group } : undefined,
		end: range.end ? { included: range.end.group } : undefined,
	};
}

/** The slice of one group a subscription's {@link ServeRange} selects. */
interface GroupSlice {
	/** Objects dropped from the front; also the first written object's absolute id. */
	skip: bigint;

	/** One past the last object to write, when the filter ends inside this group. */
	until?: bigint;
}

/** The stream serving a subscription's highest group, as it was opened. */
interface LiveGroup {
	key: bigint;
	slice: GroupSlice;
	/** Set once a narrowing gave the stream up before its FIN. */
	retired: boolean;
}

/** What a draft-22 fill request resolves to. */
type FillServe =
	/** The range is empty, so no fetch stream is opened at all. */
	| { kind: "empty" }
	| {
			kind: "group";
			start: Location;
			end: EndLocation;
	  }
	/** Range Filters require object properties this publisher cannot select. */
	| { kind: "unsupported" };

/**
 * Assigns moq-timestamp Object IDs to a group's frames as one stream reads them in order from frame
 * 0 (draft-lcurley-moq-timestamp): each is its timestamp's offset from the group start, or one past
 * the previous ID when a run of tied timestamps pushed that ID higher. Mirrors the Rust `TimedIds`.
 */
class TimedIds {
	readonly #start: bigint;
	readonly #timescale: Timescale;
	#prior?: bigint;
	// The frame `next` reads, which follows the last.
	#index = 0;

	constructor(start: bigint, timescale: Timescale, index = 0, prior?: bigint) {
		this.#index = index;
		this.#prior = prior;
		this.#start = start;
		this.#timescale = timescale;
	}

	/** The lowest ID the next frame can take. */
	nextMin(): bigint {
		return this.#prior === undefined ? 0n : this.#prior + 1n;
	}

	/**
	 * The ID of `read`, the next frame, and its `TIMESTAMP_TIE` when non-zero. A copy that no longer
	 * holds the frames before it cannot prove its ID, so the read fails.
	 */
	next(read: ReadGroupFrame): { id: bigint; tie?: bigint } {
		if (read.index !== this.#index)
			throw new StreamError(StreamCode.Internal, {
				message: "the group's head is gone, so its Object IDs are unknown",
			});
		const dts = BigInt(floorAt(read.frame.timestamp, this.#timescale));
		this.#index++;
		return this.#assign(dts);
	}

	/** GROUP_FIN takes the next timestamp ID without advancing the frame ordinal. */
	finish(end: bigint): { id: bigint; tie?: bigint } {
		return this.#assign(end);
	}

	#assign(dts: bigint): { id: bigint; tie?: bigint } {
		const { id, tie } = timestampObjectId(this.#start, this.#prior, dts);
		this.#prior = id;
		return { id, tie: tie > 0n ? tie : undefined };
	}
}

function reportedEdge(track: TrackSubscriber, timescale: Timescale | undefined): LiveEdge {
	const cached = liveEdge(track, timescale);
	const reported = hooks.peekLargest(track).reported;
	if (!reported) return cached;
	// The upstream can name an object before its joining FETCH arrives. Relay that exact
	// location so the next hop can ask for the history below it.
	const { groupId: group, objectId: object } = reported;
	const held = cached.largest;
	if (held && (held.group > group || (held.group === group && held.object >= object))) return cached;
	return {
		latest: max(cached.latest ?? group, group),
		largest: { group, object },
		next: { group, object: object + 1n },
	};
}

/** Snapshot the live edge held in the cache, in timestamp Object IDs on a timed track. */
function liveEdge(track: TrackSubscriber, timescale: Timescale | undefined): LiveEdge {
	const latest = hooks.latestKey(track);
	const largest = hooks.objectLargest(track);
	// A finished group with no frames has just one wire object, GROUP_FIN.
	if (timescale && latest !== undefined && (!largest || largest.group < latest)) {
		const end = hooks.wholeEnd(track, latest);
		if (end !== undefined) {
			const object = end - latest;
			return { latest, largest: { group: latest, object }, next: { group: latest, object: object + 1n } };
		}
	}
	if (!largest) return latest === undefined ? {} : { latest, next: { group: latest, object: 0n } };

	const group = largest.group;
	const object = timescale ? timedObject(track, largest, timescale) : BigInt(largest.frame);
	return {
		latest,
		largest: { group, object },
		next: { group, object: object + 1n },
	};
}

/**
 * The moq-timestamp Object ID of frame `at`, from the group cached for it. A copy that cannot prove
 * it answers the frame's ordinal, which the ID is never below: a Next Object subscription then
 * starts at or before the true edge rather than past objects still to come.
 */
function timedObject(track: TrackSubscriber, at: TrackPosition, timescale: Timescale): bigint {
	return hooks.cachedTimedId(track, at.group, at.frame, timescale) ?? BigInt(at.frame);
}

/**
 * Whether `filter` counts groups back past the current one, which we refuse with
 * NOT_SUPPORTED: keys are group starts, so no arithmetic on one counts groups, and a moq-lite
 * range has no such start to serve it with.
 */
function countsBack(filter: Filter.Filter): boolean {
	return filter.kind === "relative" && filter.groups > 1n;
}

/** The Locations a single Location Filter selects, resolved against the live edge. */
function filterRange(filter: Filter.Filter, edge: LiveEdge): ServeRange {
	switch (filter.kind) {
		// No restriction. moq-lite starts at the beginning of the latest group, which is the
		// join point it is built around; a subscription passes objects as they are published,
		// so an absent filter is not a request to replay history. A subscriber that wants the
		// track from its start fetches the groups before the live one.
		case "unfiltered":
			return {};
		// A joining FETCH (draft 18) or fill (later drafts) carries the preceding head.
		case "nextObject":
			return { start: edge.next };
		// `{Largest.Group + 1 - groups, 0}`: 0 is the next group and 1 is the current one, a
		// live join; anything further back is refused before this (see `countsBack`).
		// Counted from `Largest.Group`, which sits below the newest group while that group has
		// no objects yet; only with no largest at all does the newest group stand in for it.
		case "relative": {
			const base = edge.largest?.group ?? edge.latest;
			if (base === undefined) return {};
			return { start: { group: saturatingSub(base + 1n, filter.groups), object: 0n } };
		}
		case "absolute":
			return {
				start: { group: filter.startGroup, object: filter.startObject },
				end: filter.endGroup === undefined ? undefined : { group: filter.endGroup, object: filter.endObject },
			};
	}
}

/**
 * Trim a group to the filter's object bounds, so nothing outside the requested range is
 * sent. Interior groups are served whole.
 */
function groupSlice(range: ServeRange, key: bigint): GroupSlice {
	return {
		skip: range.start?.group === key ? range.start.object : 0n,
		until: range.end?.group === key && range.end.object !== undefined ? range.end.object + 1n : undefined,
	};
}

/** Whether `range` drops objects a stream serving `slice` of group `key` would send. */
function excludes(range: ServeRange, key: bigint, slice: GroupSlice): boolean {
	const ours = groupSlice(range, key);
	return (
		(range.start !== undefined && key < range.start.group) ||
		(range.end !== undefined && key > range.end.group) ||
		ours.skip > slice.skip ||
		(ours.until !== undefined && (slice.until === undefined || ours.until < slice.until))
	);
}

/** A fill covering the whole requested prefix owns it; the live cursor starts after its snapshot. */
function afterFill(range: ServeRange, fill: FillServe | undefined, edge: LiveEdge): ServeRange {
	if (fill?.kind !== "group" || !edge.largest || !edge.next) return range;
	const start = range.start ?? { group: edge.latest ?? 0n, object: 0n };
	if (start.group > edge.next.group || (start.group === edge.next.group && start.object >= edge.next.object))
		return range;
	const coversStart =
		fill.start.group < start.group || (fill.start.group === start.group && fill.start.object <= start.object);
	const coversEnd =
		fill.end.group === edge.largest.group &&
		(fill.end.object === undefined || fill.end.object >= edge.largest.object);
	return coversStart && coversEnd ? { ...range, start: edge.next } : range;
}

/**
 * Resolve a fill request using the Fetch rules: relative to Largest Object and never
 * extending beyond it. An omitted Location Filter inherits the subscription's.
 */
function fillRange(fill: Filter.Fill, subscription: Filter.Filter, largest: Location | undefined): FillServe {
	// A Range Filter narrows which objects pass, which we do not implement; serving the
	// unfiltered range instead would deliver objects the peer excluded, so refuse it.
	if (fill.rangeFilters) return { kind: "unsupported" };
	const filter = fill.filter ?? subscription;

	// Nothing published (or no precise edge to cap at) means no fill is servable; an empty
	// range opens no stream.
	if (!largest) return { kind: "empty" };

	let start: Location;
	switch (filter.kind) {
		// A Fetch without a filter is the whole track up to Largest Object.
		case "unfiltered":
			start = { group: 0n, object: 0n };
			break;
		// One past the edge, which for a Fetch is always empty.
		case "nextObject":
			return { kind: "empty" };
		case "relative":
			start = { group: saturatingSub(largest.group + 1n, filter.groups), object: 0n };
			break;
		case "absolute":
			start = { group: filter.startGroup, object: filter.startObject };
			break;
	}

	// Cap the requested end at Largest Object.
	let end: EndLocation = { group: largest.group, object: largest.object };
	if (filter.kind === "absolute" && filter.endGroup !== undefined) {
		const below =
			filter.endGroup < largest.group ||
			(filter.endGroup === largest.group && filter.endObject !== undefined && filter.endObject < largest.object);
		if (below) end = { group: filter.endGroup, object: filter.endObject };
	}

	if (
		start.group > end.group ||
		(start.group === end.group && end.object !== undefined && end.object < start.object)
	) {
		return { kind: "empty" };
	}
	if (start.group !== largest.group || end.group !== largest.group) return { kind: "unsupported" };

	return {
		kind: "group",
		start,
		end,
	};
}

type SubscriptionUpdate = {
	params: Parameters;
	requestId: bigint;
	fill: Filter.Fill | undefined;
};

class UpdateFailed extends Error {
	constructor() {
		super("subscription update failed");
	}
}
