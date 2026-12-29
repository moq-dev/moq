/**
 * A reconnecting, shareable connection: one origin and reconnect loop per URL and version list.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import { Derived, Effect, type GetPromise, type Getter, Once, Signal } from "@moq/signals";
import type * as Announce from "../announce.ts";
import { Producer as AnnounceProducer, list, type WireRoutes } from "../announced.ts";
import type * as Auth from "../auth.ts";
import type { Handle, Viewers } from "../bandwidth.ts";
import type * as Broadcast from "../broadcast.ts";
import { error } from "../error.ts";
import type { Token } from "../ietf/token.ts";
import * as Origin from "../origin.ts";
import * as Path from "../path.ts";
import { closeUnwanted } from "../util/announce.ts";
import { Follow } from "../util/observed.ts";
import { after } from "../util/timer.ts";
import { type AcceptProps as AcceptPropsType, accept } from "./accept.ts";
import { isWebTransportSupported } from "./browser.ts";
import {
	type CertificateHash as CertificateHashType,
	type ConnectProps as ConnectPropsType,
	certificateHash,
	checkVersions,
	connect,
	normalizeVersions,
	rejectCallerJwtTokens,
	type WebSocketProps as WebSocketPropsType,
	type WebTransportProps as WebTransportPropsType,
} from "./connect.ts";
import { Dials as DialsClass, type Dial as DialType } from "./dials.ts";
import { DISCOVERY_REMOVED } from "./forward.ts";
import type { Goaway as GoawayType, Handover as HandoverType, Redirect as RedirectType } from "./goaway.ts";
import type { Liveness as LivenessType } from "./liveness.ts";
import { type Backoff as BackoffType, pumpAnnounced, Reload, type ReloadStatus } from "./reload.ts";
import type { Session as SessionType } from "./session.ts";
import type { Probe as ProbeType, Sample as SampleType, Stats as StatsType } from "./stats.ts";
import type { TokenStatus as TokenStatusType } from "./tokens.ts";
import type { Transport as TransportType, WebTransportLike as WebTransportLikeType } from "./transport.ts";

/** How long an unreferenced shared connection lingers before it actually closes. */
const LINGER = Duration.millis(2000);

/** Options for {@link Connection}. */
export type ConnectionProps = {
	/** The relay to connect to; pass a `Signal` to switch relays live. */
	url?: URL | Signal<URL | undefined>;

	/** Whether to connect at all (default: true); pass a `Signal` to toggle live. */
	enabled?: boolean | Signal<boolean>;

	/**
	 * Protocol versions to offer, most preferred first. Use `Versions.supporting({ auth: true })`
	 * to require in-band auth. Connections pool by URL and this list. Pass a `Signal` to switch versions live.
	 */
	versions?: readonly string[] | Signal<readonly string[] | undefined>;

	/** A Connection owns the abort signal for each connection attempt. */
	signal?: never;

	/** A one-shot transport cannot be reused by the reconnect loop; call {@link Connection.connect} instead. */
	transport?: never;
} & (
	| {
			/** Share a pooled transport keyed on the URL and ordered versions. */
			share: true;
			/** The pool publishes its own origin. */
			publish?: never;
			/** The pool feeds its own origin. */
			consume?: never;
			/** Shared connections use the default WebTransport options. */
			webtransport?: never;
			/** Shared connections use the default WebSocket fallback. */
			websocket?: never;
			/** A shared dial cannot carry a handle’s credential. */
			urlAuth?: never;
			/** The pool controls reconnect backoff. */
			backoff?: never;
			/** Tokens belong to a private handle. */
			tokens?: never;
			/** The pool controls the dial deadline. */
			timeout?: never;
			/** The pool controls migration. */
			goaway?: never;
			/** The link cost applies to every handle sharing the session. */
			cost?: never;
	  }
	| {
			/** Use a private reconnect loop. By default, only options specific to this handle make it private. */
			share?: false;
			/** The origin whose broadcasts are served, spanning reconnects. Implies a private loop. */
			publish?: Origin.Consumer;

			/** The origin fed with the peer's announced broadcasts, spanning reconnects. Implies a private loop. */
			consume?: Origin.Producer;

			/** Price each session's link; see the `cost` connect option. Implies a private loop. */
			cost?: Origin.Cost;

			/** Backoff settings for the reconnect loop; an unset field uses its default. */
			backoff?: BackoffType;

			/**
			 * Credentials to present, kept apart from the URL; see the `tokens` connect option. Pass a
			 * `Signal` to replace them before they expire, or {@link Connection.Dials} to sign a set for
			 * each dial when it starts, which serves one connection: passing it to another throws.
			 * Implies a private loop.
			 */
			tokens?: readonly string[] | Signal<readonly string[]> | DialsClass;

			/**
			 * Carry the connection credential, the first token, in the URL's `auth` query parameter
			 * instead of SETUP and `jwt`; see the `urlAuth` connect option. Implies a private loop.
			 */
			urlAuth?: boolean;

			/**
			 * Maximum time for each connection attempt, the dial and the MoQ handshake (default:
			 * 30 s; `null` waits forever). An attempt that outlives it is retried like any other
			 * failure. The same bound as the `timeout` option of {@link Connection.connect}.
			 */
			timeout?: Duration | null;

			/**
			 * How to react to the relay's GOAWAY; an unset field uses its default. Every connection
			 * migrates on GOAWAY, dialing the replacement while the old session finishes its groups.
			 * This only tunes where it may go and for how long the old session serves.
			 */
			goaway?: HandoverType;
	  }
) &
	(
		| {
				/** Race WebTransport wherever the runtime and URL support it. */
				webtransport?: WebTransportPropsType;
				/** Tune the WebSocket fallback or pass `false` to require WebTransport. */
				websocket?: false | WebSocketPropsType;
		  }
		| {
				/** Pass `false` to use WebSocket alone. It probes its peer and reports session `liveness`. */
				webtransport?: false | WebTransportPropsType;
				/** WebSocket fallback settings. Explicit WebSocket URLs dial immediately. */
				websocket?: WebSocketPropsType;
		  }
	);

/**
 * A cloneable handle on a MoQ connection: `new Connection({ url })` reconnects and, by
 * default, shares one origin and reconnect loop with handles using the same URL and versions.
 *
 * The shared {@link origin} is wired to both directions. Everything the relay announces
 * lands in it, a publish into it is announced to the relay, and a page that publishes and
 * watches the same path can use its local broadcast. An unpinned request waits for
 * covering sessions to deliver their initial announcements before ranking routes.
 *
 * {@link close} releases this handle; the connection survives its last handle by a two-second
 * linger window, so a component torn down and rebuilt reuses the warm connection instead of redialing.
 *
 * The loop reconnects for as long as a handle holds it, so an outage of any length recovers
 * on its own. A failure before a URL's first session is admitted, such as an auth rejection or an
 * unreachable relay but not a `TooManyRequests` close, stops the loop and retires the shared connection so the next handle dials
 * fresh. {@link retry} dials again, as a browser page does once each time it comes back online or
 * into view; a new URL on this handle starts another key. A close after admission, `Expired` included, redials with
 * backoff, so renewed `tokens` recover. {@link closed} settles only when this handle is released.
 *
 * A relay's GOAWAY migrates rather than drops: the replacement dials at once while the old
 * session finishes its groups, and the handle and its origin carry across. A redirect the
 * `goaway` policy refuses stops the loop for good.
 *
 * Options the pool cannot honor (transport options, backoff, timeout, goaway, tokens, a credential
 * in the URL, a pinned certificate, caller-owned origins) use a private loop. An explicit `share: true`
 * refuses them. A supplied transport cannot reconnect at all; pass it to {@link Connection.connect}
 * instead.
 *
 * @example
 * ```ts
 * import { Connection, Signals, Versions } from "@moq/net";
 * // Your application server issues the initial and replacement credentials.
 * declare const token: string, renewed: string;
 * const url = new URL("https://relay.example.com/room");
 * const tokens = new Signals.Signal<readonly string[]>([token]);
 * const versions = Versions.supporting({ auth: true }); // Require live token rotation.
 * const connection = new Connection({ url, tokens, versions }); // Reconnects automatically.
 * tokens.set([renewed]); // Replace the server-issued credential before expiry.
 * connection.close();
 *
 * // For a single session, pass the current token list directly.
 * const session = await Connection.connect({ url, tokens: tokens.peek() });
 * await session.close();
 * ```
 *
 * @public
 */
export class Connection {
	/** Tokens a connection asks for at each dial: pass one as `tokens` and answer its {@link Dials.next} dials. */
	static readonly Dials = DialsClass;

	/** Establish a one-shot session; a supplied transport belongs here, not in the reconnect loop. */
	static readonly connect = connect;

	/** Accept a one-shot session on an already-open transport. */
	static readonly accept = accept;

	/** SHA-256 of a certificate, for pinning via `webtransport.serverCertificateHashes`. */
	static readonly certificateHash = certificateHash;

	/** Whether this runtime can connect with WebTransport. */
	static readonly isWebTransportSupported = isWebTransportSupported;

	/** Copy a version list that can be offered, throwing a `TypeError` if it is empty or has an unsupported or duplicate name. */
	static readonly checkVersions = checkVersions;

	/** Relay URL to connect to; updating it reconnects to that URL. */
	url: Signal<URL | undefined>;

	/** Protocol versions to offer, or undefined for the defaults; updating it reconnects with that list. */
	versions: Signal<readonly string[] | undefined>;

	/** Whether to hold a connection at all; clearing it releases this handle's share. */
	enabled: Signal<boolean>;

	/** Current status of the connection. */
	readonly status: Getter<ReloadStatus>;

	/**
	 * The failure that stopped retrying the current URL, or undefined while the loop is live.
	 *
	 * Set on a failure before the URL's first session is admitted (other than a `TooManyRequests` close), when a private retry window expires, or when {@link versions} names
	 * one this build cannot offer. Cleared when the URL is cleared, the handle is disabled, a
	 * new URL or version list starts another key, or {@link retry} dials again, which a browser page
	 * coming back online or into view does once after a failed first connection.
	 */
	readonly error: Getter<Error | undefined>;

	/**
	 * Why the connection is retrying: how its last attempt or session ended, cleared once a
	 * session serves again or a new URL starts. Mirrors Rust's `Monitor::failure()`.
	 */
	readonly failure: Getter<Error | undefined>;

	/**
	 * The wire transport the current session runs over, or undefined while disconnected.
	 *
	 * The session itself is deliberately not exposed: it is shared, so no handle may close
	 * or reconfigure it, and everything else it offers is reachable through {@link origin}.
	 */
	readonly transport: Getter<TransportType | undefined>;

	/**
	 * The negotiated wire protocol version of the current session, or undefined while disconnected.
	 *
	 * For diagnostics and reporting only: never branch behavior on it.
	 */
	readonly version: Getter<string | undefined>;

	/** Receive estimates while observed, or undefined while disconnected; peek does not request them. */
	readonly probe: Getter<ProbeType | undefined>;

	/** The latest transport counters, sampled while observed on a connection supporting getStats. */
	readonly sample: Getter<SampleType | undefined>;

	/** The current session's liveness, or undefined on a transport that can't probe its peer (WebTransport, qmux-00) or while disconnected. */
	readonly liveness: Getter<LivenessType | undefined>;

	/**
	 * The send-side bandwidth allocator for the current URL, or undefined
	 * while disabled or URL-less.
	 *
	 * Every handle on this URL shares the same identity, so publishers reserve
	 * against one registry. Borrowed, not owned: the type has no close, since
	 * closing it would starve every other handle.
	 */
	readonly allocator: Getter<Handle | undefined>;

	/**
	 * The receive-side registry for the current URL, or undefined while disabled or URL-less.
	 *
	 * Every handle on this URL shares the same identity, so players watching over one
	 * connection split its receive estimate instead of each selecting against all of it,
	 * and their ceilings summed are the PROBE target. Borrowed, not owned: it has no close.
	 */
	readonly viewers: Getter<Pick<Viewers, "watch" | "setTarget" | "target"> | undefined>;

	/**
	 * The origin for the current URL, or undefined while disabled or URL-less.
	 *
	 * Publish into it or consume from it; a shared handle's origin is the same one every
	 * other handle on this URL uses, and it spans the connection's reconnects. Borrowed,
	 * not owned: the type has no close, since closing it would tear the origin down under
	 * every other handle.
	 */
	readonly origin: Getter<Origin.Table | undefined>;

	/**
	 * The auth handle every session presents, or undefined while disabled or URL-less.
	 *
	 * Every session the connection makes presents the tokens it holds, so a route naming one
	 * keeps it across a reconnect, and its grant follows the live session. A private
	 * connection keeps one handle across URL changes, so its tokens go to the new URL, and
	 * starts another when `versions` changes. A shared connection's is the one every other
	 * handle on its URL uses, since they share the session.
	 */
	readonly auth: Getter<Auth.Handle | undefined>;

	/**
	 * Settles once this handle is released via {@link close}: `null` on a clean close, or
	 * the abort {@link Error}. Peek it synchronously (`undefined` while open), observe it
	 * reactively, or `await` it. Attempt failures live on {@link error} instead.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#closed;
	}

	#closed = new Once<Error | null>();
	// Ended with this handle, so whoever answers its dials stops.
	readonly #dials?: DialsClass;
	readonly #status = new Signal<ReloadStatus>("disconnected");
	readonly #established = new Signal<SessionType | undefined>(undefined);
	readonly #origin = new Signal<Origin.Producer | undefined>(undefined);
	// The loop serving this handle, set only while enabled with a URL.
	readonly #loop = new Signal<Reload | undefined>(undefined);
	readonly #error = new Signal<Error | undefined>(undefined);
	readonly #failure = new Signal<Error | undefined>(undefined);
	#signals: Effect;

	/**
	 * Take a handle on the connection for the `url` option.
	 *
	 * Dials immediately when a URL is given and `enabled` is not false; otherwise waits for
	 * the signals to say go. The handle owns nothing but its own share: {@link close}
	 * releases it, and the underlying connection and origin live for as long as any handle
	 * (plus the linger window) wants them.
	 */
	constructor(props?: ConnectionProps) {
		const given = props?.versions;
		// A plain list is checked and copied now, so a bad name throws here and mutating the array
		// later changes nothing. A live list is checked as it changes, failing on `error`.
		const fixed = normalizeVersions({ ...props, versions: Array.isArray(given) ? given : undefined });
		const isPrivate = refuse(props);
		if (props?.url instanceof URL) {
			const tokens = props.tokens;
			const hasTokens =
				tokens instanceof DialsClass ||
				(tokens instanceof Signal ? tokens.peek().length > 0 : (tokens?.length ?? 0) > 0);
			rejectCallerJwtTokens(props.url, props.websocket, hasTokens);
		} else if (props?.url instanceof Signal) {
			const url = props.url.peek();
			const tokens = props.tokens;
			const hasTokens =
				tokens instanceof DialsClass ||
				(tokens instanceof Signal ? tokens.peek().length > 0 : (tokens?.length ?? 0) > 0);
			if (url) rejectCallerJwtTokens(url, props.websocket, hasTokens);
		}
		this.#signals = new Effect();
		if (props?.tokens instanceof DialsClass) {
			// One connection answers them: another would sign for this one's dials.
			if (props.tokens.claimed) throw new TypeError("these dials already serve another connection");
			this.#dials = props.tokens;
		}

		this.url = Signal.from(props?.url);
		this.versions = Signal.from(Array.isArray(given) ? fixed : given);
		this.enabled = Signal.from(props?.enabled ?? true);
		this.status = this.#status;
		this.error = this.#error;
		this.failure = this.#failure;
		this.probe = new Follow(new Derived([this.#loop], (loop) => loop?.probe));
		this.sample = new Follow(new Derived([this.#loop], (loop) => loop?.sample));
		this.origin = this.#origin;
		this.allocator = new Derived([this.#loop], (loop) => loop?.allocator);
		this.viewers = new Derived([this.#loop], (loop) => loop?.viewers);
		this.auth = new Derived([this.#loop], (loop) => loop?.auth);
		this.transport = this.#signals.computed((effect) => effect.get(this.#established)?.transport);
		this.version = this.#signals.computed((effect) => effect.get(this.#established)?.version);
		this.liveness = this.#signals.computed((effect) => {
			const liveness = effect.get(this.#established)?.liveness;
			return liveness && effect.get(liveness);
		});

		// Key on the serialized URL: URL objects use identity equality, and an equivalent
		// instance must not release and redial.
		const href = this.#signals.computed((effect) => effect.get(this.url)?.href);

		if (props && isPrivate) {
			this.#runPrivate(props, href);
			// Only once nothing above threw, so a rejected config leaves the dials free.
			this.#dials?.claim();
			return;
		}

		this.#signals.run((effect) => {
			if (!effect.get(this.enabled)) return;
			const key = effect.get(href);
			if (!key) return;
			const versions = offered(effect.get(this.versions));
			if (versions instanceof Error) {
				effect.set(this.#error, versions, undefined);
				return;
			}

			const lease = acquire(key, versions);
			effect.cleanup(lease.release);
			effect.set(this.#origin, lease.origin, undefined);
			effect.set(this.#loop, lease.connection, undefined);
			this.#follow(effect, lease.connection);
		});
	}

	/** Proxy `loop`'s outputs within `effect`, so this handle reads like its own connection. */
	#follow(effect: Effect, loop: Reload): void {
		effect.run((nested) => nested.set(this.#status, nested.get(loop.status), "disconnected"));
		effect.run((nested) => nested.set(this.#established, nested.get(loop.established), undefined));
		effect.run((nested) => nested.set(this.#error, nested.get(loop.error), undefined));
		effect.run((nested) => nested.set(this.#failure, nested.get(loop.failure), undefined));
	}

	#runPrivate(props: ConnectionProps, href: Getter<string | undefined>): void {
		const owned = props.consume === undefined;
		const origin = props.consume ?? new Origin.Producer();
		if (owned) this.#signals.cleanup(() => origin.close());

		const publish = props.publish ?? (owned ? origin.consume() : undefined);

		// The origin spans version changes; only the loop dialing it is replaced. Each loop is built
		// synchronously, not in an effect a microtask later, so its hold on `consume` is in place
		// before a watcher created alongside could sync on an empty table.
		let stop: (() => void) | undefined;
		const start = (list: readonly string[] | undefined) => {
			stop?.();
			const signals = new Effect();
			stop = () => signals.close();

			const versions = offered(list);
			if (versions instanceof Error) {
				signals.run((effect) => {
					if (!effect.get(this.enabled) || !effect.get(href)) return;
					effect.set(this.#error, versions, undefined);
				});
				return;
			}

			const loop = new Reload({
				url: this.url,
				enabled: this.enabled,
				publish,
				consume: origin,
				versions,
				webtransport: props.webtransport,
				websocket: props.websocket,
				backoff: props.backoff,
				timeout: props.timeout,
				cost: props.cost,
				goaway: props.goaway,
				tokens: props.tokens,
				urlAuth: props.urlAuth,
			});
			signals.cleanup(() => loop.close());

			signals.run((effect) => {
				if (!effect.get(this.enabled) || !effect.get(href)) return;
				effect.set(this.#origin, origin, undefined);
				effect.set(this.#loop, loop, undefined);
			});
			this.#follow(signals, loop);
		};
		start(this.versions.peek());
		this.#signals.cleanup(this.versions.subscribe(start));
		this.#signals.cleanup(() => stop?.());
	}

	/**
	 * Subscribe to broadcast announcements at or beneath `prefix`, spanning reconnects
	 * and URL switches. For each path, a switch retracts the old relay's announcement
	 * before reporting the new one's.
	 */
	announced(prefix: Path.Valid = Path.empty(), options?: Announce.Options): Announce.Consumer {
		return list(this.wireRoutes(prefix, options));
	}

	/**
	 * {@link routes} with each route as the origin and sessions carry it.
	 *
	 * @internal
	 */
	wireRoutes(prefix: Path.Valid = Path.empty(), options?: Announce.Options): WireRoutes {
		// Throw here: inside the effect below, a refused prefix would leave the listing open and empty.
		Path.Prefix.parse(prefix);
		Path.encode(prefix);
		const producer = new AnnounceProducer();
		const consumer = producer.consume();

		// A child of this handle's scope rather than a standalone Effect it merely cleans up
		// after: the disposer run() hands back also drops itself from the parent, so opening
		// and closing announcement streams repeatedly does not pile up dead pumps that live
		// until the whole handle closes.
		const stop = this.#signals.run((effect) => {
			const origin = effect.get(this.#origin);
			if (!origin) {
				// Like a reconnecting loop's origin: behind while enabled with nothing to deliver.
				if (effect.get(this.enabled)) producer.behind();
				else producer.synced();
				return;
			}
			let routes: WireRoutes;
			try {
				routes = origin.wireRoutes(prefix, options);
			} catch (err) {
				// The origin's root can still push the prefix past the wire limits: end the listing with why.
				producer.close(error(err));
				return;
			}
			// A URL switch retracts what the old origin announced.
			pumpAnnounced(effect, routes, producer);
		});

		closeUnwanted(producer);
		void producer.closed.then(stop);

		return consumer;
	}

	/** Snapshot the live connection's transport counters, or undefined while disconnected. */
	async stats(): Promise<StatsType | undefined> {
		return this.#established.peek()?.stats();
	}

	/**
	 * Consume a named broadcast directly over the currently live session without waiting for
	 * prior announcements or discovery, or `undefined` while disconnected.
	 * The broadcast ends with that session. Call again after reconnecting.
	 */
	// fallow-ignore-next-line unused-class-member
	consumeBroadcast(path: Path.Valid | string): Broadcast.Consumer | undefined {
		return this.#established.peek()?.consumeBroadcast(path);
	}

	/**
	 * Resolve once the peer first answers the latest set of `tokens`, as Rust's
	 * `Tokens::poll_answered` does: each token the latest set newly presented, or the initial
	 * ones before any set, is granted in band, or is the connection credential a dial carried and
	 * the peer accepted. A token the set kept, the connection credential included, counts only
	 * once the peer refuses it, and nothing is re-checked after the answer. A set replaced before
	 * its answer moves the wait to the new one, and a connection with no tokens answers at once.
	 *
	 * With {@link Connection.Dials}, every dial gets a fresh verdict even for repeated values.
	 * An app that re-signs its credential for each dial can end the connection on a refusal by
	 * aborting its {@link auth} handle, which makes the loop give up with that error.
	 *
	 * A moq-transport request may succeed under the previous grant, so a replacement can wait
	 * until the next dial. Also waits while no connection is held, such as before a URL is set.
	 *
	 * @throws The peer's refusal, an `Unsupported` error when the session cannot carry a token in
	 * band, the connection's end such as an abort of its auth handle, or the failure that stopped
	 * it retrying its URL while no session answered, such as a refused first dial.
	 */
	async answered(): Promise<void> {
		for (;;) {
			const closed = this.#closed.peek();
			if (closed !== undefined) throw closed ?? new Error("connection closed");
			const loop = this.#loop.peek();
			// A new loop, such as one a version change built, restarts the wait.
			const { promise: moved, resolve } = Promise.withResolvers<"moved">();
			const stop = this.#loop.changed(() => resolve("moved"));
			// Closing this handle ends the wait, even with no loop to notice.
			const closing = this.#closed.changed(() => resolve("moved"));
			try {
				const answered = loop?.answered().then(() => "answered" as const);
				if ((await Promise.race(answered ? [answered, moved] : [moved])) === "answered") return;
			} finally {
				stop();
				closing();
			}
		}
	}

	/**
	 * Watch the peer's verdict on configured `token` and the grant it holds, like Rust's
	 * `Tokens::watch`: while it is in `tokens`, the connection credential the
	 * latest dial carried, or a replaced token whose grant is still held. Any other token reads as
	 * unanswered with no grant, and so does every token while no connection is held. It follows
	 * a new connection, such as one a version change built.
	 *
	 * Unlike {@link answered}, it follows the token past its first verdict: a revocation turns it
	 * into a refusal, and it presents nothing new to the peer.
	 */
	watch(token: string): Getter<TokenStatusType> {
		// One watch per loop, so following it resubscribes only when the loop changes.
		const watches = new WeakMap<Reload, Getter<TokenStatusType>>();
		const current = new Follow(
			new Derived([this.#loop], (loop) => {
				if (!loop) return undefined;
				const watch = watches.get(loop) ?? loop.watch(token);
				watches.set(loop, watch);
				return watch;
			}),
		);
		return new Derived([current], (status) => status ?? { verdict: undefined, grant: undefined });
	}

	/**
	 * Dial now rather than staying stopped on {@link error} or waiting out the backoff, such as from
	 * a Retry button. Every handle sharing the connection recovers with it.
	 *
	 * A no-op while connected or already dialing, so one handle never disturbs another. Also a no-op
	 * once closed, while disabled or without a URL, and where a redial cannot help: an ended
	 * {@link auth} handle, a refused GOAWAY redirect, or {@link versions} this build cannot offer.
	 */
	retry(): void {
		this.#loop.peek()?.retry();
	}

	/**
	 * Request a fresh dial after a network or credential change. Wakes backoff, restarts a
	 * pending dial, or hands a live session over to a replacement. Every handle sharing this
	 * connection moves with it. The retry deadline and handover pacing still apply.
	 *
	 * Does nothing while disabled, suspended, closed, without a URL or after giving up.
	 * Use {@link retry} to recover from an error without disturbing a live session or dial.
	 */
	redial(): void {
		if (this.#closed.peek() !== undefined || !this.enabled.peek() || !this.url.peek()) return;
		this.#loop.peek()?.redial();
	}

	/**
	 * Release this handle. The shared connection drains and closes once its last handle is
	 * gone and the linger window passes; other handles on the URL are unaffected. Idempotent.
	 */
	close(abort?: Error): void {
		this.#signals.close();
		this.#dials?.close();
		if (this.#closed.peek() === undefined) this.#closed.set(abort ?? null);
	}
}

/** Types on {@link Connection}: the handle is the class, these are its associated types. */
// fallow-ignore-file unused-namespace-member
export namespace Connection {
	/** Options for {@link Connection}. @reexport */
	export type Props = ConnectionProps;
	/** Where the peer stands on one configured token, from {@link Connection.watch}. @reexport */
	export type TokenStatus = TokenStatusType;
	/** Options for {@link Connection.connect}. @reexport */
	export type ConnectProps = ConnectPropsType;
	/** A binary credential for the client's SETUP. @reexport */
	export type SetupToken = Token;
	/** Options for {@link Connection.accept}. @reexport */
	export type AcceptProps = AcceptPropsType;
	/** Backoff settings for a private reconnect loop. @reexport */
	export type Backoff = BackoffType;
	/** How a connection hands over to a new session after the relay's GOAWAY. @reexport */
	export type Handover = HandoverType;
	/** What to do with the URI a relay names in its GOAWAY. @reexport */
	export type Redirect = RedirectType;
	/** A relay's GOAWAY as a session received it. @reexport */
	export type Goaway = GoawayType;
	/** Current state of a {@link Connection}. @reexport */
	export type Status = ReloadStatus;
	/** The current connection's PROBE estimates. @reexport */
	export type Probe = ProbeType;
	/** A point-in-time snapshot of the transport's counters. @reexport */
	export type Stats = StatsType;
	/** Transport counters with their sampling instant. @reexport */
	export type Sample = SampleType;
	/** The wire transport a session runs over. @reexport */
	export type Transport = TransportType;
	/** The transport {@link Connection.connect} and {@link Connection.accept} can be handed. @reexport */
	export type WebTransportLike = WebTransportLikeType;
	/** Tuning for the WebSocket fallback. @reexport */
	export type WebSocketProps = WebSocketPropsType;
	/** Whether a session heard from its peer within its transport's stale deadline. @reexport */
	export type Liveness = LivenessType;
	/** WebTransport options, including friendlier certificate pinning. @reexport */
	export type WebTransportProps = WebTransportPropsType;
	/** A server certificate hash used to pin a self-signed server. @reexport */
	export type CertificateHash = CertificateHashType;
	/** An established MoQ session, as a one-shot connect or accept returns it. @reexport */
	export type Session = SessionType;
	/** Tokens a connection asks for at each dial. @reexport */
	export type Dials = DialsClass;
	/** One dial waiting for its tokens. @reexport */
	export type Dial = DialType;
}

/** The checked copy of `versions` to dial with, or why it cannot be offered. */
function offered(versions: readonly string[] | undefined): string[] | undefined | Error {
	if (versions === undefined) return undefined;
	try {
		return checkVersions(versions);
	} catch (err) {
		// Every way the check fails is a list this build cannot offer.
		console.warn("versions refused, not dialing:", err);
		return error(err);
	}
}

/** Throw if `props` cannot be honored, rather than silently dropping them; otherwise whether they need a private loop. */
function refuse(props?: ConnectionProps): boolean {
	if (!props) return false;
	if ("discovery" in props) throw new TypeError(DISCOVERY_REMOVED);
	if (props.transport)
		throw new TypeError("a supplied transport cannot reconnect; call Connection.connect() instead");
	if (props.signal) throw new TypeError("a Connection owns its abort signal; do not pass one");

	const option = privateOption(props);
	if (option !== undefined && props.share === true)
		throw new TypeError(`${option} cannot be shared; pass share: false`);
	return props.share === false || option !== undefined;
}

/** The first option tied to one handle, which a URL-keyed shared entry cannot represent. */
function privateOption(props: ConnectionProps): string | undefined {
	if (props.publish !== undefined || props.consume !== undefined) return "caller-owned origins";
	if (props.webtransport !== undefined) return "webtransport options";
	if (props.websocket !== undefined) return "websocket options";
	// Automatic pooling keeps the default carrier, but explicit sharing accepts no private options.
	if (props.urlAuth || (props.share === true && props.urlAuth !== undefined)) return "urlAuth";
	for (const option of ["backoff", "tokens", "timeout", "goaway", "cost"] as const) {
		if (props[option] !== undefined) return option;
	}
	return undefined;
}

/** One shared connection and the handles keeping it alive. */
interface Entry {
	/** The pool key: the dialed URL and versions, moved together on GOAWAY. */
	key: string;
	origin: Origin.Producer;
	connection: Reload;
	refs: number;
	timer?: () => void;
}

/** The process-wide pool backing {@link Connection}. */
const pool = new Map<string, Entry>();

// Preserve the ordered versions when a redirect moves the URL.
function poolKey(url: string, versions?: readonly string[]): string {
	return JSON.stringify([url, versions]);
}

/** Take a reference on the shared entry, creating it on first use. */
function acquire(
	url: string,
	versions?: readonly string[],
): { origin: Origin.Producer; connection: Reload; release: () => void } {
	const key = poolKey(url, versions);
	let entry = pool.get(key);
	if (!entry) {
		const origin = new Origin.Producer();
		const connection = new Reload({
			url: new URL(url),
			versions,
			enabled: true,
			publish: origin.consume(),
			consume: origin,
		});

		const created: Entry = { key, origin, connection, refs: 0 };

		// A stopped loop leaves the pool, so a later handle dials fresh rather than joining it; the
		// handles already on it keep it. One that dials again returns, unless a newer entry took its
		// key: then it serves only the handles it has until they release it.
		connection.error.subscribe((err) => {
			if (err !== undefined) {
				if (pool.get(created.key) === created) pool.delete(created.key);
			} else if (created.refs > 0 && !pool.has(created.key)) {
				pool.set(created.key, created);
			}
		});

		// The entry follows the URL its loop dials: an accepted redirect moves it to the
		// target, so a later handle configured with that URL shares it and one asking for
		// the old URL dials fresh, and a dead target's dropped redirect moves it back to the
		// configured URL. A live entry already at the new key wins: this one leaves the pool
		// and serves only the handles it has until they release it.
		connection.redirect.subscribe((redirect) => {
			const next = redirect ? poolKey(redirect.href, versions) : key;
			if (next === created.key) return;
			if (pool.get(created.key) === created) pool.delete(created.key);
			created.key = next;
			if (!pool.has(created.key)) pool.set(created.key, created);
		});

		entry = created;
		pool.set(key, created);
	}

	const taken = entry;
	taken.refs += 1;
	if (taken.timer !== undefined) {
		taken.timer();
		taken.timer = undefined;
	}

	// Its one caller is an effect cleanup, which runs once.
	return {
		origin: taken.origin,
		connection: taken.connection,
		release: () => {
			taken.refs -= 1;
			if (taken.refs > 0) return;

			// Don't hold a Node process open for a connection nobody is using.
			taken.timer = after(
				LINGER,
				() => {
					if (pool.get(taken.key) === taken) pool.delete(taken.key);
					taken.connection.close();
					taken.origin.close();
				},
				{ ref: false },
			);
		},
	};
}

/**
 * Close every shared connection immediately, so the next handle dials fresh.
 *
 * Exists for tests, which otherwise share connections across cases.
 *
 * @internal
 */
export function resetShared(): void {
	const entries = [...pool.values()];
	pool.clear();
	for (const entry of entries) {
		entry.timer?.();
		entry.connection.close();
		entry.origin.close();
	}
}
