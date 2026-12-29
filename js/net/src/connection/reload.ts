import { Duration, type Instant, now, sleep } from "@moq/clock";
import { Derived, type Dispose, Effect, type GetPromise, type Getter, Once, Signal } from "@moq/signals";
import type * as Announce from "../announced.ts";
import { Handle as AuthHandle } from "../auth.ts";
import { ended, revision } from "../auth_session.ts";
import { Allocator, cut, reserved, Viewers } from "../bandwidth.ts";
import { busy, ConnectTimeout, error, reason } from "../error.ts";
import * as Path from "../path.ts";
import { untilAborted } from "../util/abort.ts";
import { Follow, Observed } from "../util/observed.ts";
import { after } from "../util/timer.ts";
import { wireOf } from "../wire.ts";
import { checkWebSocket, hiddenOrOffline, webTransportDialedFor } from "./browser.ts";
import { Budget } from "./budget.ts";
import {
	CALLER_JWT_TOKENS_ERROR,
	type ConnectProps,
	callerJwtConflicts,
	establish,
	fallbackUrl,
	normalizeVersions,
	Reached,
	reachable,
	refusedCredential,
	rejectCallerJwtTokens,
} from "./connect.ts";
import { type Answer, Dials } from "./dials.ts";
import { parse } from "./endpoint.ts";
import { DISCOVERY_REMOVED } from "./forward.ts";
import { afterDial, DEFAULT_HANDOVER, dialed, type Goaway, type Handover, pinnedTransport, target } from "./goaway.ts";
import { checkCost, connectTimeout } from "./handshake.ts";
import type { Session } from "./session.ts";
import { egress, type Probe, type Sample, sampling } from "./stats.ts";
import { tick } from "./ticker.ts";
import { heldOf, type TokenStatus, Verdict } from "./tokens.ts";

// The serving session's peer finished its Announce Stream while the session stays up.
const Finished = Symbol("finished announcing");

/**
 * The wait before a session on the WebSocket fallback first probes WebTransport, before jitter.
 * Each failed probe doubles it, up to {@link PROBE_MAX}, matching moq-tokio.
 */
const PROBE_INITIAL = Duration.secs(10);

/** The longest wait between WebTransport probes, before jitter. */
const PROBE_MAX = Duration.secs(300);

/** What the live session's race settles with once `handover()` asks for a successor. */
const HANDOVER = Symbol("handover");

type Live = { connection: Session; connected: Instant };

/** The optional browser Network Information API used to observe interface changes. */
type NetworkInformation = EventTarget & { readonly type?: string };

type BrowserNavigator = { readonly onLine?: boolean; readonly connection?: NetworkInformation };

/**
 * A session the peer sent GOAWAY on or we left, and the redirect its peer named while a
 * replacement serves.
 */
type Draining = {
	connection: Session;
	next?: URL;
	// Runs the handover window while a replacement serves.
	window: { start(): void; stop(): void };
	// Stops waiting for it to carry nothing and its replacement to sync.
	unsettle?: () => void;
};

/**
 * What starts a stopped sequence again: the page coming back (or {@link Reload.retry}) after a failed
 * first connection, only {@link Reload.retry}, or nothing short of a new URL or a re-enable.
 */
type Recovery = "page" | "manual" | "never";

/** A retry sequence for a configured href, still dialing or given up. */
type Sequence = { state: "running"; href: string } | { state: "stopped"; href: string; recovery: Recovery };

/** A dial's signed tokens and the connect timeout they left it, or the app's refusal. */
type Signed = { tokens: readonly string[]; left: Duration | null } | Extract<Answer, { refused: Error }>;

/**
 * Exponential backoff settings for the reconnect loop.
 *
 * The delays carry jitter, so a fleet of tabs knocked offline together doesn't reconnect in
 * lockstep. Nothing retries until a session to the current URL has been established: the peer
 * accepts the connection credential (its SETUP, or on moq-lite-07 the AUTH_OK to the
 * connection's own credential) or drains the session with a GOAWAY, which no refusal sends. On
 * moq-lite 03/04, which answer the credential with nothing, staying up past
 * {@link Backoff.healthy} establishes it too; a version with an answer waits for it however long
 * the session stays up. An attempt failing, or a session closing sooner, stops that
 * URL with its error. That covers a relay refusing a live session, as it does a rejected token
 * on moq-lite 03 or later. Only a relay closing with `TooManyRequests`, out of capacity rather
 * than judging the credential, is retried before then. After that, every failure is retried,
 * including an attempt that outlives the connect `timeout`, until
 * {@link Backoff.timeout} runs out, whatever the error, an auth rejection included; only a
 * refused GOAWAY redirect stops the current URL sooner. A new URL or a disable/re-enable starts another sequence.
 * Tokens from {@link Dials} fail fast the same way, with the failure on the connection's `error`
 * rather than a dial; once a session was established, each redial asks the app, which reads why
 * the last one failed on {@link Dial.failure} and stops the URL by failing the dial, unless a
 * session still serves during a voluntary handover.
 *
 * A GOAWAY off a session that outlived {@link Backoff.healthy} migrates at once, unless it
 * sends the connection back to an endpoint that already redirected it elsewhere and the
 * session lived less than {@link Backoff.max} (or {@link Backoff.healthy} when
 * uncapped). Two peers redirecting to each other thus
 * wait out this backoff and count against the timeout.
 *
 * In a browser, a page hidden with `pagehide` or frozen in the background ends its sessions
 * and stops retrying until it is visible again, keeping a URL that gave up stopped.
 * When hidden or offline, retries that attempt WebTransport default to a longer delay cap
 * to avoid exhausting the browser's handshake budget. A wait in progress ends early when the browser
 * comes back `online` or reports a new network interface, resetting the delay to
 * {@link Backoff.initial}. These events also restart an in-flight dial or request a replacement
 * for a live session. Becoming visible only wakes a wait. The retry timeout still applies.
 */
export type Backoff = {
	/**
	 * The initial retry delay (default 200ms). With the default cap, a healthy session's drop
	 * schedules a 50–200ms wait unless the retry timeout expires first. Set zero to retry
	 * immediately or raise it to spare a fragile peer.
	 */
	initial?: Duration;

	/** The multiplier for the delay after each failure (default: 2; below 1 keeps it constant). */
	multiplier?: number;

	/**
	 * The maximum delay defaults to 5 s, or 30 s for attempts that include WebTransport while
	 * the page is hidden or the browser reports being offline. Use `null` for no cap or zero
	 * to retry at once. A cap below `initial` caps the first delay too.
	 */
	max?: Duration | null;

	/**
	 * How long a session must stay up to count as healthy (default: 1000ms; must be positive).
	 *
	 * Where the peer never answers the connection credential, as on moq-lite 03/04, the first
	 * healthy session establishes the URL. Elsewhere only the peer's answer or a GOAWAY does,
	 * however long a session stays up.
	 * A healthy session's end resets the delay and the timeout. One that ends sooner is a
	 * failed attempt, so a peer that accepts and then drops every session still escalates the
	 * delay and exhausts the timeout.
	 */
	healthy?: Duration;

	/**
	 * Maximum total time to spend retrying the current URL before giving up
	 * (default: `null`, unlimited; zero gives up at the first failure). Counts from the first dial, and restarts after a healthy session
	 * outside a redirect loop, a URL change, or a disable/re-enable. It decides whether another
	 * attempt starts and never cuts one that is running, so giving up can take up to one attempt
	 * longer than the window; the connect `timeout` bounds each attempt. A peer that
	 * restarts, draining each session with a GOAWAY naming no URI, restarts it too.
	 */
	timeout?: Duration | null;
};

/**
 * Connection and retry options for {@link Reload}.
 *
 * the connect `transport` is excluded: a supplied session is good for exactly one
 * connection, so the reconnect loop has nothing to reuse once that session drops. Call
 * {@link connect} directly when you have a session to hand over. Every attempt advertises
 * the default connect `implementation`.
 *
 * @internal
 */
export type ReloadProps = Omit<
	ConnectProps,
	"url" | "signal" | "implementation" | "tokens" | "setupToken" | "viewers" | "transport"
> & {
	/**
	 * See the connect `tokens` option; pass a `Signal` to replace them before they expire, or
	 * {@link Dials} to sign a set for each dial when it starts.
	 */
	tokens?: readonly string[] | Signal<readonly string[]> | Dials;

	/** A reload owns the abort signal for each connection attempt. */
	signal?: never;

	/** A reload owns its {@link Reload.viewers}, fed by its own sessions' estimates. */
	viewers?: never;

	/** Whether to reload the connection when it disconnects (default: true). */
	enabled?: boolean | Signal<boolean>;

	/**
	 * The URL of the relay server. A reactive URL already replaces the single browser target
	 * without recreating the connection. Browser transports do not expose a multi-target address
	 * list, so there is no separate live address-list API here.
	 */
	url?: URL | Signal<URL | undefined>;

	/** Backoff settings for the reconnect loop; every field falls back to its default. */
	backoff?: Backoff;

	/** How to react to the peer's GOAWAY; every field falls back to its default. */
	goaway?: Handover;
};

/**
 * The backoff applied to whichever {@link Backoff} fields a caller leaves out.
 *
 * Retries are unlimited by default: a loop that gives up stays offline until something
 * redials it, and a page usually has nothing that will, so an outage of any length has to
 * recover on its own. {@link Reload.status} already shows the outage. A caller that can react
 * sets a timeout to surface a persistent failure on {@link Reload.error}; giving up does not
 * dispose the loop, and a new URL or a disable/re-enable starts another sequence.
 */
const DEFAULT_BACKOFF: Required<Backoff> = {
	initial: Duration.millis(200),
	multiplier: 2,
	max: Duration.millis(5000),
	healthy: Duration.millis(1000),
	timeout: null,
};

/**
 * Default WebTransport backoff ceiling while `document.hidden` is true or `navigator.onLine` is false, so
 * backgrounded/Doze/offline outages do not hammer `new WebTransport` every 5 s and trip
 * Chromium's per-renderer handshake throttle. Only used when the caller leaves
 * {@link Backoff.max} unset; returning to visible or coming back `online` wakes early.
 */
const BACKGROUND_BACKOFF_MAX = Duration.secs(30);

/**
 * {@link Backoff} resolved against its defaults, with the same meaning as moq-tokio's
 * backoff. Throws a RangeError for a value that has none.
 *
 * Field by field rather than by spread: a caller building `{ initial: maybeInitial }` from an
 * optional value passes an explicit undefined, which a spread would take as the answer.
 */
function pacing(backoff: Backoff) {
	const initial = backoff.initial ?? DEFAULT_BACKOFF.initial;
	// `null` means no bound, so only `undefined` takes the default.
	const cap = backoff.max === undefined ? DEFAULT_BACKOFF.max : backoff.max;
	const slowCap = backoff.max === undefined ? BACKGROUND_BACKOFF_MAX : cap;
	const multiplier = backoff.multiplier ?? DEFAULT_BACKOFF.multiplier;
	if (!Number.isFinite(multiplier)) throw new RangeError(`invalid backoff.multiplier: ${multiplier}`);
	// Zero would count every session as healthy, resetting the retry window forever under a
	// peer that drops each one on sight.
	const healthy = backoff.healthy ?? DEFAULT_BACKOFF.healthy;
	if (healthy.isZero()) throw new RangeError("backoff.healthy must be positive");
	const timeout = backoff.timeout === undefined ? DEFAULT_BACKOFF.timeout : backoff.timeout;
	// A multiplier below 1 means no growth, not a delay that shrinks to nothing.
	const growth = Math.max(multiplier, 1);

	return {
		initial: cap === null ? initial : initial.min(cap),
		healthy,
		timeout,
		// How long a session must last to start a new run of redirects. One that outlived the
		// capped delay already redials no faster than the backoff would allow. Uncapped, the
		// healthy bar is the only rate the config names.
		settled: cap ?? healthy,
		/** The active ceiling for foreground vs background/offline pacing. */
		limit(slow: boolean): Duration | null {
			return slow ? slowCap : cap;
		},
		/** The delay after one that waited `delay`. */
		next(delay: Duration, slow = false): Duration {
			const limit = slow ? slowCap : cap;
			const next = Math.min(delay.asNanos() * growth, limit?.asNanos() ?? Number.POSITIVE_INFINITY);
			// Saturates, as Rust's Duration does, rather than overflowing the wait.
			return Number.isFinite(next) ? Duration.nanos(next) : delay;
		},
	};
}

/** Current state of a reconnecting connection. */
export type ReloadStatus = "connecting" | "connected" | "disconnected";

/**
 * The reconnect loop behind a Connection handle: connects, waits for the session to end, then
 * redials with exponential backoff.
 *
 * The first attempt for a URL fails fast instead: until a session to it was established (see
 * {@link Backoff}), a failed attempt or a closed session sets {@link Reload.error}
 * rather than retrying, unless the relay is out of capacity, so a setup mistake such as an
 * untrusted certificate or no version in common surfaces at once. A page opened before its
 * relay is reachable therefore stays disconnected until a new URL or a disable/re-enable,
 * {@link Dials} included.
 *
 * @internal
 */
export class Reload {
	/** Relay URL to connect to; updating it triggers a reconnect. */
	url: Signal<URL | undefined>;

	/** Whether reconnecting is active. */
	enabled: Signal<boolean>;

	/**
	 * Credentials every dial presents; see the connect `tokens` option. Replacing them reaches
	 * the next dial and, on a live session with AUTH, presents the new tokens at once,
	 * withdrawing the replaced ones once every new one has its answer. With {@link Dials}, the set
	 * the latest dial signed, which only that dial presents.
	 */
	tokens: Signal<readonly string[]>;

	// Where each dial asks for its tokens, instead of reading `tokens`.
	readonly #dials?: Dials;
	/**
	 * Why the loop is retrying: how the last attempt or session ended since a session last served,
	 * or undefined. The next {@link Dials} dial reads it. Mirrors Rust's `Monitor::failure()`.
	 */
	readonly failure: Getter<Error | undefined>;
	readonly #failure = new Signal<Error | undefined>(undefined);

	/**
	 * Current connection status. A session reads as connected only once its peer accepts the
	 * credential (on moq-lite-03/04, which never answer it, once it stays up past the healthy
	 * bar), so a refused one never does.
	 */
	status = new Signal<ReloadStatus>("disconnected");

	/**
	 * The failure that stopped retrying the current URL, or undefined while the loop is live.
	 *
	 * Set when the first attempt for a URL fails, or when the retry window
	 * expires. Cleared when the URL is cleared, the loop is disabled, a new URL
	 * starts another sequence, or {@link retry} dials again, which a browser page coming back
	 * online or into view does once after a failed first attempt. Transient drops
	 * that are still being retried leave this empty.
	 */
	readonly error: Getter<Error | undefined>;

	/** The currently established session, or undefined while disconnected. */
	established = new Signal<Session | undefined>(undefined);

	/**
	 * The current connection's PROBE estimates, spanning reconnects.
	 *
	 * Undefined while disconnected: the estimates belong to a single connection.
	 * Observation requests updates; `peek()` alone is passive.
	 * See {@link Session.probe}.
	 */
	readonly probe: Getter<Probe | undefined>;
	#probeSource = new Signal<Getter<Probe> | undefined>(undefined);

	/**
	 * Divides this connection's send budget among the tracks sharing it: the transport's send-rate
	 * estimate, less whatever a queue on the uplink needs to drain.
	 *
	 * The same identity across reconnects, so reservations survive a drop. The
	 * estimate is `undefined` while disconnected, which tells a sender to hold
	 * its rate rather than encode at zero. It is sampled from the transport only
	 * while a reservation reads it, so the first reservation after none waits one
	 * snapshot for its slice. It stays `undefined` on a transport that cannot
	 * report one: the WebSocket fallback, WebTransport without
	 * `getStats()`, or Safari's stub, which reads as none.
	 */
	readonly allocator: Allocator;

	/**
	 * Divides this connection's receive estimate among the broadcasts watched over it.
	 *
	 * The same identity across reconnects, so viewers survive a drop, and every session
	 * the loop dials sends their ceilings summed as its PROBE target. A live viewer
	 * requests PROBE; viewers report `undefined` while disconnected.
	 */
	readonly viewers: Viewers;

	/**
	 * The auth handle every session of the loop is built on, spanning reconnects.
	 *
	 * Each session presents every token it holds, so a route naming one keeps it across a
	 * reconnect, and its grant follows the live session. It spans URL changes too, so its
	 * tokens go to whatever URL the loop dials next. It ends once the loop closes and its
	 * sessions finish draining, and aborting it stops the loop at its next reconnect, with the
	 * abort's error.
	 */
	readonly auth = new AuthHandle();

	// The peer's verdict on the latest tokens, across reconnects.
	readonly #verdict: Verdict;

	// The connect options every dial shares. Each session announces the `publish` origin's table
	// when it attaches, so a broadcast published while offline surfaces on the next connection,
	// and the `consume` entries a session fed retract when it dies, so a consumer watching that
	// origin sees offline/online transitions across a reconnect.
	readonly #dial: Pick<
		ConnectProps,
		"urlAuth" | "versions" | "webtransport" | "websocket" | "publish" | "consume" | "cost"
	>;
	// The bound on each connection attempt, or `null` for none.
	readonly #timeout: Duration | null;
	readonly #pacing: ReturnType<typeof pacing>;
	readonly #goaway: Required<Handover>;
	// Whether the snapshot of WebTransport options every dial uses pins a certificate.
	readonly #pinned: boolean;

	/**
	 * The URL an accepted GOAWAY redirect assigned, or undefined while the loop dials
	 * {@link Reload.url}. Sticky across reconnects: a redirect is an assignment, not a
	 * detour. Cleared when a dial to it fails, so the redial returns to {@link Reload.url},
	 * or when a new URL or a disable/re-enable starts another sequence.
	 */
	readonly redirect: Getter<URL | undefined>;

	/** The reactive effect scope driving the connect loop; closed by {@link Reload.close}. */
	#signals = new Effect();

	// Sampled from the live session; undefined while disconnected or the transport has none.
	readonly #sample = new Observed<Sample | undefined>(undefined);
	/** The latest transport sample while a reporter or bandwidth reservation needs it. */
	readonly sample: Getter<Sample | undefined> = this.#sample;
	#estimate = new Signal<number | undefined>(undefined);

	/**
	 * Settles once this loop is disposed via {@link Reload.close}: `null` on a clean close,
	 * or the abort {@link Error}. Peek it synchronously (`undefined` while open), observe it
	 * reactively, or `await` it. Attempt failures live on {@link Reload.error} instead.
	 */
	get closed(): GetPromise<Error | null> {
		return this.#closed;
	}

	#closed = new Once<Error | null>();
	#error = new Signal<Error | undefined>(undefined);
	#redirect = new Signal<URL | undefined>(undefined);
	// The configured href the redirect was assigned for.
	#redirectHref: string | undefined;

	// A session the peer sent GOAWAY on or we left, serving its groups in flight while the
	// replacement dials. Retired when it closes, at its handover cap, once it carries nothing and
	// its replacement has synced, or when the sequence ends.
	#draining: Draining | undefined;

	// Sessions this loop ended that are still draining, each until its close settles.
	#ending = new Map<Session, Promise<void>>();
	// Sessions whose peer finished announcing, still delivering what they owe until they close.
	// Not in #ending: only the loop's close ends one gracefully, moving it there.
	#lingering = new Set<Session>();

	// The current run of migrations. A redirect back to an endpoint that already sent us away is
	// a loop, however healthy each session looked. Reset when a session ends without a GOAWAY,
	// outlives the capped delay, or a new sequence starts.
	#redirects = new Redirects();

	#dialing = false;

	// The current wait between attempts, doubling per failure; undefined until the first one.
	#delay: Duration | undefined;
	// When the retry window expires, or null when it never does; undefined until the first dial.
	#deadline: Instant | null | undefined;

	// The configured href of the current retry sequence, undefined while none runs. One that gave
	// up survives a page hide/show, so resume does not restart it; a disable, a missing URL, or a
	// new URL ends it.
	#sequence: Sequence | undefined;

	// The configured href a session's peer accepted the credential of or drained with a GOAWAY,
	// or a moq-lite-03/04 session stayed up past the healthy bar for. Until it matches, a failed
	// attempt or a closed session gives up rather than retrying, unless the peer is busy. Kept across a page hide/show and a disable/re-enable, which
	// resume a URL that worked.
	#establishedHref: string | undefined;

	#tick = new Signal(0);
	// Wakes a pending retry backoff timer early (e.g. on browser `online` or becoming visible).
	#wake: (() => void) | undefined;

	// Set by `handover()` until the live session hands over; see there.
	#handover = new Signal(false);
	// Bumped as each predecessor retires, which a handover held for it waits on.
	#retired = new Signal(0);

	// True after the browser freezes or hides the page until it visibly resumes.
	#suspended = new Signal(false);
	// Watches the page for #suspended, outliving the loop until the sessions it ended settle.
	#suspension = new Effect();

	// Use the serialized URL as the reactive connection key. URL objects use identity
	// equality, but replacing one with an equivalent instance should not reconnect.
	#url: Getter<string | undefined>;
	constructor(props?: ReloadProps) {
		if (props && "discovery" in props) throw new TypeError(DISCOVERY_REMOVED);
		this.url = Signal.from(props?.url);
		this.enabled = Signal.from(props?.enabled ?? true);
		const tokens = props?.tokens ?? [];
		this.#dials = tokens instanceof Dials ? tokens : undefined;
		this.tokens = Signal.from(tokens instanceof Dials ? [] : tokens);
		if (props?.url instanceof URL) {
			const hasTokens =
				tokens instanceof Dials || (tokens instanceof Signal ? tokens.peek().length > 0 : tokens.length > 0);
			rejectCallerJwtTokens(props.url, props.websocket, hasTokens);
		}
		this.#verdict = new Verdict(this.#dials ? undefined : this.tokens, this.auth);
		this.redirect = this.#redirect;
		// Resolved and validated once here rather than by every attempt.
		this.#pacing = pacing(props?.backoff ?? {});
		this.#goaway = {
			redirect: props?.goaway?.redirect ?? "same-host",
			handover: props?.goaway?.handover ?? DEFAULT_HANDOVER,
		};
		this.#timeout = connectTimeout(props?.timeout);
		checkCost(props?.cost);
		// Copied, so editing the caller's object later changes neither the pins a dial presents nor
		// the redirect guard judging the sessions they opened.
		const given = props?.webtransport;
		const webtransport = given && { ...given, serverCertificateHashes: given.serverCertificateHashes?.slice() };
		this.#pinned =
			!!webtransport &&
			((webtransport.serverCertificateHashes?.length ?? 0) > 0 || webtransport.serverCertificate !== undefined);
		this.#dial = {
			urlAuth: props?.urlAuth,
			versions: normalizeVersions(props),
			webtransport,
			websocket: props?.websocket,
			publish: props?.publish,
			consume: props?.consume,
			cost: props?.cost,
		};

		// The consume origin's announcement streams are not synced while no session is there to
		// deliver an initial set, so an empty table before the first connect, or during a
		// reconnect, never reads as nothing being announced. The next session takes its own
		// hold before this one is released. Taken now rather than in the effect, which runs
		// a microtask later, after a watcher created alongside would already have synced.
		if (props?.consume) {
			const consume = wireOf(props.consume);
			let hold = this.enabled.peek() ? consume.snapshot(Path.empty(), "offline") : undefined;
			// A serving session whose peer leaves retracts its routes before it closes, as a server
			// closing a lite-07 session resets its Announce Stream first: that says nothing of
			// whether their origin ended them, so hold from the departure until another session
			// serves or the loop stops.
			let departed: { from: Session; release: Dispose } | undefined;
			this.#signals.run((effect) => {
				const serving = effect.get(this.established);
				if (effect.get(this.enabled) && !serving) {
					hold ??= consume.snapshot(Path.empty(), "offline");
				} else {
					hold?.();
					hold = undefined;
				}
				// After the hold above, so the listings never sync between the two.
				if (departed && departed.from !== serving) {
					departed.release();
					departed = undefined;
				}
				if (!serving) return;
				const unleave = wireOf(serving).onPeerLeaving(() => {
					departed ??= { from: serving, release: consume.snapshot(Path.empty(), "offline") };
				});
				effect.cleanup(unleave);
			});
			this.#signals.cleanup(() => {
				hold?.();
				departed?.release();
			});
		}

		this.error = this.#error;
		this.failure = this.#failure;

		const win = globalThis.window;
		const doc = globalThis.document;
		if (typeof win !== "undefined" && typeof doc !== "undefined") {
			this.#suspension.event(win, "pagehide", () => this.#suspended.set(true));
			this.#suspension.event(win, "pageshow", () => {
				// The first load is no return. A restored page also turns visible, which retries too.
				if (!this.#suspended.peek()) return;
				this.#suspended.set(false);
				this.#returned();
			});
			// Mobile browsers freeze backgrounded tabs via Page Lifecycle `freeze` / `resume`
			// rather than `pagehide` / `pageshow`. `resume` fires while transitioning from frozen
			// to hidden (`doc.hidden` is still true), followed by `visibilitychange` when visible,
			// so only resume once visible; a tab unfrozen briefly in the background stays suspended.
			this.#suspension.event(doc, "freeze", () => this.#suspended.set(true));
			const resume = () => {
				if (doc.hidden) return;
				this.#suspended.set(false);
				this.#wake?.();
				this.#returned();
			};
			this.#suspension.event(doc, "resume", resume);
			this.#suspension.event(doc, "visibilitychange", resume);
			// Chromium can report the same recovery through Network Information before
			// window's online event. Don't cancel the replacement we just started.
			const nav = globalThis.navigator as BrowserNavigator | undefined;
			const network = nav?.connection;
			let type = network?.type;
			let offline = nav?.onLine === false || type === "none";
			let recovered = false;
			this.#signals.event(win, "online", () => {
				offline = false;
				type = network?.type;
				if (!recovered) this.#networkChanged();
				recovered = false;
				this.#returned();
			});
			this.#signals.event(win, "offline", () => {
				offline = true;
				recovered = false;
			});
			if (typeof network?.addEventListener === "function") {
				this.#signals.event(network, "change", () => {
					const next = network.type;
					if (nav?.onLine === false || next === "none") {
						offline = true;
						recovered = false;
						return;
					}
					// Only a change of interface or a return online counts. Throughput,
					// RTT and effectiveType can all change on the same path.
					if (offline || (next !== undefined && next !== type)) {
						this.#networkChanged();
						recovered = true;
					}
					offline = false;
					type = next;
				});
			}
			// Nothing would run to finish a drain begun before the page went away either.
			this.#suspension.run((effect) => {
				if (!effect.get(this.#suspended)) return;
				for (const connection of this.#ending.keys()) connection.abort();
				this.#ending.clear();
				this.#abortLingering();
			});
		}

		this.probe = new Follow(this.#probeSource);
		this.#signals.run((effect) => {
			effect.set(this.#probeSource, effect.get(this.established)?.probe, undefined);
		});

		this.allocator = new Allocator(this.#estimate);
		this.#signals.cleanup(() => this.allocator.close());

		// Lazy: the registry observes the estimate only while a viewer is live, and only
		// that observation requests PROBE from the current session.
		this.viewers = new Viewers(new Derived([this.probe], (probe) => probe?.estimatedRecvRate));
		this.#signals.cleanup(() => this.viewers.close());

		// Share the allocator's poll with report readers. Skip an overlapping request, and
		// clear the sample when the session changes or the last consumer leaves.
		this.#signals.run((effect) => {
			effect.set(this.#estimate, undefined);
			effect.set(this.#sample, undefined);
			if (!effect.get(reserved(this.allocator)) && !effect.get(this.#sample.wanted)) return;
			const connection = effect.get(this.established);
			if (!connection || !sampling(connection)) return;

			// The queue belongs to one session's path, so each session starts its own.
			const budget = new Budget();
			let pending = false;
			const sample = async () => {
				if (pending) return;
				pending = true;
				try {
					const at = now();
					const read = await effect.race([Promise.all([connection.stats(), egress(connection)])]);
					if (read) {
						const [stats, owed] = read;
						const { estimatedSendRate: estimate, rtt } = stats;
						this.#sample.set({ ...stats, at });
						if (estimate === undefined) {
							this.#estimate.set(undefined);
							return;
						}
						this.#estimate.set(budget.next({ at, estimate, rtt, egress: owed }));
						const { limit } = budget;
						if (limit !== undefined && owed) cut(this.allocator, { limit, tracks: owed.tracks });
					}
				} finally {
					pending = false;
				}
			};

			void sample();
			// One page-wide ticker samples every connection in the same wakeup.
			effect.cleanup(tick(() => void sample()));
		});

		// The live session holds the current tokens on AUTH; a dial picks them up itself.
		this.#signals.run((effect) => {
			const tokens = effect.get(this.tokens);
			// Before the held tokens change, so a token the set kept is judged by what it was.
			this.#verdict.refresh();
			// A signed set belongs to its own dial: another session presenting it would spend it.
			if (this.#dials) return;
			const connection = effect.get(this.established);
			if (!connection) return;
			heldOf(connection)?.update(tokens, true);
		});

		this.#url = this.#signals.computed((effect) => effect.get(this.url)?.href);
		this.#signals.run(this.#connect.bind(this));
	}

	#connect(effect: Effect): void {
		// Will retry when the tick changes.
		effect.get(this.#tick);

		const href = effect.get(this.enabled) ? effect.get(this.#url) : undefined;
		// What a lingering session still owes went to the relay the configured URL named. Once the
		// URL changes or goes, nothing should reach that relay, such as a broadcast started after.
		if (!href || href !== this.#sequence?.href) this.#abortLingering();
		if (!href) {
			this.#resetSequence(undefined);
			this.#redirect.set(undefined);
			this.#error.set(undefined);
			return;
		}

		// Hide/freeze pauses an in-flight sequence without recovering from give-up.
		const suspended = effect.get(this.#suspended);
		if (suspended) {
			this.#resetSequence(this.#sequence?.state === "stopped" ? this.#sequence : undefined);
			return;
		}
		const url = new URL(href);

		if (this.#sequence?.href !== href) {
			this.#resetSequence({ state: "running", href });
			// A redirect was assigned for another URL; this one starts from itself. A page
			// hide/show resumes the same URL, so it keeps the assignment.
			if (this.#redirectHref !== href) this.#redirect.set(undefined);
			this.#error.set(undefined);
		} else if (this.#sequence.state === "stopped") {
			return;
		}

		// This run's teardown, handed to connect() so a rerun cancels the attempt in flight.
		const signal = effect.abort;

		// The session this run serves, ended with the run. A drained one leaves this slot
		// for #draining, which outlives the run.
		let current: Live | undefined;
		effect.cleanup(() => {
			if (current) {
				// A session torn down while live, as on a page hide, may already have earned it.
				if (this.#established(current)) this.#establishedHref = href;
				this.#end(current.connection);
				if (this.established.peek() === current.connection) this.#serve(undefined);
				current = undefined;
			}
			this.#setDialing(false);
		});

		effect.spawn(async () => {
			let reached: Reached | undefined;
			// Whether the last failure was a dial to a GOAWAY redirect's target.
			let redirectFailed = false;

			try {
				// The WebTransport session a probe opened, which the next dial finishes its MoQ
				// handshake over instead of racing.
				// Loops only to migrate: a GOAWAY off a healthy session dials its replacement
				// straight away, with no backoff.
				for (;;) {
					const dialing = this.#redirect.peek() ?? url;
					if (this.#redirect.peek() === undefined) {
						rejectCallerJwtTokens(
							url,
							this.#dial.websocket,
							this.#dials !== undefined || this.tokens.peek().length > 0,
						);
					}
					// The retry window counts from the first dial of a run, so a dial that hangs
					// spends it too.
					this.#deadline ??= this.#window(now());

					this.#setDialing(true);
					this.#verdict.dialing();
					let connection: Session;
					const reusing = reached;
					reached = undefined;
					// A dial signing now takes the latest tokens: it is the successor any handover
					// asked so far wanted, as Rust's `dial` has it. Calls during it still queue.
					if (!reusing) this.#handover.set(false);
					try {
						// Reject before signing, treating an undialable redirect like any failed dial.
						checkWebSocket(dialing, this.#dial.websocket);
						// A probe's dial already holds the tokens it signed.
						const signed = reusing
							? { tokens: reusing.tokens, left: this.#timeout }
							: await this.#credentials(dialing, signal, this.#failure.peek());
						if (signal.aborted) {
							// A teardown that closed the dials is no refusal.
							reusing?.transport.close();
							return;
						}
						if ("refused" in signed) {
							this.#setDialing(false);
							console.warn("dial refused by its signer:", signed.refused);
							// A voluntary handover can retry while the old session serves.
							// A required dial, including a peer's GOAWAY, still stops.
							const previous = this.established.peek();
							if (previous && previous.draining.peek() === undefined) {
								this.#retry(effect, undefined, signed.refused);
							} else {
								this.#giveUp(signed.refused, "manual");
							}
							return;
						}
						// A probe's dial signed its own set too, which `answered()` judges from here.
						if (this.#dials) {
							this.#verdict.signed(signed.tokens);
							this.tokens.set(signed.tokens);
						}
						const websocket = this.#dial.websocket;
						connection = await establish(
							{
								...this.#dial,
								url: dialing,
								tokens: signed.tokens,
								// A redirect names the relay; a fallback URL pinned for the old one does not follow.
								websocket:
									this.#redirect.peek() && websocket ? { ...websocket, url: undefined } : websocket,
								timeout: signed.left,
								auth: this.auth,
								viewers: this.viewers,
								allocator: this.allocator,
								signal,
							},
							reusing,
							// A signed set is presented once, in SETUP: its requests carry nothing.
							this.#dials !== undefined,
						);
					} catch (err) {
						this.#setDialing(false);
						// A failed or unsigned dial to a redirect's target falls back to the URL.
						redirectFailed = this.#redirect.peek() !== undefined;
						// The peer refused the credential this dial carried, which answers it.
						const refused = refusedCredential(err);
						if (refused !== undefined) this.#verdict.refused(refused, error(err));
						throw err;
					}

					// Hand the connection to the effect. One that lands after this run is over never
					// served anything, so there is nothing to drain.
					if (signal.aborted) {
						connection.abort();
						return;
					}
					const connected = now();
					const live = { connection, connected };
					current = live;
					this.#verdict.connected(connection);

					// Serve only once the session is established: the peer accepted its credential or
					// drained it with a GOAWAY. On a version that never answers (moq-lite-03/04),
					// staying up past the healthy bar is the only sign, so it counts there alone.
					// Until then it may still be a refusal, which never reads as connected. A close
					// first is handled below.
					const auth = wireOf(connection).auth;
					const bar = this.#pacing.healthy;
					const acceptance = auth.accepted;
					if (!acceptance.peek()) {
						const waiting = new AbortController();
						const waits: unknown[] = [Signal.race(acceptance), connection.closed, connection.draining];
						if (auth.silent) waits.push(sleep(bar, { signal: waiting.signal }).catch(() => {}));
						await effect.race(waits).finally(() => waiting.abort());
						if (signal.aborted) return;
					}
					if (this.#established(live)) {
						// The replacement serves now; a predecessor keeps draining its groups in flight,
						// from here for its handover window.
						this.#serve(connection);
						const draining = this.#draining;
						if (draining) {
							draining.window.start();
							this.#retireSynced(draining, connection);
						}
						this.#failure.set(undefined);
					}
					this.#setDialing(false);

					// A cancelled effect resolves undefined, so the sentinel tells the session
					// closing (null for clean, an Error otherwise) apart from this run being
					// torn down. Anything else is the peer's GOAWAY, its finished Announce Stream,
					// or WebTransport reachable again under a session on the WebSocket fallback.
					const probing = new AbortController();
					const probe = this.#probe(connection, dialing, probing.signal);
					// A peer that finishes its Announce Stream while the session stays up has nothing
					// more to announce on it: the loop retries as for any close, and the departure
					// hold keeps the consume origin's listings unsynced until a replacement serves.
					const finished = Promise.withResolvers<typeof Finished>();
					const unleave = wireOf(connection).onPeerLeaving((clean) => {
						if (clean) finished.resolve(Finished);
					});
					const asked = this.#asked(probing.signal);
					const first = await effect
						.race([connection.closed, connection.draining, probe, finished.promise, asked])
						.finally(() => {
							probing.abort();
							unleave();
						});
					// The peer's GOAWAY wins over a probe that got through, an Announce Stream it
					// finished, or a handover asked for, in the same turn, so its redirect is never lost.
					const drain = connection.draining.peek();
					const yields = first instanceof Reached || first === Finished || first === HANDOVER;
					const raced = yields && drain !== undefined ? drain : first;
					// A probe the race did not take still holds an open WebTransport session.
					void probe.then((left) => {
						if (left !== raced) left.transport.close();
					});
					if (raced === undefined) return;
					let ended: Goaway | Error | null;
					let handing = false;
					if (raced instanceof Reached) {
						// Leaving the fallback is a GOAWAY of our own: the session drains as the
						// predecessor while the replacement finishes its handshake over the probe.
						console.info("WebTransport reachable again; leaving the WebSocket fallback");
						wireOf(connection).leave();
						reached = raced;
						ended = { uri: "" };
					} else if (raced === HANDOVER) {
						// So is a handover, whose replacement dials afresh.
						console.info("handing the session over");
						this.#handover.set(false);
						wireOf(connection).leave();
						handing = true;
						ended = { uri: "" };
					} else if (raced === Finished) {
						console.info("peer finished announcing; reconnecting");
						this.#linger(connection);
						ended = null;
					} else {
						ended = raced;
					}
					if (this.#established(live)) this.#establishedHref = href;
					if (ended === null || ended instanceof Error) {
						// Until a session was established, a close stops the URL as a failed attempt
						// does: it is how a relay refuses a live session before accepting its credential.
						// Only a busy relay, which judged no credential, is retried.
						if (this.#establishedHref !== href && !busy(ended)) {
							console.warn(`connection closed, not retrying: ${ended ? reason(ended) : "no error"}`);
							current = undefined;
							this.#serve(undefined);
							this.#giveUp(ended ?? new Error("connection closed"), "page");
							return;
						}
						console.warn(`connection closed, reconnecting: ${ended ? reason(ended) : "no error"}`);
						this.#redirects.reset();
						current = undefined;
						// A predecessor still draining serves again, so this is no outage.
						if (this.established.peek() === connection) {
							this.#draining?.window.stop();
							this.#serve(this.#draining?.connection);
						}
						this.#applyPending();
						this.#retry(effect, live, ended ?? undefined);
						return;
					}

					current = undefined;
					// A pinned WebSocket URL can win the race against the primary. Judge the
					// redirect against that endpoint, not the primary we never reached.
					const socket = this.#redirect.peek() ? undefined : fallbackUrl(this.#dial.websocket);
					const at = dialed(dialing, connection.transport, socket);
					const before = this.#redirect.peek();
					if (!this.#migrate(connection, at, ended, reached !== undefined || handing)) {
						reached?.transport.close();
						return;
					}
					// Moving off the fallback is no peer's redirect or restart, and the probe
					// backoff already paces it, so its replacement dials at once. A fallback that
					// served past the healthy bar still earns the healthy reset.
					if (reached || handing) {
						this.#follow(connection, at, pinnedTransport(connection.transport, this.#pinned), href);
						if (handing && !this.#healthy(connected)) {
							// Handing over again and again cannot spin the dials: leaving a session
							// younger than the healthy bar waits out the backoff first.
							this.#restart(effect);
							return;
						}
						this.#recover(live);
						continue;
					}
					const after = this.#redirect.peek();

					// Two peers that each hold a session past the healthy bar can still bounce us between
					// them forever. Returning to an endpoint that already sent us elsewhere in this
					// run of migrations escalates the backoff, which never resets mid-loop, so the
					// retry window still applies. A one-way rolling restart never revisits one, and
					// a GOAWAY back to the same place is a restart, not a move, so it never counts.
					// A session that outlived the capped delay already redials no faster than the
					// backoff would allow, so it starts a new run: rolling restarts days apart
					// never add up to a loop.
					const { settled, healthy } = this.#pacing;
					const lived = now().since(connected);
					if (lived.ge(settled)) this.#redirects.reset();
					// Only a redirect this GOAWAY named is a move. An empty or ignored one reconnects
					// in place, even when that reruns the race a WebSocket fallback won.
					const from = destination(at);
					const to = after && after !== before ? destination(after) : from;
					if (to !== from && this.#redirects.move(from, to)) {
						this.#retry(effect, undefined, new Error("redirect loop"));
						return;
					}

					// A healthy session's handover is not a failure. One redirected sooner still
					// migrates, but through the backoff, so two peers bouncing us between them
					// escalate to the capped delay. An empty URI is a peer restarting, which drains
					// each new session until it goes; every one serves, so that is no failure either.
					if (lived.lt(healthy)) {
						if (ended.uri === "") this.#restart(effect);
						else this.#retry(effect, live, new Error("peer redirected immediately"));
						return;
					}
					this.#recover(live);
				}
			} catch (err) {
				if (signal.aborted) return;
				if (err instanceof TypeError && err.message === CALLER_JWT_TOKENS_ERROR) {
					reached?.transport.close();
					this.#giveUp(err, "never");
					return;
				}

				// An ended auth handle refuses every later session, so no retry can recover.
				const closed = ended(this.auth);
				if (closed) {
					console.warn("auth ended, not retrying:", closed);
					this.#giveUp(closed, "never");
					return;
				}

				// Attempts fail fast until a session was established: a URL whose peer never accepted
				// one is more likely misconfigured than restarting, and only the app can fix that.
				const action = afterDial(this.#establishedHref === href, redirectFailed, err);
				if (action === "stop") {
					console.warn("connection failed, not retrying:", err);
					this.#giveUp(error(err), "page");
					return;
				}

				console.warn("connection error:", err);
				// A redirect target that no longer answers is dropped: the redial returns to the
				// configured URL, which may still answer. Rust's Reconnect follows the same rule.
				if (action === "fallback") this.#redirect.set(undefined);
				this.#retry(effect, current, err);
			}
		});
	}

	/**
	 * The tokens for a dial to `dialing` and the connect timeout they leave it, or the app's
	 * refusal. {@link Dials} signing spends the timeout, so a stuck signer fails like a slow dial:
	 * rejects with `ConnectTimeout` once it passes unanswered, or with the teardown once `signal`
	 * aborts. Without them, the current {@link tokens} and the whole timeout.
	 */
	async #credentials(dialing: URL, signal: AbortSignal, failure: Error | undefined): Promise<Signed> {
		const limit = this.#timeout;
		if (!this.#dials) return { tokens: this.tokens.peek(), left: limit };
		const started = now();
		const timer = new AbortController();
		const disarm = limit === null ? () => {} : after(limit, () => timer.abort(new ConnectTimeout(limit)));
		try {
			const answer = await this.#dials.request(dialing, AbortSignal.any([signal, timer.signal]), failure);
			if ("refused" in answer) return answer;
			if (limit === null) return { tokens: answer.tokens, left: null };
			// Zero is refused as a timeout, so a dial with no time left times out here instead.
			const left = limit.saturatingSub(now().since(started));
			if (left.isZero()) throw new ConnectTimeout(limit);
			return { tokens: answer.tokens, left };
		} finally {
			disarm();
		}
	}

	/**
	 * Resolve with the WebTransport session that reaches `dialing` while `connection` runs on the
	 * WebSocket fallback, probing on a jittered backoff from {@link PROBE_INITIAL} up to {@link PROBE_MAX}.
	 * Never resolves for a session on another transport, where WebTransport is unsupported, or
	 * once `signal` aborts.
	 */
	async #probe(connection: Session, dialing: URL, signal: AbortSignal): Promise<Reached> {
		const never = new Promise<never>(() => {});
		if (connection.transport !== "websocket" || !webTransportDialedFor(dialing, this.#dial.webtransport))
			return never;
		try {
			for (let delay = PROBE_INITIAL; ; delay = delay.mul(2).min(PROBE_MAX)) {
				await sleep(delay.mul(0.5 + Math.random() / 2), { signal });
				// Leaving this session would cut short one still draining, so it finishes first.
				while (this.#draining) await untilAborted(this.#retired.changed(), signal);
				// Tokens set since this session was dialed can't join its caller URL's `jwt` on a new
				// dial. It serves on without the probe, which resumes once they are cleared.
				const hasTokens = this.#dials !== undefined || this.tokens.peek().length > 0;
				if (
					this.#redirect.peek() === undefined &&
					callerJwtConflicts(dialing, this.#dial.websocket, hasTokens)
				) {
					console.warn("skipping a probe:", CALLER_JWT_TOKENS_ERROR);
					continue;
				}
				let signed: Signed;
				try {
					// The serving session is fine, so the probe reports no failure.
					signed = await this.#credentials(dialing, signal, undefined);
				} catch (err) {
					if (signal.aborted) throw err;
					console.warn("a probe's tokens timed out:", err);
					continue;
				}
				if ("refused" in signed) {
					console.warn("a probe's dial was refused by its signer:", signed.refused);
					continue;
				}
				const props = {
					...this.#dial,
					tokens: signed.tokens,
					websocket: this.#redirect.peek() ? undefined : this.#dial.websocket,
					timeout: signed.left,
				};
				const reached = await reachable(dialing, props, signal);
				if (reached) return reached;
			}
		} catch {
			// The sleep rejects once the session ends.
			return never;
		}
	}

	/**
	 * Act on the peer's GOAWAY for `connection`, which was dialed at `dialing`: resolve where
	 * to go next and leave the old session serving until it drains. Returns false when the
	 * redirect is refused, which ends the sequence rather than redialing.
	 */
	#migrate(connection: Session, dialing: URL, drain: Goaway, ours = false): boolean {
		// The pin is a WebTransport option. A WebSocket that won the race never used it.
		const pinned = pinnedTransport(connection.transport, this.#pinned);

		let next: URL | undefined;
		try {
			next = target(this.#goaway.redirect, drain.uri, dialing, pinned);
		} catch (err) {
			// The peer is leaving and named somewhere we won't go: redialing the old address
			// would ignore it, so stop here.
			console.warn("GOAWAY redirect refused:", err);
			this.#end(connection);
			this.#serve(undefined);
			this.#giveUp(error(err), "never");
			return false;
		}

		// Only an accepted redirect replaces the URL; an empty one keeps it.
		if (next) {
			this.#redirect.set(next);
			this.#redirectHref = this.#sequence?.href;
		}

		if (!ours) console.info("GOAWAY received; migrating");
		// A newer GOAWAY retires an older predecessor rather than serving from two.
		this.#endDraining();
		// The window runs only while a replacement serves, no longer than the deadline the peer
		// named. Until then only the peer ends the session, by closing it: a slow dial must not
		// leave nothing serving. It caps the session's close even once the loop retired it.
		const drained = now();
		let disarm = () => {};
		const start = () => {
			const left = drain.timeout?.saturatingSub(now().since(drained));
			const window = this.#goaway.handover;
			disarm = after(left ? window.min(left) : window, () => {
				if (this.#retire(draining)) console.warn("old session did not drain in time; closing");
				connection.abort();
			});
		};
		const draining: Draining = { connection, window: { start, stop: () => disarm() } };
		this.#draining = draining;
		void connection.closed.then(() => {
			disarm();
			this.#retire(draining);
		});
		return true;
	}

	/**
	 * Follow a redirect the peer of `connection`, a session we left, sends while it drains:
	 * whenever nothing else serves, the next dial goes where the peer named, and a dial still
	 * headed for the leaving peer starts over. A restart in place or a refused redirect is
	 * ignored, since we are already leaving. No loop scoring:
	 * the probe's backoff or the handover's pacing paces the sessions we leave.
	 */
	#follow(connection: Session, dialing: URL, pinned: boolean, href: string): void {
		void connection.draining.then((drain) => {
			// The peer accepted the fallback session and asked us to move, so its GOAWAY establishes
			// the URL as one off the live session does, while the sequence still targets it.
			const sequence = this.#sequence;
			if (sequence?.state === "running" && sequence.href === href) this.#establishedHref = href;
			let next: URL | undefined;
			try {
				next = target(this.#goaway.redirect, drain.uri, dialing, pinned);
			} catch {
				return;
			}
			// Dropped once the session retires.
			const draining = this.#draining;
			if (!next || draining?.connection !== connection) return;
			draining.next = next;
			this.#applyPending();
		});
	}

	/**
	 * Follow the redirect of a session we left once that session is the one serving, which a
	 * replacement that closes hands back to.
	 */
	#applyPending(): void {
		const draining = this.#draining;
		if (!draining?.next || this.established.peek() !== draining.connection) return;
		console.info("draining predecessor's peer redirected; following");
		this.#redirect.set(draining.next);
		draining.next = undefined;
		this.#redirectHref = this.#sequence?.href;
		// A backoff still paces the next dial, which now goes to the new target.
		if (this.#dialing) this.#tick.update((prev) => prev + 1);
	}

	/**
	 * End a session this loop is done with. Its groups in flight finish within the close
	 * deadline, unless the page is going away: nothing would run to finish them, and an abort
	 * closes the transport now rather than leaving the browser to sever it.
	 */
	#end(connection: Session): void {
		if (this.#suspended.peek()) {
			connection.abort();
			return;
		}
		// A served live track never finishes, so the deadline aborting the rest is the usual end.
		const ending = connection.close().catch(() => {});
		this.#ending.set(connection, ending);
		void ending.then(() => this.#ending.delete(connection));
	}

	/**
	 * Stop serving `connection`, whose peer finished announcing while it stays up, but let it
	 * deliver what it still owes: a publisher closing gracefully finishes its Announce Stream
	 * before its last groups. Our GOAWAY frees the auth handle to back the replacement. The
	 * session ends once the peer closes it, at the handover cap, when the configured URL changes
	 * or goes, or with the loop, which closes it gracefully.
	 */
	#linger(connection: Session): void {
		wireOf(connection).leave();
		this.#lingering.add(connection);
		const disarm = after(this.#goaway.handover, () => connection.abort());
		void Promise.resolve(connection.closed).then(() => {
			disarm();
			this.#lingering.delete(connection);
		});
	}

	/** Abort every lingering session, for a relay the loop no longer targets or a page going away. */
	#abortLingering(): void {
		for (const connection of this.#lingering) connection.abort();
		this.#lingering.clear();
	}

	/** Serve `connection`, or nothing. */
	#serve(connection: Session | undefined): void {
		this.established.set(connection);
		this.#report();
	}

	#setDialing(dialing: boolean): void {
		this.#dialing = dialing;
		this.#report();
	}

	// On a confirmed interface change, don't wait for the previous interface's drain window.
	#networkChanged(): void {
		if (this.#suspended.peek()) return;
		if (this.#draining && this.#draining.connection !== this.established.peek()) this.#endDraining();
		this.redial();
	}

	/** Refresh a running connection, preserving its retry deadline. See Connection.redial. */
	redial(): void {
		if (this.#closed.peek() !== undefined || this.#suspended.peek() || ended(this.auth)) return;
		if (!this.enabled.peek() || !this.url.peek() || this.#sequence?.state !== "running") return;
		if (this.#wake) {
			this.#delay = undefined;
			this.#wake();
		} else if (this.#dialing) {
			if (this.#deadline !== undefined && this.#deadline !== null && now().ge(this.#deadline)) return;
			this.#delay = undefined;
			this.#tick.update((prev) => prev + 1);
		} else if (this.established.peek()) {
			this.handover();
		}
	}

	// The one derivation of status: serving, else dialing, else neither. A drained predecessor
	// serves until it retires, so its replacement's dial reads as connected.
	#report(): void {
		this.status.set(this.established.peek() ? "connected" : this.#dialing ? "connecting" : "disconnected");
	}

	/**
	 * End `draining` once it carries nothing and `successor`, which serves now, has delivered its
	 * initial announcements: every reader has moved, and nothing unsubscribed reads as ended. Its
	 * handover window still bounds the wait, and is all that ends one which announced a broadcast
	 * (quest/0.24/handover-outbound-announce-sync.md).
	 */
	#retireSynced(draining: Draining, successor: Session): void {
		draining.unsettle?.();
		const check = () => {
			// A successor that closed hands serving back, so only one still serving retires it. Its
			// close settles before the reconnect loop hands serving back, so it is read too.
			if (this.#draining !== draining || this.established.peek() !== successor) return;
			if (successor.closed.peek() !== undefined) return;
			if (!wireOf(draining.connection).work.zero.peek() || !wireOf(successor).announcing.zero.peek()) return;
			console.debug("old session carries nothing and its replacement has synced; closing");
			this.#endDraining();
		};
		const stops = [
			wireOf(draining.connection).work.zero.subscribe(check),
			wireOf(successor).announcing.zero.subscribe(check),
		];
		draining.unsettle = () => {
			for (const stop of stops) stop();
		};
		check();
	}

	/** Stop serving from `draining` if it still does, returning whether it did. */
	#retire(draining: Draining): boolean {
		if (this.#draining !== draining) return false;
		this.#draining = undefined;
		draining.unsettle?.();
		this.#retired.update((count) => count + 1);
		// If nothing replaced it yet, nothing is serving.
		if (this.established.peek() === draining.connection) this.#serve(undefined);
		return true;
	}

	/** Stop serving from the drained predecessor, if any, and end it. */
	#endDraining(): void {
		const draining = this.#draining;
		if (draining && this.#retire(draining)) this.#end(draining.connection);
	}

	// A GOAWAY also proves the peer accepted this session. Only silent versions
	// (moq-lite-03/04) can establish by staying up without a credential answer.
	#established({ connection, connected }: Live): boolean {
		const auth = wireOf(connection).auth;
		return (
			auth.accepted.peek() ||
			connection.draining.peek() !== undefined ||
			(auth.silent && this.#healthy(connected))
		);
	}

	#healthy(connected: Instant): boolean {
		return now().since(connected).ge(this.#pacing.healthy);
	}

	// A slow refusal can outlive the healthy bar without ever establishing the session.
	#recover(live: Live | undefined): void {
		if (!live || !this.#healthy(live.connected) || !this.#established(live)) return;
		this.#delay = undefined;
		this.#deadline = undefined;
	}

	// When a retry window starting `at` expires.
	#window(at: Instant): Instant | null {
		const { timeout } = this.#pacing;
		return timeout === null ? null : at.saturatingAdd(timeout);
	}

	/**
	 * Wait out the backoff after a restarting peer drained a session short of the healthy bar.
	 * The delay escalates, so the redials cannot hammer it, but the wait never spends the retry
	 * window: the window restarts once the wait is over.
	 */
	#restart(effect: Effect): void {
		const wait = this.#backoff();
		const tick = this.#tick.peek() + 1;
		this.#waitOut(effect, wait, () => {
			this.#deadline = undefined;
			this.#tick.update((prev) => Math.max(prev, tick));
		});
	}

	// Run `due` once `wait` passes, or `woken` once an early wake (`online`, the page becoming
	// visible) cuts the wait short: whichever comes first, once, and neither after this run
	// tears down.
	#waitOut(effect: Effect, wait: Duration, due: () => void, woken: () => void = due): void {
		const claim = (fire: () => void) => () => {
			if (this.#wake !== wake) return;
			this.#wake = undefined;
			fire();
		};
		const wake = claim(woken);
		this.#wake = wake;
		effect.cleanup(() => {
			if (this.#wake === wake) this.#wake = undefined;
		});
		effect.timer(claim(due), wait);
	}

	// The jittered wait before the next attempt, escalating the delay for the one after: between a
	// quarter of the delay and all of it, so a fleet of tabs knocked offline together doesn't
	// bunch its redials into the short default delay.
	#backoff(): Duration {
		// Pace the next dial, including any change of scheme after a GOAWAY or failed redirect.
		const dialing = this.#redirect.peek() ?? this.url.peek();
		const slow =
			hiddenOrOffline() && dialing !== undefined && webTransportDialedFor(dialing, this.#dial.webtransport);
		const limit = this.#pacing.limit(slow);
		const current = this.#delay ?? this.#pacing.initial;
		const bounded = limit === null ? current : current.min(limit);
		const wait = bounded.mul(0.25 + Math.random() * 0.75);
		this.#delay = this.#pacing.next(bounded, slow);
		return wait;
	}

	/**
	 * Schedule the next connect attempt after the current backoff, or stop once the retry window
	 * has expired. Only the session that ended can earn a fresh window.
	 */
	#retry(effect: Effect, live: Live | undefined, cause?: unknown): void {
		this.#failure.set(cause === undefined ? new Error("connection closed") : error(cause));
		this.#recover(live);

		const at = now();
		// A healthy session's end starts the window here.
		this.#deadline ??= this.#window(at);
		const wait = this.#backoff();

		// No attempt starts once the window has passed: a wait that reaches the deadline gives up
		// there instead of dialing, unless an early wake dials before it.
		const deadline = this.#deadline;
		// A graceful close has no error, so report the timeout itself.
		const failure = cause === undefined ? new Error("reconnect timed out") : error(cause);
		const giveUp = () => {
			console.warn("reconnect timed out");
			this.#giveUp(failure, "manual");
		};
		const left = deadline === null ? undefined : deadline.since(at);
		if (left?.isZero()) {
			giveUp();
			return;
		}

		const tick = this.#tick.peek() + 1;
		const dial = () => {
			// Checked again when the wait ends: a timer that fires late, as after the device
			// slept, must not dial past the window.
			if (deadline !== null && now().ge(deadline)) return giveUp();
			this.#tick.update((prev) => Math.max(prev, tick));
		};
		if (left !== undefined && wait.ge(left)) this.#waitOut(effect, left, giveUp, dial);
		else this.#waitOut(effect, wait, dial);
	}

	#giveUp(cause: Error, recovery: Recovery): void {
		this.#verdict.gaveUp(cause);
		this.#error.set(cause);
		const sequence = this.#sequence;
		this.#resetSequence(sequence && { state: "stopped", href: sequence.href, recovery });
	}

	/**
	 * Dial now instead of staying stopped on {@link error} or waiting out the backoff, with a fresh
	 * retry window. A no-op while connected, dialing, suspended, disabled or closed, without a URL,
	 * and after an ended {@link auth} or a refused GOAWAY redirect.
	 */
	retry(): void {
		if (this.#closed.peek() !== undefined || this.#suspended.peek() || ended(this.auth)) return;
		if (!this.enabled.peek() || !this.url.peek() || this.established.peek()) return;
		const sequence = this.#sequence;
		// A running sequence with no backoff to cut short is dialing, or about to.
		if (!sequence || (sequence.state === "running" ? !this.#wake : sequence.recovery === "never")) return;
		this.#error.set(undefined);
		this.#sequence = { state: "running", href: sequence.href };
		this.#delay = undefined;
		this.#deadline = undefined;
		this.#wake = undefined;
		this.#tick.update((prev) => prev + 1);
	}

	// The page came back online or into view: a failed first connection gets one more attempt.
	#returned(): void {
		if (globalThis.document.hidden) return;
		if (this.#sequence?.state === "stopped" && this.#sequence.recovery === "page") this.retry();
	}

	// End the current retry sequence, leaving `next` in its place.
	#resetSequence(next: Sequence | undefined): void {
		this.#sequence = next;
		this.#failure.set(undefined);
		this.#delay = undefined;
		this.#deadline = undefined;
		this.#redirects.reset();
		this.#endDraining();
		// The sequence's first dial signs fresh tokens, which a handover asked for would.
		this.#handover.set(false);
	}

	/**
	 * Move to a fresh session without a gap, such as to present renewed tokens: the live session
	 * serves on as the predecessor while a successor dials. A call during a dial hands over once
	 * that dial's session serves, one while a predecessor drains once it is gone, and calls
	 * coalesce until then. With neither a session serving nor a dial under way, the next dial
	 * takes the latest tokens anyway, so it does nothing. Mirrors Rust's `Reconnect::handover`.
	 *
	 * @internal
	 */
	// quest/0.24/connection-credential-switch.md calls it.
	handover(): void {
		if (this.#closed.peek() !== undefined) return;
		if (!this.#dialing && !this.established.peek()) return;
		this.#handover.set(true);
	}

	// Settles with HANDOVER once `handover()` asks, or never once `signal` aborts.
	// A predecessor still draining holds the call until it is gone, rather than being cut short
	// with readers yet to move, as Rust's `Reconnect::handover` does.
	#asked(signal: AbortSignal): Promise<typeof HANDOVER> {
		return new Promise((resolve) => {
			if (signal.aborted) return;
			const check = () => {
				if (this.#handover.peek() && !this.#draining) resolve(HANDOVER);
			};
			const stops = [this.#handover.subscribe(check), this.#retired.subscribe(check)];
			signal.addEventListener(
				"abort",
				() => {
					for (const stop of stops) stop();
				},
				{ once: true },
			);
			check();
		});
	}

	/**
	 * Resolve once the peer first answers the latest {@link tokens}, like Rust's `Tokens::poll_answered`.
	 * With {@link Dials}, that is the set the latest dial was answered with, none before the first:
	 * read a refusal from the next dial's `failure` instead.
	 *
	 * It covers the tokens the latest set newly presented, or the initial ones before any set:
	 * each is granted in band, or is the connection credential a dial carried and the peer
	 * accepted. A moq-transport request can succeed under the old grant, so a replacement may wait
	 * until redial. A token the set kept, the connection credential included, counts only once the
	 * peer refuses it, and nothing is re-checked after the answer. Rejects with the peer's refusal,
	 * `Unsupported` when a session cannot carry a token in band, the loop's end, or the failure that
	 * stopped it retrying its URL while no session answered, such as a refused first dial. A set replaced
	 * before its answer moves the wait to the new one.
	 */
	answered(): Promise<void> {
		return this.#verdict.answered();
	}

	/**
	 * Watch the peer's verdict on configured `token` and the grant it holds, like Rust's
	 * `Tokens::watch`: while it is in {@link tokens}, the connection credential the latest dial
	 * carried, or a replaced token whose grant is still held. Any other token reads as unanswered
	 * with no grant, and is watched again once a set presents it.
	 *
	 * Unlike {@link answered}, it follows the token past its first verdict: a revocation turns it
	 * into a refusal, and it presents nothing new to the peer.
	 */
	watch(token: string): Getter<TokenStatus> {
		return new Derived([this.#verdict.epoch, revision(this.auth)], () => this.#verdict.status(token));
	}

	/** Stop reconnecting, drain and close the current connection, and settle {@link Reload.closed}. Idempotent. */
	close(abort?: Error) {
		this.#signals.close();
		this.#endDraining();
		for (const connection of this.#lingering) this.#end(connection);
		this.#lingering.clear();
		// No session will present the tokens again, so they end with the loop, once the sessions
		// still draining no longer need their grants or a page hide to cut them short.
		const err = abort ?? new Error("connection closed");
		const done = () => {
			this.auth.abort(err);
			this.#suspension.close();
		};
		if (this.#ending.size === 0) done();
		else void Promise.all(this.#ending.values()).then(done);
		if (this.#closed.peek() === undefined) this.#closed.set(abort ?? null);
	}
}

/**
 * Pump `upstream` into `producer` for the rest of `effect`'s run: its events, then an `offline`
 * for each route still active once it closes or the run ends, so nothing clings to a source
 * that went away. Synced follows the upstream's, and owes those retractions too.
 *
 * @internal
 */
export function pumpAnnounced(effect: Effect, upstream: Announce.WireRoutes, producer: Announce.Producer) {
	// The last event per active route rides along for its retraction.
	const active = new Map<Path.Valid, Announce.Routed>();
	let live = true;
	const retract = () => {
		live = false;
		if (producer.closed.peek() !== undefined || active.size === 0) return;
		// Behind first, so a reader parked on the stream takes these as owed, not as news.
		producer.behind();
		// The source went away, which says nothing of whether the origin ended them.
		for (const entry of active.values()) producer.append({ ...entry, kind: "offline" });
		active.clear();
	};

	// Torn down in reverse: the mirror stops, the retractions land, then the upstream closes,
	// so its closing never reads as synced.
	effect.cleanup(() => upstream.close());
	effect.cleanup(retract);
	// A new upstream owes its own initial set, and the retractions of the one before.
	producer.behind();
	effect.watch(upstream.synced, (synced) => {
		if (!synced) producer.behind();
		else if (upstream.closed.peek() === undefined) producer.synced();
	});

	effect.spawn(async () => {
		try {
			for (;;) {
				const entry = await effect.race([upstream.next()]);
				if (!entry || !live || producer.closed.peek() !== undefined) break;
				if (entry.kind === "end" || entry.kind === "offline") active.delete(entry.prefix);
				else active.set(entry.prefix, entry);
				producer.append(entry);
			}
		} catch {
			// A dropped connection resets the announce stream; the retractions below cover it.
		} finally {
			if (live) {
				// The upstream ended on its own: nothing more comes from it, so once its
				// retractions are read there is nothing left to wait for.
				retract();
				producer.behind();
				producer.synced();
			}
		}
	});
}

/**
 * Where `url` dials, without its userinfo, query, or fragment, where a peer may mint fresh
 * credentials on every redirect, and with its host as the dial reads it. Two URLs that differ
 * only there reach the same place.
 */
function destination(url: URL): string {
	const bare = new URL(parse(url).url);
	bare.username = "";
	bare.password = "";
	bare.search = "";
	bare.hash = "";
	return bare.href;
}

/**
 * A run of GOAWAY redirects, and whether it has revisited an endpoint. The peer picks every
 * hop, so remembering them all would grow without bound. Brent's cycle detection instead keeps
 * one departed endpoint, replaced at doubling intervals, and catches a cycle of any length
 * within a few laps of it. Once caught, the run stays a loop until reset.
 */
export class Redirects {
	#mark: string | undefined;
	#span = 1;
	#hops = 0;
	#loop = false;

	/** Record leaving `from` for a different endpoint `to`, and return whether this run loops. */
	move(from: string, to: string): boolean {
		if (to === this.#mark) this.#loop = true;
		if (++this.#hops === this.#span) {
			this.#mark = from;
			this.#span *= 2;
			this.#hops = 0;
		}
		return this.#loop;
	}

	/** Start a new run. */
	reset(): void {
		this.#mark = undefined;
		this.#span = 1;
		this.#hops = 0;
		this.#loop = false;
	}
}
