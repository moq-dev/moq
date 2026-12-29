import { Duration, Elapsed, type Instant, now, sleep, timeout } from "@moq/clock";
import type { Session as Qmux, SessionOptions as QmuxOptions } from "@moq/qmux";
import { race } from "@moq/signals";
import type * as Auth from "../auth.ts";
import { vacant } from "../auth_session.ts";
import { type Allocator, audience, type Viewers } from "../bandwidth.ts";
import {
	ConnectTimeout,
	error,
	fromClose,
	ProtocolViolation,
	SETUP_CLOSE_GRACE,
	SessionCode,
	SessionError,
	StreamCode,
	StreamError,
	sessionCause,
} from "../error.ts";
import type { Cost } from "../hop.ts";
import type { Token } from "../ietf/token.ts";
import { IMPLEMENTATION } from "../implementation.ts";
import * as Lite from "../lite/index.ts";
import { lines } from "../open.ts";
import type { Consumer as OriginConsumer, Producer as OriginProducer } from "../origin.ts";
import { Stream } from "../stream.ts";
import * as Hex from "../util/hex.ts";
import { after } from "../util/timer.ts";
import { checkWebSocket, hiddenOrOffline, webTransportDialedFor } from "./browser.ts";
import { parse, show } from "./endpoint.ts";
import { DISCOVERY_REMOVED, forwardAnnounced } from "./forward.ts";
import {
	type Carried,
	checkCost,
	connectTimeout,
	DEFAULT_TIMEOUT,
	handsOff,
	link,
	pinned,
	type SessionProps,
	VERSIONS,
} from "./handshake.ts";
import * as Liveness from "./liveness.ts";
import type { Session } from "./session.ts";
import { inspect } from "./stats.ts";
import { credential, fallback, hold, type Presentation } from "./tokens.ts";
import { protocolOf, transportOf, type WebTransportLike } from "./transport.ts";

// Default head start for WebTransport before attempting the WebSocket fallback.
const DEFAULT_WEBSOCKET_DELAY = Duration.millis(200);

// Allow two 250 ms round trips before spending another WebTransport handshake.
const WEBTRANSPORT_HEDGE = Duration.millis(500);

// Retry a silent socket early, doubling the allowance for slow working paths.
const WEBSOCKET_REDIAL = Duration.secs(2);
const WEBSOCKET_PREFERENCE = Duration.secs(300);

// MoQ holds a stream open per subscription and per live group, far past qmux's default of
// 100 each way, where the peer's opens are refused or wait on credit forever. Matches
// `moq-tokio`'s `quic.max_streams`, the limit of Rust's sessions and the relay.
const DEFAULT_MAX_STREAMS = 10_000;

// Match moq-tokio so WebSocket readers have the same bandwidth-delay budget.
const DEFAULT_RECEIVE_WINDOW = 4 << 20;
const DEFAULT_STREAM_RECEIVE_WINDOW = 4 << 20;

/** Tuning for the WebSocket fallback used when WebTransport is unavailable or loses the connect race. */
export interface WebSocketProps {
	/** Use a different URL than WebTransport. By default, `https` maps to `wss` and `http` to `ws`. */
	url?: URL;

	/**
	 * The delay in milliseconds before attempting the WebSocket fallback (default: 200).
	 * Explicit `ws:` and `wss:` URLs use only WebSocket and dial immediately.
	 * It is 0 while WebSocket holds the last win against the host and port the fallback dials,
	 * for five minutes or until WebTransport wins there again.
	 */
	delay?: Duration;

	/**
	 * How many streams the server may hold open at once, applied to bidirectional and
	 * unidirectional streams alike (default: 10,000), like `moq-tokio`'s `quic.max_streams`.
	 * MoQ holds a stream per subscription and per live group, so a low limit stalls or refuses them.
	 * Must be a positive integer.
	 */
	maxStreams?: number;

	/** Connection receive window in bytes (default: 4 MiB). Must be a positive safe integer. */
	receiveWindow?: number;

	/** Per-stream receive window in bytes (default: 4 MiB). Must be a positive safe integer. */
	streamReceiveWindow?: number;

	/**
	 * How long the session may go without a frame before it closes, like `moq-tokio`'s
	 * `quic.idle_timeout` on its QMux sessions (default: 30 s, longer than QUIC's 10 s because
	 * TCP's retransmit backoff delays probes after an outage). A quiet session probes its peer
	 * every 3/10 of it, and the session's `liveness` turns `stale` after two of those unheard.
	 * `null` turns it off: when the server's is off too and it sets no PING interval, a quiet session then sends nothing, so a
	 * server that sleeps between messages stays asleep, but a proxy with its own idle limit
	 * (Cloudflare's is about 100 s) closes it. Only QMux drafts 01 and later negotiate it: a
	 * `qmux-00` session runs no idle timer and never probes. Must be positive.
	 */
	idleTimeout?: Duration | null;
}

/**
 * A server certificate hash used to pin a self-signed server, one entry of
 * `serverCertificateHashes`. Unlike the DOM type, `value` also accepts a hex string (the
 * format moq servers report via their certificate fingerprints), decoded automatically.
 */
export interface CertificateHash {
	/** The SHA-256 certificate hash: raw bytes or a hex string. */
	value: ArrayBufferView<ArrayBuffer> | ArrayBuffer | string;
}

/**
 * The W3C `WebTransportOptions` a dial takes, with friendlier certificate pinning (hex hashes or a raw certificate).
 * The subprotocols come from `versions`, shared with the WebSocket fallback.
 */
export interface WebTransportProps {
	/** Let the session share a pooled HTTP/3 connection. Defaults to `false`. */
	allowPooling?: boolean;

	/** What the browser's congestion control should favor. Defaults to `"low-latency"`. */
	congestionControl?: "default" | "low-latency" | "throughput";

	/**
	 * Fail the WebTransport dial rather than run it without unreliable delivery, such as over HTTP/2.
	 * The WebSocket fallback still races.
	 */
	requireUnreliable?: boolean;

	/**
	 * Pin the server to one or more SHA-256 certificate hashes. Each `value` may be raw
	 * bytes or a hex string.
	 */
	serverCertificateHashes?: CertificateHash[];

	/**
	 * Pin the server by supplying its certificate directly; the SHA-256 hash is
	 * computed for you. Accepts a PEM string or raw DER bytes. Use this when you
	 * have the certificate but not its precomputed fingerprint.
	 */
	serverCertificate?: string | ArrayBufferView<ArrayBuffer> | ArrayBuffer;
}

// The partial draft-23 port is offered only when named.
const OPT_IN = new Set(["moq-transport-23"]);
const DEFAULT_VERSIONS = Object.keys(VERSIONS).filter((name) => !OPT_IN.has(name));

/** What one version list offers: the ALPNs in preference order, and the versions offered in SETUP. */
interface Offer {
	alpns: string[];
	setup: Lite.Version[];
	/**
	 * QMux drafts in preference order per WebSocket ALPN. Only moq-lite can use
	 * every draft (`null`), including qmux-00.
	 */
	qmux: NonNullable<QmuxOptions["versions"]>;
	/** Whether every offered version carries the connection credential in SETUP. */
	setupToken: boolean;
}

/** Capabilities the negotiated version must provide. Omit any that are optional. */
export interface Requirements {
	/** AUTH streams to present and renew tokens and report grants during the session. */
	auth?: true;
	/** A connection credential in SETUP, even on versions without AUTH streams. */
	setupToken?: true;
	/** Named stream identities in announcements and track requests. */
	identity?: true;
	/**
	 * Explicit opt-in to discover paths with a `.`-prefixed segment below the requested prefix.
	 * The optional MoQ Hidden extension needs separate negotiation, so a moq-transport
	 * version alone cannot guarantee this.
	 */
	hidden?: true;
	/** A request path in SETUP on transports without a request URI. */
	requestPath?: true;
}

type Capability = (version: (typeof VERSIONS)[string]) => boolean;

const CAPABILITIES: Record<keyof Requirements, Capability> = {
	auth: (v) => "lite" in v && Lite.hasAuth(v.lite),
	setupToken: (v) => "ietf" in v || Lite.hasAuth(v.lite),
	identity: (v) => "lite" in v && Lite.hasIdentity(v.lite),
	hidden: (v) => "lite" in v && Lite.hasRoutes(v.lite),
	requestPath: (v) => "ietf" in v || Lite.hasSetupStream(v.lite),
};

/**
 * Filter the default offer or an explicit version list in preference order.
 * Returns an empty array if no version meets every requirement. A connection rejects
 * an empty list. Only an explicit list can include opt-in drafts.
 *
 * @example
 * ```ts
 * const versions = Moq.Versions.supporting({ auth: true, identity: true });
 * const connection = new Moq.Connection({ url, versions });
 * ```
 */
export function supporting(required: Requirements, versions?: readonly string[]): string[] {
	const names = versions === undefined ? DEFAULT_VERSIONS : checkVersions(versions);
	const tests: Capability[] = [];
	for (const [key, value] of Object.entries(required)) {
		if (!Object.hasOwn(CAPABILITIES, key)) throw new TypeError(`unknown version capability: ${key}`);
		if (value === undefined) continue;
		if (value !== true) throw new TypeError(`expected true for version capability: ${key}`);
		tests.push(CAPABILITIES[key as keyof Requirements]);
	}
	return names.filter((name) => tests.every((test) => test(VERSIONS[name])));
}

function offer(versions?: readonly string[]): Offer {
	const names = versions ?? DEFAULT_VERSIONS;
	const alpns = new Set<string>();
	const setup: Lite.Version[] = [];
	const qmux: Offer["qmux"] = {};
	for (const name of names) {
		const version = VERSIONS[name];
		alpns.add(version.alpn);
		if ("lite" in version) setup.push(version.lite);
		qmux[version.alpn] = "ietf" in version ? ["qmux-02", "qmux-01"] : null;
	}
	return {
		alpns: [...alpns],
		setup,
		qmux,
		setupToken: names.every((name) => CAPABILITIES.setupToken(VERSIONS[name])),
	};
}

/** Copy a version list that can be offered, throwing a `TypeError` if it is empty or has an unsupported or duplicate name. */
export function checkVersions(versions: readonly string[]): string[] {
	if (versions.length === 0) throw new TypeError("versions must not be empty");
	const seen = new Set<string>();
	for (const name of versions) {
		if (!Object.hasOwn(VERSIONS, name)) throw new TypeError(`unsupported version: ${name}`);
		if (seen.has(name)) throw new TypeError(`duplicate version: ${name}`);
		seen.add(name);
	}
	return [...versions];
}

/**
 * What a server accepts of `versions` (spelled as `versions`): the ALPNs, and the
 * moq-lite versions a `moql` SETUP may select. `undefined` accepts every supported version. @internal
 */
export function acceptable(versions?: readonly string[]): { alpns: string[]; setup: Lite.Version[] } | undefined {
	return versions === undefined ? undefined : offer(checkVersions(versions));
}

/** Validate the transport options and snapshot an ordered version list before acquiring a connection. @internal */
export function normalizeVersions(
	props?: Pick<ConnectProps, "versions" | "webtransport" | "websocket">,
): string[] | undefined {
	if (props?.webtransport === false && props.websocket === false)
		throw new TypeError("cannot disable both webtransport and websocket");
	for (const name of ["webtransport", "websocket"] as const) {
		const options = props?.[name];
		if (options === undefined || options === false) continue;
		if (!options || typeof options !== "object")
			throw new TypeError(`expected false or an options object for ${name}`);
		if ("enabled" in options) throw new TypeError(`${name}.enabled was removed; pass false to disable ${name}`);
		if ("protocols" in options) throw new TypeError(`${name}.protocols was removed; set versions instead`);
	}
	const socket = props?.websocket || undefined;
	for (const key of ["maxStreams", "receiveWindow", "streamReceiveWindow"] as const) {
		const value = socket?.[key];
		if (value !== undefined && !(Number.isSafeInteger(value) && value > 0))
			throw new RangeError(`websocket.${key} must be a positive safe integer: ${value}`);
	}
	const idleTimeout = socket?.idleTimeout;
	if (
		idleTimeout !== undefined &&
		idleTimeout !== null &&
		!(!idleTimeout.isZero() && Number.isSafeInteger(Math.ceil(idleTimeout.asMillis())))
	)
		throw new RangeError(`websocket.idleTimeout must be positive or null: ${idleTimeout}`);
	return props?.versions === undefined ? undefined : checkVersions(props.versions);
}

/**
 * Options for {@link Connection.connect}: dial `url`, or run the MoQ handshake over a supplied
 * `transport`, which takes none of the dial's options.
 */
export type ConnectProps = {
	/** The relay URL. */
	url: URL;

	/**
	 * The origin whose broadcasts the session announces and serves to the peer. Omit to
	 * publish nothing.
	 *
	 * The origin is borrowed, not owned: closing the session leaves its broadcasts alone,
	 * and the same origin can back several sessions (or successive reconnects), each
	 * announcing the table for as long as it lasts.
	 */
	publish?: OriginConsumer;

	/**
	 * The origin the session feeds with the peer's announced broadcasts. Omit to discover
	 * nothing.
	 *
	 * What the peer announces under the prefixes the origin's readers watch
	 * (`announced(scope)`, `routes(scope)`, `request(path)`, or `follow(path)`) appears in its table for
	 * the session's lifetime, consumable by path; nothing is asked until something watches,
	 * and the entries retract when the session dies. Pass the producer behind
	 * `publish` to route both directions through one origin: a locally
	 * published path is then served back to local consumers directly, and the session still
	 * never announces the peer's own broadcasts back to it.
	 */
	consume?: OriginProducer;

	/**
	 * Price this link, in the units the rest of the mesh uses (moq-lite-06+, and moq-transport
	 * via the MoQ Cluster extension). Added to the route cost of every announcement the peer
	 * sends, and declared in SETUP so the peer adds it to every announcement we send. Wins over a
	 * price the peer declares; an unpriced link costs 1, which routes by hop count. Zero is
	 * refused on moq-lite-07. Rank the link with {@link OriginProducer.withPriority} on
	 * `consume`.
	 */
	cost?: Cost;

	/**
	 * Build the session on `auth`, so it presents every token the handle holds and a route
	 * naming one of its `Credential`s keeps it across a reconnect. Omit to give the session a handle
	 * of its own, which ends with it.
	 *
	 * The handle backs one active session at a time, plus the ones draining after a GOAWAY or a
	 * `close()`: connecting another while one is still active rejects with {@link Auth.Duplicate}.
	 */
	auth?: Auth.Handle;

	/**
	 * The implementation this side advertises in SETUP, a User-Agent style product token such as
	 * `my-app/1.0`. Defaults to this library's, like `moq-net-js/0.4.2`. Empty sends nothing.
	 */
	implementation?: string;

	/**
	 * The viewers whose ceilings summed the session sends as its PROBE target, so a peer
	 * that advertised `Increase` probes the connection up to it (moq-lite-05+). Omit to send
	 * no target. The registry is borrowed, so the same one can span reconnects.
	 */
	viewers?: Viewers;

	/**
	 * The send allocator whose reservations claim only for the tracks this session's peer reads.
	 *
	 * @internal Set by `Connection.Reload`, which owns it across reconnects.
	 */
	allocator?: Allocator;

	/**
	 * Maximum time for one connect, covering the dial and the MoQ handshake, which has no
	 * deadline of its own (default: 30 s). `null` waits forever. Past it, the connect rejects
	 * with {@link ConnectTimeout} and closes whatever it had opened.
	 */
	timeout?: Duration | null;

	/**
	 * Aborts the connection attempt with the signal's reason. An already-aborted
	 * signal rejects before anything opens, and aborting after the connection is
	 * established has no effect. Set `timeout` for a deadline.
	 */
	signal?: AbortSignal;
} & (
	| {
			/**
			 * Credentials to present, kept apart from the URL.
			 *
			 * A caller-configured URL carrying `?jwt=` cannot be combined with a non-empty list. Peer-
			 * supplied GOAWAY redirects may carry `?jwt=` alongside these credentials. Otherwise, the
			 * first is the connection credential and each other token rides its own AUTH stream, widening
			 * the session's grant.
			 */
			tokens?: readonly string[];

			/**
			 * Carry the connection credential, the first of `tokens`, in the URL's
			 * `auth` query parameter instead of SETUP and `jwt`. For a relay that reads a credential of
			 * its own from the URL and takes a SETUP token or `jwt` to be its own kind. The peer's
			 * verdict on it is judged like any connection credential, and a credential in a `Signal` of
			 * tokens is replaced for each dial without changing the URL. Replacing it on a live session
			 * takes a redial: the new credential rides no AUTH stream, so `answered()` waits for it.
			 *
			 * An `auth` parameter the URL already has is replaced. Caller-configured `jwt` URLs are
			 * rejected alongside non-empty `tokens`; peer-supplied GOAWAY redirects may carry `jwt`.
			 */
			urlAuth?: boolean;

			/** A binary SETUP credential replaces the token list. */
			setupToken?: never;
	  }
	| {
			/**
			 * A binary credential presented only in SETUP. Mutually exclusive with `tokens`, `urlAuth` and
			 * a `jwt` query parameter on either URL. Requires moq-transport or, for kind zero,
			 * moq-lite-07 or later.
			 */
			setupToken: Token;

			/** A binary SETUP credential is presented alone. */
			tokens?: never;
			/** A binary SETUP credential cannot ride in the URL. */
			urlAuth?: never;
	  }
) &
	(
		| {
				/** The dial opens its own transport. */
				transport?: never;
				/**
				 * Protocol versions to offer on every transport, most preferred first. Use
				 * `Versions.supporting({ auth: true })` to require in-band auth.
				 * Defaults to every supported version except the partial `moq-transport-23`;
				 * list every fallback you still want. With a peer that negotiates no subprotocol (such as WebTransport in Firefox before
				 * 155), the version is negotiated in SETUP instead, which moq-transport cannot do.
				 */
				versions?: readonly string[];
		  }
		| {
				/**
				 * Use a pre-existing WebTransport session, or anything {@link WebTransportLike}, instead of connecting; skips the
				 * WebTransport/WebSocket race. The publisher acquires the session's datagram
				 * writer lock (`datagrams.writable.getWriter()`) for the session's lifetime,
				 * so the caller must not hold it. Aborting via `signal`, or
				 * `timeout` passing, closes this session, so don't share one
				 * you intend to reuse afterwards.
				 */
				transport: WebTransportLike;
				/** The supplied transport has already negotiated its protocol. */
				versions?: never;
				/** A supplied transport has already sent its request URL. */
				urlAuth?: never;
				/** A supplied transport skips the WebTransport dial. */
				webtransport?: never;
				/** A supplied transport skips the WebSocket fallback. */
				websocket?: never;
		  }
	) &
	(
		| {
				/** Race WebTransport wherever the runtime and URL support it. */
				webtransport?: WebTransportProps;
				/** Tune the WebSocket fallback or pass `false` to require WebTransport. */
				websocket?: false | WebSocketProps;
		  }
		| {
				/** Pass `false` to use WebSocket alone. It probes its peer and reports session `liveness`. */
				webtransport?: false | WebTransportProps;
				/** WebSocket fallback settings. Explicit WebSocket URLs dial immediately. */
				websocket?: WebSocketProps;
		  }
	);

// Reconnects snapshot the options independently. Validate their combinations again at each attempt.
type Attempt = Omit<ConnectProps, "url">;

// A recent WebSocket win skips the head start across reconnects, even with a rotated
// credential. Both transports still race. A successful QUIC dial or probe clears it.
const websocketWon = new Map<string, () => void>();

function forgetWebSocket(server: string) {
	websocketWon.get(server)?.();
	websocketWon.delete(server);
}

/** The {@link websocketWon} key for the URL the WebSocket fallback dials. */
function websocketKey(url: URL): string {
	const endpoint = parse(url);
	return `${endpoint.url.hostname}:${endpoint.port}`;
}

/** The default connect signal: never aborts. */
const NEVER_ABORTED = new AbortController().signal;

/**
 * Establishes a connection to a MOQ server.
 *
 * @returns A promise that resolves to an established session
 */
export function connect(props: ConnectProps): Promise<Session> {
	try {
		rejectCallerJwtTokens(props.url, props.websocket, (props.tokens?.length ?? 0) > 0);
	} catch (err) {
		return Promise.reject(err);
	}
	return establish(props);
}

export const CALLER_JWT_TOKENS_ERROR = "tokens cannot be combined with a caller-configured URL jwt";

/** A disabled or default fallback has no URL override. @internal */
export function fallbackUrl(options: ConnectProps["websocket"]): URL | undefined {
	return options === false ? undefined : options?.url;
}

/** Whether a caller-configured URL carries a `jwt` beside tokens. @internal */
export function callerJwtConflicts(url: URL, websocket: ConnectProps["websocket"], hasTokens: boolean): boolean {
	return hasTokens && (url.searchParams.has("jwt") || fallbackUrl(websocket)?.searchParams.has("jwt") === true);
}

/** Refuse caller credentials that would make a URL `jwt` silently override them. @internal */
export function rejectCallerJwtTokens(url: URL, websocket: ConnectProps["websocket"], hasTokens: boolean): void {
	if (callerJwtConflicts(url, websocket, hasTokens)) {
		throw new TypeError(CALLER_JWT_TOKENS_ERROR);
	}
}

/**
 * {@link connect}, finishing the MoQ handshake over `reached`, a WebTransport session a
 * {@link reachable} probe opened, instead of racing the transports. `signed` says a `Dials`
 * signer made the tokens for this dial alone, so its moq-transport requests carry none.
 *
 * @internal
 */
export async function establish(
	{ url, ...props }: Attempt & { url: URL },
	reached?: Reached,
	signed = false,
): Promise<Session> {
	if ("discovery" in props) throw new TypeError(DISCOVERY_REMOVED);
	if (props.setupToken !== undefined) {
		if (props.tokens !== undefined) throw new TypeError("setupToken cannot be combined with tokens");
		if (props.urlAuth !== undefined) throw new TypeError("setupToken cannot be combined with urlAuth");
		if (url.searchParams.has("jwt") || fallbackUrl(props.websocket)?.searchParams.has("jwt"))
			throw new TypeError("setupToken cannot be combined with a URL jwt");
		const { kind, value } = props.setupToken;
		props.setupToken = { kind, value: new Uint8Array(value) };
	}
	if (props.transport !== undefined) {
		for (const option of ["versions", "urlAuth", "webtransport", "websocket"] as const) {
			if (props[option] !== undefined)
				throw new TypeError(`${option} cannot be combined with a supplied transport`);
		}
	}
	const offered = offer(normalizeVersions(props));
	const signal = props.signal ?? NEVER_ABORTED;
	if (signal.aborted) reached?.transport.close();
	signal.throwIfAborted();
	if (!props.transport) checkWebSocket(url, props.websocket);
	// Fail before dialing; the session checks again when it attaches.
	if (props.auth) vacant(props.auth);
	checkCost(props.cost);
	const limit = connectTimeout(props.timeout);
	const setupDeadline = limit === null ? undefined : { at: now().saturatingAdd(limit), limit };

	// Resolves on abort or timeout so every in-flight transport tears itself down.
	const { promise: abort, resolve } = Promise.withResolvers<void>();
	const onAbort = () => resolve();
	signal.addEventListener("abort", onAbort, { once: true });

	let expired: ConnectTimeout | undefined;
	const disarm =
		limit !== null
			? after(limit, () => {
					expired = new ConnectTimeout(limit);
					resolve();
				})
			: () => {};

	const tokens = reached?.tokens ?? props.tokens ?? [];
	const pending = connectInner(url, tokens, props, offered, abort, reached?.transport, signed, setupDeadline);
	try {
		// A `pending` rejection propagates unless the abort or timeout beat it to the finish line.
		const connected = await Promise.race([pending, abort.then(() => undefined)]);
		if (connected && !signal.aborted && !expired) {
			const [connection, dial] = connected;
			if (props.consume) forwardAnnounced(connection, props.consume);
			// Before the caller sees the session, so its first requests wait on these answers.
			hold(connection, dial, tokens, signed);
			return connection;
		}

		// Close a connection that settles after the abort or timeout.
		pending.then(([conn]) => conn.abort()).catch(() => {});
		// The caller's abort is teardown and wins over the timeout.
		throw signal.aborted ? signal.reason : expired;
	} finally {
		signal.removeEventListener("abort", onAbort);
		disarm();
	}
}

/**
 * A WebTransport session a {@link reachable} probe opened, and the tokens its dial presented.
 *
 * @internal
 */
export class Reached {
	readonly transport: WebTransportLike;
	readonly tokens: readonly string[];

	constructor(transport: WebTransportLike, tokens: readonly string[]) {
		this.transport = transport;
		this.tokens = tokens;
	}
}

/**
 * Open a bare WebTransport session to `url`, for a session on the WebSocket fallback deciding
 * to move back. It presents what a dial would and runs no MoQ handshake: {@link establish}
 * finishes that over it, or the caller closes it. Reaching it clears the WebSocket win.
 * Resolves undefined on failure, after `props.timeout`, or once `signal` aborts.
 *
 * @internal
 */
export async function reachable(
	url: URL,
	props: Pick<Attempt, "tokens" | "urlAuth" | "versions" | "webtransport" | "websocket" | "timeout">,
	signal: AbortSignal,
): Promise<Reached | undefined> {
	if (!webTransportDialedFor(url, props.webtransport) || signal.aborted) return undefined;
	const tokens = props.tokens ?? [];
	const offered = offer(normalizeVersions(props));
	const carrier = { setupToken: offered.setupToken, urlAuth: props.urlAuth };
	const dialUrl = parse(credential(url, tokens, carrier).url).url;
	const { promise: cancel, resolve } = Promise.withResolvers<void>();
	const onAbort = () => resolve();
	signal.addEventListener("abort", onAbort, { once: true });
	const limit = connectTimeout(props.timeout);
	const disarm = limit !== null ? after(limit, resolve) : () => {};
	try {
		const target = await resolveWebTransport(dialUrl, cancel, offered.alpns, props.webtransport || undefined);
		const quic = target && (await dialWebTransport(target, cancel));
		if (!quic) return undefined;
		if (signal.aborted) {
			quic.close();
			return undefined;
		}
		forgetWebSocket(websocketKey(fallbackUrl(props.websocket) ?? dialUrl));
		return new Reached(quic, tokens);
	} catch {
		return undefined;
	} finally {
		signal.removeEventListener("abort", onAbort);
		disarm();
	}
}

/** Dial `raw`, resolving with the session and the credential the winning transport presented. */
async function connectInner(
	raw: URL,
	tokens: readonly string[],
	props: Attempt,
	offered: Offer,
	abort: Promise<void>,
	reached?: WebTransportLike,
	signed = false,
	setupDeadline?: { at: Instant; limit: Duration },
): Promise<[Session, Presentation]> {
	const carrier = { setupToken: offered.setupToken, urlAuth: props.urlAuth };
	const dial = credential(raw, tokens, carrier);
	const url = parse(dial.url).url;
	const override = fallbackUrl(props.websocket);
	const fallbackDial = override && fallback(raw, override, tokens, carrier);
	const wiring = (presented: Presentation): Omit<SessionProps, "liveness"> => ({
		publish: props.publish,
		handle: props.auth,
		client: true,
		token: props.setupToken ?? presented.setup,
		carry: carried(presented, signed),
		implementation: props.implementation ?? IMPLEMENTATION,
		probeTarget: props.viewers?.target,
		audience: props.allocator && audience(props.allocator),
		setupDeadline,
		...link(props),
	});

	if (props.transport) {
		const transport = props.transport;
		void abort.then(() => transport.close());
		return [await connectTransport(url, transport, wiring(dial), offered.setup).catch(refusing(dial)), dial];
	}

	const websocketUrl = fallbackDial?.url ?? url;
	const server = websocketKey(websocketUrl);
	// A probe already reached WebTransport, so there is nothing to race.
	const session = reached ?? (await dialRace(url, websocketUrl, server, props, offered, abort));
	if (!session) throw new Error("no transport available");

	// Abort the setup handshake without leaking the selected transport.
	void abort.then(() => session.close());

	// Record who won the race to this server, so QUIC's next head start follows the last result.
	// A dial that left WebTransport out raced nothing, so it records nothing.
	const websocket = transportOf(session) === "websocket";
	const raced = webTransportDialedFor(url, props.webtransport);
	if (websocket) {
		console.debug(show(parse(url)), "connected via WebSocket");
		if (raced) {
			forgetWebSocket(server);
			websocketWon.set(
				server,
				after(WEBSOCKET_PREFERENCE, () => websocketWon.delete(server), { ref: false }),
			);
		}
	} else {
		console.debug(show(parse(url)), "connected via WebTransport");
		forgetWebSocket(server);
	}

	const protocol = protocolOf(session);
	if (protocol && !offered.alpns.includes(protocol)) {
		session.close();
		throw new Error(`server selected an unoffered protocol: ${protocol}`);
	}
	// The remaining setup is identical whether the transport was raced or supplied.
	const won = websocket && fallbackDial ? fallbackDial : dial;
	const connection = await connectTransport(url, session, wiring(won), offered.setup).catch(refusing(won));
	return [connection, won];
}

/**
 * What the requests of a session `presented` dialed carry, from the winning dial's own decision.
 * A `signed` proof a `Dials` signer made for this dial alone is presented once, in SETUP, so
 * its requests carry nothing.
 *
 * @internal
 */
export function carried(presented: Presentation, signed: boolean): Carried {
	const encode = (token: string) => new TextEncoder().encode(token);
	if (presented.carried || signed) return { pinned: true };
	if (presented.setup !== undefined) return { token: encode(presented.setup), pinned: false };
	if (presented.connection !== undefined) return { token: encode(presented.connection), pinned: true };
	return { pinned: false };
}

/** Race WebTransport against the WebSocket fallback to `url`, resolving with the winner. */
async function dialRace(
	url: URL,
	websocketUrl: URL,
	server: string,
	props: Attempt,
	offered: Offer,
	abort: Promise<void>,
): Promise<WebTransportLike | undefined> {
	// Stop transports after one connects or the caller aborts.
	const { promise: raced, resolve: done } = Promise.withResolvers<void>();
	const cancel = Promise.race([raced, abort]);

	const webtransport = webTransportDialedFor(url, props.webtransport)
		? hedgeWebTransport(url, cancel, offered.alpns, props.webtransport || undefined, props.signal)
		: undefined;

	// Give QUIC a head start to connect before trying WebSocket, unless WebSocket won the last race
	// to this server. NOTE that QUIC should be faster because it involves 1/2 fewer RTTs.
	const headstart =
		props.websocket === false || !webtransport || websocketWon.has(server)
			? Duration.ZERO
			: (props.websocket?.delay ?? DEFAULT_WEBSOCKET_DELAY);
	const websocket =
		props.websocket !== false
			? connectWebSocket(websocketUrl, headstart, cancel, {
					// The default (`requireProtocol: false`) also advertises the bare `qmux-02`,
					// `qmux-01`, and `qmux-00`, so we still interop with relays that only know a
					// wire-format version.
					protocols: offered.alpns,
					versions: offered.qmux,
					config: {
						maxStreams: props.websocket?.maxStreams ?? DEFAULT_MAX_STREAMS,
						receiveWindow: props.websocket?.receiveWindow ?? DEFAULT_RECEIVE_WINDOW,
						streamReceiveWindow: props.websocket?.streamReceiveWindow ?? DEFAULT_STREAM_RECEIVE_WINDOW,
						idleTimeout: props.websocket?.idleTimeout,
					},
				})
			: undefined;

	// Race the available transports, using `.any` to ignore if one participant has an error.
	const contenders = [websocket, webtransport].filter((contender) => contender !== undefined);
	if (contenders.length === 0) {
		throw new Error("no transport available; WebTransport is unsupported or disabled, and WebSocket is disabled");
	}
	const session = await Promise.any(contenders).catch((err: unknown) => {
		// Promise.any rejects with an empty message; name each transport's failure instead.
		if (!(err instanceof AggregateError)) throw err;
		const reasons = err.errors.map((cause: unknown) => {
			// Keep the message from WebSocket intact so its underlying network
			// error and code survive the transport race.
			if (cause instanceof Error) return cause.message || cause.name;
			return String(cause);
		});
		throw new Error(`no transport connected: ${reasons.join("; ")}`, { cause: err });
	});
	done();
	// A contender that opened in the same turn as the winner has already returned its
	// transport, so cancelling cannot close it; the rest close themselves on cancel.
	closeLosers(contenders, session);

	return session;
}

// The connection credential a dial carried, by the error its peer refused it with.
const refusals = new WeakMap<Error, string>();

/**
 * The connection credential the peer refused with `err` before any session, such as with a
 * typed `Unauthorized` close of SETUP. Undefined for any other failure.
 *
 * @internal
 */
export function refusedCredential(err: unknown): string | undefined {
	return err instanceof Error ? refusals.get(err) : undefined;
}

/**
 * Rethrow a dial's failure, first noting the connection credential `presented` carried when the
 * failure is the peer refusing it as `Unauthorized`. Mirrors the Rust `moq_tokio::Error::connect_error`.
 */
function refusing(presented: Presentation): (err: unknown) => never {
	return (err) => {
		const refused =
			(err instanceof SessionError && err.code === SessionCode.Unauthorized) ||
			(err instanceof StreamError && err.code === StreamCode.Unauthorized);
		if (refused && presented.connection !== undefined) refusals.set(err, presented.connection);
		throw err;
	};
}

async function connectTransport(
	url: URL,
	session: WebTransportLike,
	wiring: Omit<SessionProps, "liveness">,
	setup: Lite.Version[],
): Promise<Session> {
	const closed = session.closed.then(fromClose, error);
	const terminal = closed.then((cause) => {
		throw cause ?? new Error("session closed during SETUP");
	});

	const opening = lines(session);
	const initial = inspect(session);
	opening.initial = initial;
	try {
		// QMux parameters settle the protocol. Open SETUP while the browser samples stats,
		// but finish stub detection before exposing the connection to bandwidth estimation.
		const negotiated = Liveness.watch(session).then((liveness) =>
			negotiate(url, session, { ...wiring, liveness }, setup),
		);
		const [connection] = await Promise.race([terminal, Promise.all([negotiated, initial])]);
		return connection;
	} catch (failure) {
		// We refused the peer's SETUP and already closed with the code that says why.
		if (failure instanceof ProtocolViolation) throw failure;
		// A session failure already guarantees a terminal close; its authoritative code
		// must not be overwritten by the reset-only fallback while the browser delivers it.
		const cause = await sessionCause(session, failure);
		// A session shutdown can reject its SETUP stream before `closed` publishes the
		// peer's close code. Wait briefly without closing locally, since a local clean close
		// could overwrite that code. A reset-only peer is cleaned up after the grace period.
		const pending = Symbol("session close pending");
		const final = await Promise.race([closed, sleep(SETUP_CLOSE_GRACE).then(() => pending)]);
		if (final !== pending) {
			if (final) throw final;
			throw cause;
		}

		session.close();
		throw cause;
	} finally {
		opening.initial = undefined;
	}
}

// Negotiate the MoQ protocol over an established transport. The caller races this against
// the session closing so a close code is not lost behind a failed or stalled SETUP stream.
// `setup` lists the versions a `moql` or ALPN-less session offers in SETUP.
// A moq-lite version newer than 02 selected there continues as its ALPN would.
async function negotiate(
	url: URL,
	session: WebTransportLike,
	wiring: SessionProps,
	setup: Lite.Version[],
): Promise<Session> {
	const protocol = protocolOf(session);
	console.debug(show(parse(url)), "negotiated ALPN:", protocol ?? "(none)");
	const alpn = await pinned(url, session, protocol, wiring);
	if (alpn) return alpn;

	// `moql`, or no subprotocol: negotiate moq-lite in SETUP, which keeps lite-02's framing
	// whichever version it offers.
	if (setup.length === 0) throw new Error("no version negotiates in SETUP");
	const stream = await Stream.open(session, { version: Lite.Version.DRAFT_02 });
	await new Lite.ClientSetup(setup.map(BigInt)).encode(stream.writer);
	const server = await Lite.ServerSetup.decode(stream.reader);
	const version = setup.find((v) => BigInt(v) === server.version);
	if (version === undefined) throw new Error(`unsupported server version: 0x${server.version.toString(16)}`);
	if (handsOff(version)) {
		// The server ends the stream after its SETUP; nothing else may follow.
		if (!(await stream.reader.done())) throw new Error("unexpected data after SERVER_SETUP");
		stream.close();
		return new Lite.Connection({ url, quic: session, version, ...wiring });
	}
	return new Lite.Connection({ url, quic: session, version, session: stream, ...wiring });
}

// One entry of the DOM `serverCertificateHashes`, derived without naming the lib type.
type WebTransportHash = NonNullable<WebTransportOptions["serverCertificateHashes"]>[number];

// Strip PEM armor and base64-decode to the raw DER bytes.
function pemToDer(pem: string): Uint8Array<ArrayBuffer> {
	// indexOf rather than a lazy regex, which goes quadratic on repeated BEGIN lines without an END.
	const begin = "-----BEGIN CERTIFICATE-----";
	const start = pem.indexOf(begin);
	const end = start < 0 ? -1 : pem.indexOf("-----END CERTIFICATE-----", start + begin.length);
	const body = end < 0 ? "" : pem.slice(start + begin.length, end).replace(/\s+/g, "");
	if (!body) {
		throw new Error("invalid PEM certificate: missing -----BEGIN/END CERTIFICATE----- armor");
	}

	const binary = atob(body);
	const der = new Uint8Array(binary.length);
	for (let i = 0; i < binary.length; i++) {
		der[i] = binary.charCodeAt(i);
	}
	return der;
}

/**
 * Compute the SHA-256 hash of a certificate, the value `serverCertificateHashes`
 * pins. Accepts a PEM string or raw DER bytes. Matches the hex fingerprints a moq
 * server reports, so `Hex.fromBytes(await certificateHash(pem))` round-trips.
 */
export async function certificateHash(
	cert: string | ArrayBufferView<ArrayBuffer> | ArrayBuffer,
): Promise<Uint8Array<ArrayBuffer>> {
	const der = typeof cert === "string" ? pemToDer(cert) : cert;
	const digest = await crypto.subtle.digest("SHA-256", der);
	return new Uint8Array(digest);
}

// Close every transport the race opened other than `winner`.
function closeLosers(contenders: Promise<WebTransportLike | undefined>[], winner: unknown): void {
	for (const contender of contenders) {
		void contender.then(
			(transport) => {
				if (transport && transport !== winner) transport.close();
			},
			() => {},
		);
	}
}

/**
 * Dial WebTransport, and dial it again alongside if the first has not opened within
 * {@link WEBTRANSPORT_HEDGE}. The first to open wins and the other is closed.
 *
 * A load balancer that still places some new flows on a target that just died sends every
 * packet of such a flow there, and the browser waits seconds before failing the dial. A
 * second dial is a new flow that the balancer places afresh. Neither dial is cut on a timer of
 * its own, only by the attempt's `timeout`: the browser's handshake timer
 * tells a silent dial from a slow one, which script cannot, and every dial the browser fails
 * or abandons counts against its WebTransport throttle. A first dial that fails outright is
 * not hedged; that is left to the caller's retry. While the page is hidden or
 * `navigator.onLine` is `false`, the hedge waits until the page is visible and online (unless
 * the first dial settles or is cancelled first) so background/offline outages do not double
 * failed handshakes against that throttle.
 */
async function hedgeWebTransport(
	url: URL,
	cancel: Promise<void>,
	alpns: string[],
	options?: WebTransportProps,
	signal?: AbortSignal,
): Promise<WebTransportLike | undefined> {
	// Resolve pins (and fetch an http:// fingerprint) once, before the hedge delay starts, so a slow
	// fingerprint fetch can't start a second dial and both dials share the one fetch.
	const target = await resolveWebTransport(url, cancel, alpns, options);
	if (!target) return undefined;

	const first = dialWebTransport(target, cancel);

	// The first dial opening, failing, or being cancelled settles this before the delay does.
	const hedge = await timeout(WEBTRANSPORT_HEDGE, first).then(
		() => false,
		(err: unknown) => err instanceof Elapsed,
	);
	if (!hedge || !(await waitForHedgeWindow(first, cancel)) || signal?.aborted) return first;
	console.debug(show(parse(url)), `WebTransport not open after ${WEBTRANSPORT_HEDGE}; dialing a second`);

	const dials = [first, dialWebTransport(target, cancel)];
	try {
		const winner = await Promise.any(dials);
		closeLosers(dials, winner);
		return winner;
	} catch (err) {
		// Both failed. Report the first dial's reason, as when there is no hedge, so `no transport
		// connected` keeps one reason per transport; a browser words every handshake failure alike.
		throw (err as AggregateError).errors[0];
	}
}

/**
 * Wait until hedging is allowed (visible and not offline), or until `first` settles or `cancel`
 * fires first. Cleans up browser event listeners before returning.
 */
async function waitForHedgeWindow(
	first: Promise<WebTransportLike | undefined>,
	cancel: Promise<void>,
): Promise<boolean> {
	if (!hiddenOrOffline()) return true;
	const doc = globalThis.document;
	const win = globalThis.window;
	const listenDoc = typeof doc?.addEventListener === "function";
	const listenWin = typeof win?.addEventListener === "function";
	if (!listenDoc && !listenWin) return false;

	const listening = new AbortController();
	try {
		return await new Promise<boolean>((resolve) => {
			let settled = false;
			const finish = (value: boolean) => {
				if (settled) return;
				settled = true;
				resolve(value);
			};
			const onEvent = () => {
				if (!hiddenOrOffline()) finish(true);
			};
			if (listenDoc) doc.addEventListener("visibilitychange", onEvent, { signal: listening.signal });
			if (listenWin) win.addEventListener("online", onEvent, { signal: listening.signal });
			void first.then(
				() => finish(false),
				() => finish(false),
			);
			void cancel.then(() => finish(false));
		});
	} finally {
		listening.abort();
	}
}

interface WebTransportTarget {
	url: URL;
	options: WebTransportOptions;
}

/** Resolve the URL and options to dial, or `undefined` once `cancel` resolves. */
async function resolveWebTransport(
	url: URL,
	cancel: Promise<void>,
	alpns: string[],
	options?: WebTransportProps,
): Promise<WebTransportTarget | undefined> {
	let finalUrl = url;

	// Our custom pinning fields are normalized separately; the rest are DOM options.
	const { serverCertificate: _cert, serverCertificateHashes: _hashes, ...webtransport } = options ?? {};

	const finalOptions: WebTransportOptions = {
		allowPooling: false,
		congestionControl: "low-latency",
		...webtransport,
		protocols: alpns,
	};

	// Accumulate caller-provided pins first, then append anything we fetch below,
	// so a fetched fingerprint never clobbers hashes passed in via options.
	const hashes: WebTransportHash[] = (options?.serverCertificateHashes ?? []).map((hash) => ({
		algorithm: "sha-256",
		value: typeof hash.value === "string" ? Hex.toBytes(hash.value) : hash.value,
	}));
	if (options?.serverCertificate !== undefined) {
		hashes.push({ algorithm: "sha-256", value: await certificateHash(options.serverCertificate) });
	}

	// Only perform certificate fetch and URL rewrite when polyfill is not needed
	// This is needed because WebTransport is a butt to work with in local development.
	if (url.protocol === "http:") {
		const fingerprintUrl = new URL(url);
		fingerprintUrl.pathname = "/certificate.sha256";
		// The certificate endpoint is unauthenticated, so don't hand it the token.
		fingerprintUrl.search = "";

		// Dev-only path: http:// can't be a real WebTransport origin, so we fetch the
		// self-signed cert's hash over plain HTTP and pin it. Production uses https://
		// and never reaches here. Keep this at debug so it doesn't read as a problem.
		console.debug(
			show(parse(fingerprintUrl)),
			"performing an insecure fingerprint fetch; use https:// in production",
		);

		const fingerprint = await fetchFingerprint(fingerprintUrl, cancel);
		if (!fingerprint) return undefined;

		hashes.push({ algorithm: "sha-256", value: fingerprint });

		finalUrl = new URL(url);
		finalUrl.protocol = "https:";
	}

	if (hashes.length > 0) {
		finalOptions.serverCertificateHashes = hashes;
	}

	return { url: finalUrl, options: finalOptions };
}

async function dialWebTransport(
	target: WebTransportTarget,
	cancel: Promise<void>,
): Promise<WebTransportLike | undefined> {
	const quic = new WebTransport(target.url, target.options);

	// Both .ready and .closed reject on failure; catch .closed to avoid an unhandled rejection.
	quic.closed.catch(() => {});

	// Wait for the WebTransport to connect, or for the cancel promise to resolve.
	// Close the connection if we lost the race.
	const loaded = await Promise.race([quic.ready.then(() => true), cancel]);
	if (!loaded) {
		quic.close();
		return undefined;
	}

	return quic;
}

/** A SHA-256 certificate fingerprint is 32 bytes, served as this many hex characters. */
const FINGERPRINT_HEX_LENGTH = 64;

/**
 * Fetch the SHA-256 certificate fingerprint served at `url`, or `undefined` once `cancel` resolves.
 *
 * Resolving `cancel` aborts the request. The body is read chunk by chunk and refused at the first
 * chunk that takes it past a fingerprint, so a reply with no `Content-Length` cannot accumulate:
 * it holds at most a fingerprint plus the one chunk the network stack handed over.
 */
async function fetchFingerprint(url: URL, cancel: Promise<void>): Promise<Uint8Array<ArrayBuffer> | undefined> {
	const controller = new AbortController();
	void cancel.then(() => controller.abort());

	try {
		const response = await fetch(url, { signal: controller.signal, redirect: "manual" });
		// Browsers hide the redirect status and location. Other runtimes expose the 3xx.
		if (response.type === "opaqueredirect" || (response.status >= 300 && response.status < 400)) {
			const status = response.type === "opaqueredirect" ? "" : ` (HTTP ${response.status})`;
			throw new Error(`fingerprint fetch redirected${status}, possible captive portal`);
		}
		if (!response.ok) throw new Error(`fingerprint fetch failed: HTTP ${response.status}`);

		const body = new Uint8Array(FINGERPRINT_HEX_LENGTH);
		let length = 0;
		const reader = response.body?.getReader();
		for (;;) {
			const chunk = await reader?.read();
			if (!chunk || chunk.done) break;
			if (length + chunk.value.byteLength > body.length) {
				throw new Error(`fingerprint is longer than ${FINGERPRINT_HEX_LENGTH} hex characters`);
			}
			body.set(chunk.value, length);
			length += chunk.value.byteLength;
		}
		if (length !== body.length) {
			throw new Error(`fingerprint is ${length} characters, expected ${FINGERPRINT_HEX_LENGTH} hex characters`);
		}

		return Hex.toBytes(new TextDecoder().decode(body));
	} catch (err) {
		// Cancelled: another transport won or the caller aborted, which is no failure of this dial.
		if (controller.signal.aborted) return undefined;
		throw err;
	} finally {
		// Releases the request and cancels any unread body, whichever way this ended.
		controller.abort();
	}
}

/**
 * Dial the WebSocket fallback after `delay`, and if a dial has not opened within
 * {@link WEBSOCKET_REDIAL}, close it and dial again, doubling the wait each time.
 *
 * A browser lets one WebSocket to an address be connecting at a time (RFC 6455 section 4.1),
 * so a second dial alongside a silent one only queues behind it, and a TCP connect whose SYNs
 * go unanswered waits for the OS's connect timeout. Closing the silent dial lets the next one
 * start, on a new connection that a load balancer places afresh. The doubling lets a
 * slow but working path through, and `timeout` bounds the whole attempt. A
 * dial that fails outright is not redialed.
 */
async function connectWebSocket(
	url: URL,
	delay: Duration,
	cancel: Promise<void>,
	options: QmuxOptions,
): Promise<Qmux | undefined> {
	// Fetch and evaluate the fallback chunk during QUIC's head start.
	const ready = await race([cancel, Promise.all([import("@moq/qmux"), sleep(delay)])]);
	if (!ready) return undefined;
	const [{ Session }] = ready;

	for (let wait = WEBSOCKET_REDIAL; ; wait = wait.mul(2).min(DEFAULT_TIMEOUT)) {
		const quic = new Session(url, options);

		// Wait for the WebSocket to connect, for the cancel promise to resolve, or for the
		// redial. `ready` rejects on a refused/failed connection, so a throw here is the
		// caller's cue to retry; a lost cancel race instead resolves and we close the loser.
		const disarm = new AbortController();
		try {
			// `race` rather than `Promise.race`, and `cancel` itself rather than something derived
			// from it: `cancel` outlives every dial, and `race` releases what it attached.
			const outcome = await race([
				quic.ready.then(() => "open" as const),
				cancel,
				sleep(wait, { signal: disarm.signal }).then(() => "redial" as const),
			]);
			if (outcome === "open") return quic;
			quic.close();
			if (outcome !== "redial") return undefined;
			console.debug(show(parse(url)), `WebSocket not open after ${wait}; dialing again`);
		} finally {
			disarm.abort();
		}
	}
}
