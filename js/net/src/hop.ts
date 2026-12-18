/**
 * Endpoint identity within a hop chain, shared by both wire protocols.
 *
 * moq-lite carries these natively on every announcement; moq-transport carries them
 * via the MoQ Cluster extension (see `ietf/cluster.ts`). Mirrors `Hop` in
 * `rs/moq-net`.
 *
 * @module
 */
import type { Credential } from "./auth.ts";
import * as Identity from "./identity.ts";
import { intern } from "./mint.ts";
import { isLeadingOnes, type StreamVersion } from "./stream.ts";

/**
 * One relay's identity in a broadcast's hop chain: any 64-bit id.
 *
 * Names a *hop*, not an `Origin` routing table: this is the id a relay
 * stamps into a chain as an announcement passes through, so a receiver can spot its own
 * id and reject a loop. The SETUP parameter that carries it session-wide is `Hop` too.
 *
 * {@link toHop} validates any incoming value and brands it so the type system
 * enforces "only validated ids flow into hop chains." Internal code that synthesizes one
 * (e.g. `randomHop`) brands a raw bigint the same way.
 */
export type Hop = bigint & { readonly [hopBrand]: true };

declare const hopBrand: unique symbol;

/** Brand `value` as a {@link Hop}, refusing anything outside the unsigned 64-bit range. */
export function toHop(value: bigint): Hop {
	if (value < 0n || value >= 1n << 64n) throw new RangeError("Hop must be a non-negative 64-bit integer");
	return value as Hop;
}

/**
 * The reserved id 0, meaning "no identity".
 *
 * It stands in for an endpoint that never declared one, and any number of endpoints can
 * be 0, so it identifies nothing: it is never a loop, never a publisher two chains have
 * in common, and never excluded from an advertisement. A chain that holds a 0 anywhere
 * is anonymous for route selection.
 */
export const UNKNOWN_HOP: Hop = toHop(0n);

/**
 * The id `hop` carries on a wire in `version`'s varint form.
 *
 * A QUIC varint stops at 2^62-1, so a larger id travels as {@link UNKNOWN_HOP}: the route
 * still reaches the peer, losing loop detection through this hop on that link only.
 * Mirrors `Hop::wire_id` in rs/moq-net.
 */
export function wireHop(hop: Hop, version: StreamVersion): Hop {
	return hop >= 1n << 62n && !isLeadingOnes(version) ? UNKNOWN_HOP : hop;
}

/**
 * Maximum length of a hop chain. Must match `MAX_HOPS` in Rust's `model/origin.rs`.
 *
 * Broadcasts with longer chains are rejected, which bounds loop detection and rejects
 * pathological announcements across clusters with unbounded forwarding.
 */
export const MAX_HOPS = 32;

/**
 * Generate a fresh hop with a random non-zero id.
 *
 * `crypto.getRandomValues` is overkill for best-effort loop detection, but
 * used for slightly better distribution than `Math.random` at negligible cost.
 *
 * Older `@moq/lite` JS clients decode `AnnounceInterest.exclude_hop` as a u53
 * (number) and throw on anything > 2^53-1, so the random id stays below 2^53 to keep
 * those clients alive against fresh peers. Mirrors `Hop::random` in rs/moq-net.
 */
export function randomHop(): Hop {
	const buf = new BigUint64Array(1);
	crypto.getRandomValues(buf);
	// Mask to 53 bits.
	const raw = buf[0] & 0x1f_ffff_ffff_ffffn;
	// Guard against the (astronomically unlikely) zero draw.
	return toHop(raw === 0n ? 1n : raw);
}

/** The static cost of pulling content through a route; lower wins. */
export type Cost = bigint;

/** Common route prices. */
export const Cost = {
	/** The price a live publisher seeds. */
	zero: 0n,
	/** Crossing a link neither end priced, so an unpriced mesh routes by hop count. */
	link: 1n,
	/** The most a wire cost carries. */
	max: 2n ** 62n - 1n,
	/** A route's cost plus the price of the link it arrived on, saturating at {@link Cost.max}. */
	charged(route: Cost, link: Cost): Cost {
		const sum = route + link;
		return sum > Cost.max ? Cost.max : sum;
	},
};

const brand = Symbol("incarnation");

/** An opaque stream identity and epoch. Compare with `===` or use as a map key. */
export type Incarnation = {
	/** Brands the type, so only an incarnation the library minted is accepted. */
	readonly [brand]: true;
};

// Signals compare class instances by identity, but plain objects by their string keys.
class Token implements Incarnation {
	readonly [brand] = true;
}

const token = intern(() => Object.freeze(new Token()));

/** The kind and decimal epoch precede the arbitrary identity text so keys cannot collide. @internal */
export function incarnation(identity: Identity.Valid, epoch = 0n): Incarnation {
	return token(`${Identity.isMinted(identity)}:${epoch}:${Identity.text(identity)}`);
}

/**
 * The stream a received route serves and what using it costs: read-only facts on an
 * announcement. Mirrors `RouteInfo` in rs/moq-net.
 *
 * Carried by an announce event. Applications never build one: an origin `Route` takes
 * `RouteOptions`, and the origin and the relays fill in the rest.
 */
export interface RouteInfo {
	/**
	 * The stream the route serves: routes with one identity serve one continuous sequence
	 * space, so a subscription resumes from one to another. Pass it to an origin `request` to
	 * pin this stream.
	 */
	readonly identity: Identity.Valid;
	/**
	 * Match a resolved broadcast to this route, distinguishing reconnects with a new epoch.
	 * Present on every route the library returns. Optional for existing implementations.
	 */
	readonly incarnation?: Incarnation;
	/** What pulling content via this route costs; lower wins. */
	readonly cost: Cost;
	/**
	 * Whether a usable path reaches the route's origin. An unavailable route is held: the
	 * network lost every path to it but may recover one, so the announcement stays. It ranks
	 * below every available claim of its prefix, a draining one included, though a more specific
	 * claim still shadows a broader one, and requests through it may fail until it recovers:
	 * request again once it turns available.
	 */
	readonly available: boolean;
	/**
	 * Whether the route ranks below every other available one, whatever its cost, yet above one
	 * held unavailable, and still serves when nothing else does: the session it arrived on is
	 * going away (the peer sent a GOAWAY), or its peer went unheard past twice its probe interval
	 * (stale) until it is heard again, or a lite-07 path to its origin crosses such a session. A
	 * ranking state, never a saturated cost; follow it with the origin's `routes(scope)`.
	 */
	readonly draining: boolean;
}

/**
 * The read-only facts an announcement shows of `route`, leaving its epoch, hop chain, and
 * credential internal.
 *
 * @internal
 */
export function routeInfo(route: WireRoute): RouteInfo {
	if (route.identity === undefined) throw new Error("a delivered route has an identity");
	const { identity, epoch } = route;
	return {
		identity,
		incarnation: incarnation(identity, epoch),
		cost: route.cost,
		available: route.available ?? true,
		draining: route.draining ?? false,
	};
}

/**
 * A route as the origin and sessions carry it: the {@link RouteInfo} facts plus the epoch that
 * orders an identity's incarnations, the hop chain it took, the credential that advertises it,
 * and whether it drains, which applications never see.
 *
 * @internal
 */
export interface WireRoute {
	/** See {@link RouteInfo.identity}. Always set on a route the origin delivers. */
	readonly identity?: Identity.Valid;
	/**
	 * Which incarnation of {@link identity} this is: among its routes at one prefix only the
	 * highest epoch is eligible, cheaper or not. Never compared across identities.
	 */
	readonly epoch?: bigint;
	/**
	 * The chain of hops the route has traversed, oldest first. A 0 entry is the anonymous mark;
	 * see {@link isAnonymous}. A route announced on this origin has none.
	 */
	readonly hops: readonly Hop[];
	/** What pulling content via this route costs; lower wins. */
	readonly cost: Cost;
	/**
	 * The token the request advertising this route carries, from `auth.add()`, or undefined
	 * for the session's own credential. Only the session that issued it carries it, as the
	 * token on its moq-transport PUBLISH_NAMESPACE: any other session, the inline NAMESPACE
	 * answering a solicited SUBSCRIBE_NAMESPACE, and moq-lite advertise the route unnamed.
	 * Swapping it renews the request with REQUEST_UPDATE. Local: a relay never forwards it.
	 */
	readonly auth?: Credential;
	/**
	 * See {@link RouteInfo.draining}; unset means not draining. Never forwarded at its own cost:
	 * a relay advertises a draining route at its real cost.
	 */
	readonly draining?: boolean;
	/** See {@link RouteInfo.available}; unset means available. */
	readonly available?: boolean;
	/**
	 * A claim a lite-07 peer sent, one per identity at a path, which a reader asking for every
	 * claim reports as a route of its own. Unset on a route announced here and on every other
	 * version. Local: readers never see it.
	 */
	readonly claimed?: boolean;
	/**
	 * The lowest priority of a link on the way to a lite-07 claim's publisher: higher ranks
	 * first, after drain and before cost. Unset ranks as 0, the priority of a link no one set.
	 * Local, as `claimed` is.
	 */
	readonly priority?: number;
	/**
	 * How many segments broader the lite-07 claim is than the path it is presented at: a claim
	 * exactly at a path outranks every broader one shown there, before anything else. Unset ranks
	 * as 0. Local, as `claimed` is.
	 */
	readonly above?: bigint;
}

/** Constructors and helpers for {@link WireRoute}. @internal */
export const WireRoute = {
	/** An empty hop chain at zero cost: what a publisher seeds for a live broadcast. */
	default: { hops: [], cost: Cost.zero } as WireRoute,

	/**
	 * Fill route defaults and saturate the static price at the wire ceiling. A plain JavaScript
	 * caller can pass any string as a named identity, so its text is checked as `Identity.parse`
	 * does, before a peer refuses it.
	 */
	normalize(route: Partial<WireRoute> = {}): WireRoute {
		const cost = route.cost ?? Cost.zero;
		if (typeof cost !== "bigint" || cost < 0n) throw new RangeError("route cost must be a non-negative bigint");
		const identity = typeof route.identity === "string" ? Identity.parse(route.identity) : route.identity;
		const max = 2n ** 62n - 1n;
		return {
			identity,
			epoch: identity === undefined ? undefined : (route.epoch ?? 0n),
			hops: route.hops ? [...route.hops] : [],
			cost: cost > max ? max : cost,
			auth: route.auth,
			draining: route.draining,
			available: route.available,
			claimed: route.claimed,
			priority: route.priority,
			above: route.above,
		};
	},
};

/**
 * `route` draining exactly when `draining` says, or `route` itself when it already does.
 *
 * @internal
 */
export function withDraining(route: WireRoute, draining: boolean): WireRoute {
	if ((route.draining ?? false) === draining) return route;
	return { ...route, draining: draining || undefined };
}

/**
 * Whether this route passed through an anonymous hop (id 0) at any depth.
 *
 * An empty chain is a local announcement, not the anonymous mark. Ingress fills a
 * received empty list with the anonymous hop before yielding it.
 *
 * @internal
 */
export function isAnonymous(route: WireRoute): boolean {
	return route.hops.includes(UNKNOWN_HOP);
}

/**
 * Whether two routes name the same identity, epoch, hop chain, cost, auth, drain state,
 * availability, whether a lite-07 peer claimed it, priority, and how far above its path a claim is.
 *
 * @internal
 */
export function routesEqual(a: WireRoute | undefined, b: WireRoute | undefined): boolean {
	if (a === b) return true;
	if (!a || !b) return false;
	return (
		a.identity === b.identity &&
		a.epoch === b.epoch &&
		a.cost === b.cost &&
		a.auth === b.auth &&
		(a.draining ?? false) === (b.draining ?? false) &&
		(a.available ?? true) === (b.available ?? true) &&
		(a.claimed ?? false) === (b.claimed ?? false) &&
		(a.priority ?? 0) === (b.priority ?? 0) &&
		(a.above ?? 0n) === (b.above ?? 0n) &&
		a.hops.length === b.hops.length &&
		a.hops.every((hop, i) => hop === b.hops[i])
	);
}
