/**
 * Package-private capabilities used by the protocol implementations.
 *
 * Public handles register their wire view when they are constructed. Keeping the view in a
 * WeakMap means applications cannot call transport-facing operations on the handles they own,
 * while the protocol layers still share one implementation.
 *
 * @module
 */
import type { Dispose, GetPromise, Getter } from "@moq/signals";
import type { Audience } from "./bandwidth.ts";
import type * as broadcast from "./broadcast.ts";
import type * as datagram from "./datagram.ts";
import type { Consumer as GroupConsumer } from "./group.ts";
import type { WireRoute } from "./hop.ts";
import type * as Identity from "./identity.ts";
import type { MessageLocation } from "./ietf/parameters.ts";
import type { KeptRead } from "./internal.ts";
import type { Lister, Tracks } from "./listing.ts";
import type * as origin from "./origin.ts";
import type * as Path from "./path.ts";
import type { Timescale } from "./time.ts";
import type * as track from "./track.ts";
import { checkName } from "./util/utf8.ts";

/** A routed recovery can skip a prefix already read from a known plain track. */
export interface FetchOptions extends track.FetchGroupOptions {
	frameStart?: number;
	/**
	 * The last frame (inclusive) the caller serves, for a lite-05/06 FETCH that names one, unlike
	 * the exclusive `frameLimit`: the group is served whole, and the caller stops there.
	 */
	frameEnd?: number;
	/** Serve only a cached group, asking no fill. */
	cached?: boolean;
	/** Keep judging the group's Max Age through transport acknowledgement, until this aborts. */
	drain?: AbortSignal;
	/** Continue a delivery already held by this reader despite an untyped drop. */
	recovering?: boolean;
}

/** What a publisher can prove about a FETCH without starting a live subscription. */
export interface FetchState {
	isLive: boolean;
	finalKey?: bigint;
	latestKey?: bigint;
	/** Largest actual object in wire units, only when the copy proves its ID. */
	largest?: { group: bigint; object: bigint };
	/** A feed may report a group before its objects arrive. */
	reported?: track.Position;
	skippedBelow(key: bigint): bigint;
	/** Whether a handler is open to fill the groups the copy lacks. */
	sourced: boolean;
	/** The cached keys in `[start, end)`, in order. */
	keys(start: bigint, end: bigint): bigint[];
	group(key: bigint): import("./group.ts").Producer | undefined;
}

/** The protocol-facing operations behind a broadcast handle. */
export interface Broadcast {
	/** Whether datagram metadata comes from an application rather than a peer's kindless SUBSCRIBE. */
	localDatagrams: boolean;
	/**
	 * Whether the source keeps a name's stream track and datagram track apart: a local one, or a
	 * moq-lite 07 peer's. The others carry both kinds of a name on one subscription.
	 */
	distinguishesKinds: boolean;
	/** Whether the source already publishes a stream track named `name`, before anything is requested of it. */
	publishesTrack(name: string): boolean;
	datagrams(name: string): datagram.Consumer;
	/** An existing observer follows even a front that has no track yet. */
	liveDatagrams(name: string, follow?: boolean): datagram.Consumer | undefined;
	/**
	 * Bumped as a track for `liveDatagrams` is added. Never on an origin's front, whose own
	 * consumers wait for its sources.
	 */
	readonly datagramsAdded: Getter<number>;
	/** Create a datagram track, listed unless `listed` is false, as a session's track riding a stream track's subscription. */
	createDatagrams(name: string, info: Partial<datagram.Info>, listed?: boolean): datagram.Producer | undefined;
	requestedDatagrams(): Promise<datagram.Request | undefined>;
	/** Subscribe `name`, counted in `audience` (a session's connection) while it lasts. */
	subscribe(name: string, options?: track.Subscription, audience?: Audience): track.Subscriber;
	/**
	 * The track's properties, or `undefined` when its source has no track of the name; `hold` keeps
	 * the track wanted until it aborts, the way a held TRACK stream does, and aborting it before the
	 * answer abandons the lookup. For a pending read, hold a copy that can serve it.
	 */
	resolveTrackInfo(name: string, hold?: AbortSignal, read?: KeptRead): Promise<track.Info | undefined>;
	/** The largest cached wire object, including a timed group's end when known. */
	largest(name: string, timescale?: Timescale): MessageLocation | undefined;
	/**
	 * The copy of track `name` the source holds now, read without subscribing or requesting it:
	 * what a standby compares its reports with. Undefined while nothing serves it, and absent where
	 * no single copy stands behind the name.
	 */
	cached?(name: string): track.Producer | undefined;
	/** Fetch one group; absent when the session's version cannot fetch, so callers never ask. */
	fetchGroup?(name: string, key: bigint, options?: FetchOptions): Promise<GroupConsumer>;
	requested(): Promise<track.Request | undefined>;
	// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
	/** List the broadcast's tracks for `owner`, ending its older listing of this broadcast with CANCELLED. */
	tracks(owner?: object): Tracks;
	/** Answer the broadcast's listings, as a session does with its peer's; throws while another answers. */
	lister(): Lister;
	/**
	 * The operations a metadata reader resolves names through, each name's metadata copy, where the
	 * handle keeps those apart from the payload copies; undefined elsewhere. See {@link metaWireOf}.
	 */
	meta?(): Broadcast | undefined;
}

/** Receives one change to the watched prefixes: `prefix` is now (or no longer) wanted. */
export type InterestListener = (prefix: Path.Valid, wanted: boolean) => void;

/** An origin's open request for a path, as a serving session sees it. */
export interface RequestSlot {
	/** The blind answer a session already gave it, if any. */
	readonly answer?: broadcast.Consumer;
}

/** The protocol-facing operations behind an origin producer. */
export interface OriginProducer {
	/**
	 * Hear the root-relative prefixes readers of this origin are watching, narrowed to its
	 * scope: each one currently wanted first, then every change. A prefix may be reported
	 * wanted more than once, by overlapping watches, and is released as many times. Sessions
	 * ask their peer for announcements under exactly these. Returns the unsubscribe.
	 */
	interests(listener: InterestListener): Dispose;
	/** Whether an advertised prefix is nameable here and overlaps the handle's allowed paths. */
	accepts(prefix: Path.Valid): boolean;
	/** Land a route a peer announced, taken as given and never forwarded back to a peer. */
	receive(prefix: Path.Valid, route?: Partial<WireRoute>): origin.Claim;
	attach(discovery: boolean): Dispose;
	/**
	 * Hold the origin's announcement streams overlapping `prefix` unsynced until
	 * the returned dispose: a session holds one while its peer's initial set is in flight.
	 */
	snapshot(prefix: Path.Valid, kind?: "session" | "offline"): Dispose;
	readonly requests: Getter<ReadonlyMap<Path.Valid, RequestSlot>>;
	changed(): GetPromise<unknown>;
	/** Whether sessions should answer the request with a blind subscription right now. */
	blind(slot: RequestSlot): boolean;
	answer(path: Path.Valid, front: broadcast.Consumer): Dispose | undefined;
	routes(path: Path.Valid): boolean;
	/** The rank of the link a session given this handle lands its routes through. */
	readonly priority: number;
}

/** The protocol-facing operations behind an origin route or claim. */
export interface Route {
	/** The metadata the route is advertised with, or undefined while hidden. */
	readonly info: WireRoute | undefined;
	/**
	 * Advertise the route with `info` as given, as a session's update does: a named identity
	 * replaces the route's, which restarts its readers; otherwise it keeps the route's own.
	 * Announces a hidden route.
	 */
	update(info: Partial<WireRoute>): void;
	/**
	 * Close the route as its announcer withdrawing it, so readers see it end. Closing the handle
	 * of a route a session received instead means the session lost it, and readers see it go
	 * offline.
	 */
	end(): void;
}

/** The protocol-facing operations behind an origin consumer. */
export interface OriginConsumer {
	routes(path: Path.Valid): boolean;
	readonly advertised: Getter<Advertisements | undefined>;
	/** The announced local broadcast at `path`, when it is the route peers are offered there.
	 * A request naming an `identity` only matches a route serving it. */
	local(path: Path.Valid, identity?: Identity.Valid): broadcast.Consumer | undefined;
	/** Resolve `path` for serving. Throws `NotFound` when the claim a peer asked is a broadcast above
	 * `path` with nothing serving `path`, or `Unroutable` when no route covers it for `identity`. */
	demand(path: Path.Valid, identity?: Identity.Valid, signal?: AbortSignal): Promise<broadcast.Consumer>;
	/** Whether the handle's scope admits everything beneath the root-relative `prefix`. */
	covers(prefix: Path.Valid): boolean;
	/**
	 * Whether the handle's scope admits anything at or beneath the root-relative `prefix`: a claim
	 * covering it from above is shown to a peer there only then. Given that `advertised` claim,
	 * also whether it serves a path there the scope may ask for, when limited to exact paths.
	 */
	shows(prefix: Path.Valid, advertised?: Advertised): boolean;
	/** The root-relative prefixes the handle's scope admits; unset for every path. */
	readonly allowed?: Path.Prefixes;
	/** The absolute path the handle's root-relative paths hang from. */
	readonly root: Path.Valid;
}

/** The absolute paths an advertisement from a handle limited to exact paths serves. */
export interface Exactly {
	/** Whether the absolute `path` is one of them. */
	admits(path: Path.Valid): boolean;
	/** Whether one of them lies at or beneath the absolute `prefix`. */
	reaches(prefix: Path.Valid): boolean;
	/** Whether one of them at or beneath the absolute `prefix` passes `test`. */
	some(prefix: Path.Valid, test: (path: Path.Valid) => boolean): boolean;
}

/** One originated advertisement exposed to the publishing wire. */
export interface Advertised {
	readonly ref: object;
	readonly route: WireRoute;
	/** The absolute prefix a claim raised to its handle's root is filed at; unset when filed at its row. */
	readonly filed?: Path.Valid;
	/** Whether it is a broadcast published here, which serves only the path it is filed at. */
	readonly exact?: boolean;
	/** The only paths it serves, when its handle is limited to exact paths; unset for all it covers. */
	readonly only?: Exactly;
	/** The absolute path it is filed at, when it serves only that one; see `Filing.alone` in ranking.ts. */
	readonly alone?: Path.Valid;
	/** Its place, newest first, among the claims filed with it; unset when that is its place in its row. */
	readonly order?: number;
}

/** What names a stream: an advertisement, and the identity its route serves. */
export interface Served {
	readonly ref: object;
	readonly route: Pick<WireRoute, "identity" | "epoch">;
}

/**
 * Whether two advertisements serve one stream: the same route identity, or, for a route not
 * yet named one, the same advertisement.
 */
export function sameIdentity(a: Served, b: Served): boolean {
	if (a.route.identity !== undefined || b.route.identity !== undefined) return a.route.identity === b.route.identity;
	return a.ref === b.ref;
}

/**
 * Every originated advertisement per prefix, most preferred first. A reader ranks only what its
 * scope admits, so a cheaper route it cannot use never hides one it can, and ranks the claims
 * covering its root as one tier wherever each is filed.
 */
export type Advertisements = ReadonlyMap<Path.Valid, readonly Advertised[]>;

/** The protocol-facing operations behind an established session. */
export interface Established {
	/**
	 * Consume `path` from the session: the route it ranks best, or with `identity`, the best
	 * route of that identity alone, as a request pinned to it resolves.
	 */
	consume(path: Path.Valid, identity?: Identity.Valid): broadcast.Consumer;
	/**
	 * Whether the peer refuses an announce request overlapping one it still holds, so
	 * discovery never holds two where one covers the other.
	 */
	readonly exclusive: boolean;
	/**
	 * Tell the peer this side is moving, with a GOAWAY naming no URI where the version carries
	 * one, and stop taking new tokens, so the auth handle backs a replacement while this session
	 * keeps serving.
	 */
	leave(): void;
	/**
	 * Call `fn` once the peer is leaving its Announce Stream, so its routes end before the
	 * session's close does: `finished` when it finished the stream while the session stays up,
	 * otherwise it reset or stopped it, as a server closing the session does first. Called
	 * synchronously before those routes end, or at once if it already left.
	 */
	onPeerLeaving(fn: (finished: boolean) => void): Dispose;
	/**
	 * What closing the session would cut short: the subscriptions and fetches it carries, in either
	 * direction, and this side's announcements, for good once it made any.
	 */
	readonly work: import("./util/count.ts").Count;
	/**
	 * The announce requests whose initial set the session has yet to deliver, for as long as they
	 * last on a version that never says it did, and on lite-07 the tokens presented at setup until
	 * the peer answers them all, since an answer may show more.
	 */
	readonly announcing: import("./util/count.ts").Count;
	// private: plumbing
	/**
	 * This session's side of its auth handle.
	 *
	 * @internal
	 */
	readonly auth: import("./auth_session.ts").AuthSession;
}

/** A produced broadcast's view, which always fetches from its own cache. */
export type Produced = Broadcast & Required<Pick<Broadcast, "fetchGroup">>;

type View = Broadcast | OriginProducer | OriginConsumer | Route | Established;
const views = new WeakMap<object, View>();

/** Register the package-private view for a handle. */
export function registerWire(handle: object, view: View): void {
	views.set(handle, view);
}

/** Replace selected operations on a broadcast's package-private view. */
export function overrideBroadcastWire(
	handle: broadcast.Consumer,
	overrides: Partial<Pick<Broadcast, "resolveTrackInfo" | "fetchGroup" | "distinguishesKinds">>,
): void {
	const view = views.get(handle);
	if (!view) throw new Error("broadcast has no wire view");
	views.set(handle, { ...(view as Broadcast), ...overrides });
}

export function wireOf(handle: broadcast.Producer): Produced;
export function wireOf(handle: broadcast.Producer | broadcast.Consumer): Broadcast;
export function wireOf(handle: origin.Producer): OriginProducer;
export function wireOf(handle: origin.Consumer): OriginConsumer;
export function wireOf(handle: origin.Route | origin.Claim): Route;
export function wireOf(handle: import("./connection/session.ts").Session): Established;
/** Return the package-private view for a handle. */
export function wireOf(handle: object): View {
	const view = views.get(handle);
	if (!view) throw new Error("handle has no wire view");
	return view;
}

let makeTrack: ((name: string, source: Broadcast) => track.Consumer) | undefined;

/** Install the private Track.Consumer constructor. */
export function registerTrackConsumer(factory: (name: string, source: Broadcast) => track.Consumer): void {
	makeTrack = factory;
}

/** Create a track handle backed by a broadcast's private wire view. */
export function trackOf(name: string, source: broadcast.Producer | broadcast.Consumer): track.Consumer {
	if (!makeTrack) throw new Error("track module is not loaded");
	checkName(name);
	return makeTrack(name, wireOf(source));
}

/**
 * The view a metadata reader resolves names through: the metadata copies where the handle keeps
 * them apart (a lite-07 session's broadcast, or an origin front), and otherwise the payload
 * copies, whose headers it takes. Mirrors the Rust `broadcast::Consumer::track_meta`.
 */
export function metaWireOf(source: broadcast.Producer | broadcast.Consumer): Broadcast {
	const view = wireOf(source);
	return view.meta?.() ?? view;
}

/** {@link trackOf} for a metadata reader, resolving the copy {@link metaWireOf} picks. */
export function trackMetaOf(name: string, source: broadcast.Producer | broadcast.Consumer): track.Consumer {
	if (!makeTrack) throw new Error("track module is not loaded");
	checkName(name);
	return makeTrack(name, metaWireOf(source));
}
