import type { GetPromise, Getter } from "@moq/signals";
import type * as announce from "../announce.ts";
import type { RouteOptions, WireRoutes } from "../announced.ts";
import type * as Auth from "../auth.ts";
import type * as Broadcast from "../broadcast.ts";
import type * as Path from "../path.ts";
import type { Goaway } from "./goaway.ts";
import type { Liveness } from "./liveness.ts";
import type { Probe, Stats } from "./stats.ts";
import type { Transport } from "./transport.ts";

/**
 * An established MoQ session, implemented by both the moq-lite and moq-ietf protocols.
 *
 * Publishing goes through an origin, not the session: pass an `Origin.Consumer` as the
 * `publish` connect option and the session announces and serves that origin's broadcasts.
 */
export interface Session {
	/** URL of the connected server. */
	readonly url: URL;

	/** Negotiated wire protocol version. */
	readonly version: string;

	/** The wire transport this session runs over. */
	readonly transport: Transport;

	/**
	 * Estimates measured by the peer, updated as PROBE messages arrive. Stays empty on
	 * versions without PROBE. Observe it to request updates; `peek()` alone is passive.
	 * See {@link Stats} for what the local transport counts.
	 */
	readonly probe: Getter<Probe>;

	/**
	 * Whether the peer was heard within the transport's stale deadline, or undefined on a
	 * transport that can't probe its peer: WebTransport, which has no ping, and qmux-00. The
	 * WebSocket transport turns `stale` after twice 3/10 of its own idle timeout unheard, probing
	 * at least that often, and `live` again on the peer's next frame; only the idle timeout,
	 * which the peer's may shorten, closes it.
	 */
	readonly liveness: Getter<Liveness> | undefined;

	/**
	 * The tokens this side presented and the grant they earned, plus the tokens the peer
	 * presents. On moq-lite-07 each side presents its connection's credential right after
	 * setup. Otherwise the grant stays undefined.
	 *
	 * The handle passed to `connect` as `auth`, or else one the session created for itself,
	 * which ends with it.
	 */
	readonly auth: Auth.Handle;

	/**
	 * The implementation the peer advertised in its SETUP, such as `moq-net-rs/0.3.10`.
	 *
	 * Resolves once the peer's SETUP is read: `undefined` when it advertised none, its version
	 * carries none (moq-lite 01 to 04), or the session closed first. Never rejects.
	 * Peer-controlled: use it for logs and rollout counts, never to authorize.
	 */
	readonly peerImplementation: Promise<string | undefined>;

	/**
	 * Subscribe to broadcast announcements at or beneath `prefix` (default the session
	 * root). Paths are relative to the session. Routes above the prefix are reported only
	 * when `options.covering` opts in, and hidden routes only when `options.hidden` does. A peer without
	 * discovery refuses or resets the stream.
	 */
	announced(prefix?: Path.Valid, options?: announce.Options): announce.Consumer;

	/** Coalesced route changes at or beneath `prefix`, for code that forwards routes. @internal */
	wireRoutes(prefix?: Path.Valid, options?: RouteOptions): WireRoutes;

	/**
	 * Consume a named broadcast directly over this session without waiting for prior
	 * announcements or discovery.
	 *
	 * Track subscriptions (`SUBSCRIBE`), fetches (`FETCH`), datagrams, and track listings
	 * (`TRACKS`) opened on the returned consumer go directly to the peer even when the peer
	 * sent no `PUBLISH_NAMESPACE`/`ANNOUNCE` and refuses `SUBSCRIBE_NAMESPACE`. Track listings
	 * need moq-lite-07 or newer and fail on moq-transport. Direct requests name only the
	 * path, so use one that stays bound to the same publisher identity throughout the read.
	 *
	 * Throws for a path that cannot name a broadcast: one with a `*`, a `.` or `..` segment, or a
	 * control character, or one longer or deeper than the wire allows.
	 *
	 * Every session `connect` and `accept` open has it. It is optional only so implementations of
	 * this interface written against 0.22.x still compile; it becomes required at the next breaking
	 * release.
	 */
	consumeBroadcast?(path: Path.Valid | string): Broadcast.Consumer;

	/**
	 * Snapshot the transport's counters, querying it fresh on each call.
	 *
	 * Resolves to an empty snapshot on a transport without `getStats()`. Sample it on
	 * whatever schedule you need rather than expecting the library to poll for you.
	 */
	stats(): Promise<Stats>;

	/**
	 * Withdraw announcements and drain for up to one second, then close the session.
	 *
	 * Lite-05 and newer wait for the subscriber to read finished tails; older Lite versions
	 * wait only for transport ACKs. IETF media streams are not drained.
	 */
	close(): Promise<void>;

	/** End the session immediately without waiting for delivery. */
	abort(): void;

	/**
	 * Settles with the peer's GOAWAY, its request that this session move elsewhere. The session
	 * keeps serving until it closes, and a one-shot session never moves on its own, so answer it
	 * by connecting again and closing this one. Stays pending if the session closes without one.
	 *
	 * The URI is peer-controlled: apply a redirect policy you trust before dialing it or presenting
	 * tokens to it, as the reconnecting `Connection` does with `goaway.redirect`.
	 */
	readonly draining: GetPromise<Goaway>;

	/**
	 * Settles when the session closes: `null` for a clean close, an `Errors.Session` when the
	 * peer closed with a code (e.g. `SessionCode.Unauthorized` for an auth rejection), or the
	 * transport's own failure. Never rejects.
	 */
	readonly closed: GetPromise<Error | null>;
}

/** A session this library opened, which always consumes broadcasts directly. @internal */
export type Opened = Session & Required<Pick<Session, "consumeBroadcast">>;
