import { Duration, type Instant, now, sleep, wall, yieldNow } from "@moq/clock";
import { Derived, type Dispose, type GetPromise, type Getter, Once, race, Signal } from "@moq/signals";
import { RouteCursor } from "./advertisements.ts";
import type { Credential, Grant, Issued, Request, Requests } from "./auth.ts";
import { changes, GrantView, members, Tally } from "./auth_tally.ts";
import type { WebTransportLike } from "./connection/transport.ts";
import { error, ProtocolViolation, SessionCode, SessionError, StreamCode, StreamError } from "./error.ts";
import * as Path from "./path.ts";
import type { Reader, Stream, Writer } from "./stream.ts";
import { MAX_AUTH_STREAMS, Slots } from "./util/limits.ts";
import { decodeUtf8 } from "./util/utf8.ts";

/** Write a grant's prefixes as a count and each one's text, the encoding both wires' AUTH_OK share. @internal */
export async function encodePrefixes(w: Writer, prefixes: Path.Prefixes) {
	await w.u53(prefixes.size);
	for (const prefix of prefixes) {
		const bytes = new TextEncoder().encode(prefix.text);
		await w.u53(bytes.length);
		await w.write(bytes);
	}
}

/** Read a grant's prefixes, refusing any that is a wildcard or not a valid path. @internal */
export async function decodePrefixes(r: Reader): Promise<Path.Prefixes> {
	const count = await r.u53();
	const prefixes: Path.Prefix[] = [];
	for (let i = 0; i < count; i++) {
		const length = await r.u53();
		if (length > Path.MAX_BYTES) throw new ProtocolViolation("AUTH_OK prefix too long");
		prefixes.push(Path.Prefix.parse(decodeUtf8(await r.read(length))));
	}
	// Sort and sweep once, so a peer's count costs n log n whatever its shape.
	return new Path.Prefixes(prefixes);
}

/** Whether two grants allow the same paths and lapse together. */
function grantsEqual(a: Grant | undefined, b: Grant | undefined): boolean {
	if (a === b) return true;
	if (a === undefined || b === undefined) return false;
	const expires =
		a.expires === undefined || b.expires === undefined ? a.expires === b.expires : a.expires.eq(b.expires);
	return a.publish.equals(b.publish) && a.subscribe.equals(b.subscribe) && expires;
}

// Public Prefixes are mutable. Withdrawal must subtract exactly what the tally counted.
function publishGrant(signal: Signal<Grant | undefined>, grant: Grant | undefined) {
	if (grantsEqual(signal.peek(), grant)) return;
	signal.set(
		grant && { ...grant, publish: new Path.Prefixes(grant.publish), subscribe: new Path.Prefixes(grant.subscribe) },
	);
}

/** The session or peer carries no AUTH exchange, or takes no tokens in band. */
export class Unsupported extends Error {
	/** The moq-lite session code for this condition. */
	// fallow-ignore-next-line unused-class-member
	readonly code = SessionCode.Unsupported;
	constructor(message = "auth unsupported") {
		super(message);
		this.name = "Unsupported";
	}
}

/** A handle already backs a session that is open and not draining, or its requests were already taken. */
export class Duplicate extends Error {
	constructor(message = "auth handle already backs an active session") {
		super(message);
		this.name = "Duplicate";
	}
}

/**
 * How long a token refused for a reason that may pass waits before its session presents it
 * again, doubling on each refusal up to RETRY_MAX. A moq-transport refusal that may pass asks
 * its peer to wait as long.
 *
 * @internal
 */
export const RETRY_INITIAL = Duration.millis(1000);
const RETRY_MAX = Duration.millis(30_000);

// Whether a token's stream ending with `result` is the peer's verdict on it: a final refusal,
// Unsupported, or a clean close after a grant. Anything else left the token undecided.
function isVerdict(refused: Refused | undefined, granted: boolean, result: Error | null): boolean {
	return refused === "final" || result instanceof Unsupported || (result === null && granted);
}

// How the peer refused the last attempt with a reply: "undecided" when its code says the acceptor
// failed to decide, so the token is presented again, or "final".
type Refused = "final" | "undecided";

/** A grant as the wire carries it: the expiry is milliseconds from now. @internal */
export interface WireGrant {
	publish: Path.Prefixes;
	subscribe: Path.Prefixes;
	expires?: number;
}

/**
 * One reply read off a presented token's stream. A refusal is `undecided` when its code says the
 * acceptor failed to decide, so the token is presented again after a backoff. @internal
 */
export type WireReply = { grant: WireGrant } | { refused: Error; undecided: boolean };

/**
 * How one wire carries AUTH, AUTH_OK, and AUTH_ERROR, so moq-lite and moq-transport share
 * the token lifecycle.
 *
 * @internal
 */
export interface AuthWire {
	/**
	 * Open a stream and present the token on it, or undefined once `signal` aborts first: a
	 * withdrawal leaves the line, or resets a stream still writing the token.
	 */
	present(token: Uint8Array, signal: AbortSignal): Promise<Stream | undefined>;
	/** The next reply on a presented token's stream, or undefined once the acceptor finished it. */
	read(stream: Stream): Promise<WireReply | undefined>;
	/** The token the peer presents on a stream it opened. */
	accept(stream: Stream): Promise<Uint8Array>;
	/** Wait for the presenter to withdraw while validating follow-up messages. */
	withdrawn(stream: Stream): Promise<void>;
	/** Tell the presenter a grant. Throws {@link Unsupported} when this wire cannot represent it. */
	grant(stream: Stream, grant: WireGrant): Promise<void>;
	/** Refuse or revoke the presenter's token. */
	refuse(stream: Stream, code: SessionCode, reason: string): Promise<void>;
	/** End the stream telling the presenter its token or grant cannot be answered here. */
	unsupported(stream: Stream, reason: string): Promise<void>;
	/** Whether `err` may be the peer's whole session going away rather than the stream alone. */
	gone(err: unknown): boolean;
}

// The transport closed under the stream, which ends the whole session rather than one token.
function transportClosed(err: unknown): boolean {
	return typeof err === "object" && err !== null && "source" in err && err.source === "session";
}

function cancel(): StreamError {
	return new StreamError(StreamCode.Cancel, { message: "cancel" });
}
/** One token as one session presents it. */
class Presented {
	readonly token: Uint8Array;
	/** The session's own credential, presented at setup on this session alone. */
	readonly setup: boolean;
	/** The token this presents, or undefined for the session's own credential. */
	readonly owner?: Token;

	#grant?: Grant;
	stream?: Stream;
	/** Abandons opening the stream or writing the token once the presentation is no longer wanted. */
	opening?: AbortController;
	/** Wakes a retry backoff early once the presentation is no longer wanted. */
	retry?: AbortController;
	withdrawn = false;
	isAnswered = false;
	ended = false;

	constructor(token: Uint8Array, setup: boolean, owner?: Token) {
		this.token = token;
		this.setup = setup;
		this.owner = owner;
	}

	/** The latest grant: undefined before the first, during a retry, and once it ends here. */
	get grant(): Grant | undefined {
		return this.#grant;
	}

	/**
	 * Hold `grant` in place of the last, counting it into `tally` in the last one's place, so the
	 * tally never counts a grant this no longer holds. Returns whether the union may have changed.
	 */
	regrant(tally: Tally, grant: Grant | undefined): boolean {
		const changed = tally.replace(this.#grant, grant);
		this.#grant = grant;
		return changed;
	}
}

/**
 * A token {@link Handle.present} returned, with what the connection's token rotation reads.
 *
 * @internal
 */
export interface Pending extends Credential {
	readonly answered: Promise<void>;
	/** Whether any session holds a grant for it now, a draining one included. */
	readonly held: boolean;
	/** Whether a peer granted it in band: false for a token only a request carries, which {@link answered} also resolves for. */
	readonly inband: boolean;
}

/** A token shared by a handle, or a signed extra owned by one session. */
class Token implements Pending {
	readonly grant = new Signal<Grant | undefined>(undefined);
	readonly answered: Promise<void>;
	readonly bytes: Uint8Array;

	isAnswered = false;
	ended = false;
	inband = false;

	readonly scope: HandleState | AuthSession;
	#closed = new Once<Error | null>();
	#answer!: () => void;
	#refuse!: (err: Error) => void;

	constructor(bytes: Uint8Array, owner: HandleState | AuthSession) {
		this.bytes = bytes;
		this.scope = owner;
		this.answered = new Promise((resolve, reject) => {
			this.#answer = resolve;
			this.#refuse = reject;
		});
		// A caller that never awaits the answer must not see an unhandled rejection.
		this.answered.catch(() => void 0);
	}

	answer() {
		if (this.isAnswered) return;
		this.isAnswered = true;
		this.#answer();
	}

	end(err: Error | null) {
		if (this.ended) return;
		this.ended = true;
		this.grant.set(undefined);
		if (!this.isAnswered) {
			this.isAnswered = true;
			this.#refuse(err ?? new Error("withdrawn"));
		}
		this.#closed.set(err);
	}

	get closed(): GetPromise<Error | null> {
		return this.#closed;
	}

	get held(): boolean {
		return this.scope instanceof HandleState
			? this.scope.sessions.some((session) => session.grantOf(this) !== undefined)
			: !!this.grant.peek();
	}

	close() {
		this.scope.withdraw(this);
		this.end(null);
	}
}

/** The state behind one {@link Handle}: the tokens it presents, and every session it backs. */
class HandleState {
	/** The live session's union, evaluated only on a public read. */
	readonly grant = new GrantView(() => this.live?.grant.current());
	/** Created by a session for itself, so it ends with that session. */
	own = false;
	/** Set once the handle ends. */
	closed?: Error;
	/** The handle's end, for a watcher that outlives its sessions. */
	readonly end = new Signal<Error | undefined>(undefined);
	/** Bumped whenever a grant on any of its sessions may have changed. */
	readonly revision = new Signal(0);
	/** Every token the application added that has not ended. */
	readonly tokens = new Set<Token>();
	/** Every open session built on this handle, oldest first. */
	readonly sessions: AuthSession[] = [];
	acceptor: "undecided" | "default" | RequestQueue = "undecided";

	/** The session the handle backs now: the newest one still open. */
	get live(): AuthSession | undefined {
		return this.sessions.at(-1);
	}

	/** Fail unless a new session can be built on the handle. */
	vacant() {
		if (this.closed) throw this.closed;
		if (this.sessions.some((session) => session.active)) throw new Duplicate();
	}

	attach(session: AuthSession) {
		this.vacant();
		const changed = this.grant.current() !== undefined;
		this.sessions.push(session);
		// The successor is live now, so its predecessor's grants no longer apply.
		this.refresh({ changed });
	}

	/** A session closed: it presents nothing anymore. A handle of its own ends with it. */
	detach(session: AuthSession, err: Error) {
		const live = this.live;
		const index = this.sessions.indexOf(session);
		if (index >= 0) this.sessions.splice(index, 1);
		if (this.own) this.abort(err);
		if (session === live) {
			// The closed session's scope still holds the union visible before close.
			const next = this.grant.current();
			const changed =
				next && session.grant.current()
					? !grantsEqual(session.scope.peek(), next.union())
					: session.grant.current() !== next;
			this.refresh({ changed });
		} else this.revision.update((n) => n + 1);
	}

	/** Only a session handover changes which presentation every token follows. */
	refresh(update: { session?: AuthSession; token?: Token; changed: boolean }) {
		const live = this.live;
		if (!update.session || update.session === live) {
			if (update.changed) this.grant.revision.update((n) => n + 1);
			const tokens = update.session
				? update.token && this.tokens.has(update.token)
					? [update.token]
					: []
				: this.tokens;
			for (const token of tokens) {
				const grant = live?.grantOf(token);
				publishGrant(token.grant, grant);
			}
		}
		this.revision.update((n) => n + 1);
	}

	add(bytes: Uint8Array): Token {
		if (this.closed) throw this.closed;
		// A draining session takes no new tokens, and a handle of its own has no successor.
		if (this.own && !this.sessions.some((session) => session.active)) {
			throw new StreamError(StreamCode.GoingAway);
		}
		const token = new Token(bytes, this);
		this.tokens.add(token);
		for (const session of [...this.sessions]) session.offer(token);
		return token;
	}

	/** The application dropped the token: every session stops presenting it. */
	withdraw(token: Token) {
		if (!this.tokens.delete(token)) return;
		for (const session of this.sessions) session.withdraw(token);
		token.end(null);
	}

	/** The peer's verdict, or the handle's end: the token ends on every session. */
	verdict(token: Token, err: Error | null) {
		if (!this.tokens.delete(token)) return;
		token.end(err);
		for (const session of this.sessions) session.withdraw(token);
	}

	/** Decide who answers the peer's tokens, once: the application if it took them. */
	decide(): RequestQueue | undefined {
		if (this.acceptor === "undecided") this.acceptor = "default";
		return this.acceptor instanceof RequestQueue ? this.acceptor : undefined;
	}

	abort(err: Error) {
		if (this.closed) return;
		this.closed = err;
		this.end.set(err);
		for (const token of [...this.tokens]) this.verdict(token, err);
		if (this.acceptor instanceof RequestQueue) this.acceptor.close();
	}
}

const states = new WeakMap<Handle, HandleState>();

function stateOf(handle: Handle): HandleState {
	const state = states.get(handle);
	if (!state) throw new TypeError("not an auth handle");
	return state;
}

/**
 * Fail unless a session can be built on `handle`: it ended, or it backs an active session.
 *
 * @internal
 */
export function vacant(handle: Handle) {
	stateOf(handle).vacant();
}

/**
 * Why `handle` ended, or undefined while it can still back a session.
 *
 * @internal
 */
export function ended(handle: Handle): Error | undefined {
	return stateOf(handle).closed;
}

/**
 * When `handle` ends, with why, for a watcher that outlives its sessions.
 *
 * @internal
 */
export function ending(handle: Handle): Getter<Error | undefined> {
	return stateOf(handle).end;
}

/**
 * A token change: the active moq-transport session built on `handle` carries `token` as its
 * session credential from here, unless its dial's URL brought its own.
 *
 * @internal
 */
export function renewCarried(handle: Handle, token: string | undefined, owner?: Pending): boolean {
	const bytes = token === undefined ? undefined : new TextEncoder().encode(token);
	for (const session of stateOf(handle).sessions) {
		if (session.renew(bytes, owner)) return true;
	}
	return false;
}

/**
 * Bumps whenever a grant on any session of `handle` may have changed, including a session's
 * own {@link AuthSession.credentialGrant}.
 *
 * @internal
 */
export function revision(handle: Handle): Getter<number> {
	return stateOf(handle).revision;
}

/**
 * The tokens this side presents and the grant they earn, across every session built on it.
 *
 * A session made without one creates its own, returned by `Session.auth`, which ends with
 * that session. Pass one to `connect` as `auth` instead and it outlives its sessions: each
 * presents every token the handle holds, so a {@link Credential} it returned keeps riding a route's
 * announcements across a reconnect. It backs one active session at a time, plus the ones
 * draining after a GOAWAY or a `close()`. Mirrors the Rust `moq_net::auth::Handle`.
 */
export class Handle {
	/** A handle backing no session yet, for `connect`'s `auth` option. */
	constructor() {
		states.set(this, new HandleState());
	}

	/**
	 * The union of every grant this side holds on the live session: undefined until its peer
	 * first answers a token, while no session is live, and forever on a version without AUTH.
	 */
	get grant(): Getter<Grant | undefined> {
		return stateOf(this).grant;
	}

	/**
	 * Present another token on every session of this handle, returning it at once; its
	 * {@link Credential.answered} settles on the peer's first verdict, and closing it withdraws
	 * it, answered or not.
	 *
	 * With no session live it waits for the next one. A refusal that may pass, such as an
	 * unreachable auth server, is presented again after a backoff on moq-lite, and so is a token
	 * whose stream the peer drops without a verdict. Throws once the handle ended, or while its
	 * own session drains with no successor.
	 */
	add(token: string | Uint8Array): Credential {
		return this.present(token);
	}

	/**
	 * Present another token like {@link add}, returning what the token rotation reads.
	 *
	 * @internal
	 */
	present(token: string | Uint8Array): Pending {
		// A copy, so the caller reusing its buffer never changes what a request carries.
		const bytes = typeof token === "string" ? new TextEncoder().encode(token) : token.slice();
		return stateOf(this).add(bytes);
	}

	/**
	 * Answer every token the peer presents, instead of the default: granting what this side
	 * publishes and consumes for the connection's own credential and refusing any other.
	 *
	 * Call it as soon as connect or accept resolves, in the same task: whoever answers is
	 * decided once, right after. Throws {@link Duplicate} once that has happened.
	 *
	 * The peer's stream credit bounds how many tokens wait unanswered, since each holds its
	 * stream open until answered or withdrawn. A withdrawn token leaves the queue.
	 *
	 * @internal See {@link Request}.
	 */
	requests(): Requests {
		const state = stateOf(this);
		if (state.acceptor !== "undecided") throw new Duplicate("auth requests already taken or answered by default");
		const queue = new RequestQueue();
		// A session of its own that carries no AUTH never receives a token.
		if (state.closed || (state.own && !state.live?.negotiated)) queue.close();
		state.acceptor = queue;
		return queue;
	}

	/**
	 * End the handle with `err`: every token ends, its sessions stop presenting them, and the
	 * peer's queued tokens are refused. A handle a session created for itself ends with that
	 * session.
	 */
	abort(err: Error = new Error("auth handle closed")): void {
		stateOf(this).abort(err);
	}
}

/** A handle of a session's own, which ends with it. */
function ownHandle(): Handle {
	const handle = new Handle();
	stateOf(handle).own = true;
	return handle;
}

/** The peer's token, answered by the application. */
class PeerRequest implements Request {
	readonly token: Uint8Array;
	#issued: IssuedGrant;
	#answered = false;

	constructor(token: Uint8Array, issued: IssuedGrant) {
		this.token = token;
		this.#issued = issued;
	}

	get closed(): GetPromise<Error | null> {
		return this.#issued.closed;
	}

	get ended(): boolean {
		return this.#issued.ended;
	}

	accept(grant: Grant): Issued {
		if (this.#answered) throw new Error("already answered");
		this.#answered = true;
		this.#issued.update(grant);
		return this.#issued;
	}

	reject(code: SessionCode, reason: string): void {
		if (this.#answered) throw new Error("already answered");
		this.#answered = true;
		this.#issued.revoke(code, reason);
	}
}

/** Our side of one of the peer's tokens: the grant we issued and its stream. */
class IssuedGrant implements Issued {
	readonly #closed = new Once<Error | null>();
	#stream: Stream;
	#wire: AuthWire;
	#writes = Promise.resolve();
	/**
	 * Open, holding the latest grant until its write starts, so a newer one replaces it rather
	 * than queueing; or done: closed, revoked, or a reply that could not be sent.
	 */
	#state: { kind: "open"; queued?: Grant } | { kind: "done" } = { kind: "open" };

	constructor(stream: Stream, wire: AuthWire) {
		this.#stream = stream;
		this.#wire = wire;
		// The presenter withdraws by closing or cancelling its side.
		void wire.withdrawn(stream).then(
			() => this.#closed.set(null),
			(err: unknown) =>
				this.#closed.set(err instanceof StreamError && err.code === StreamCode.Cancel ? null : error(err)),
		);
	}

	get closed(): GetPromise<Error | null> {
		return this.#closed;
	}

	get ended(): boolean {
		return this.#closed.peek() !== undefined;
	}

	#write(write: () => Promise<void>) {
		this.#writes = this.#writes.then(write).catch((err: unknown) => {
			// The peer already closed the stream: nothing left to tell it.
			if (err instanceof StreamError) return;
			// A grant the wire cannot carry is withheld, never widened, and so is any other
			// reply that fails to encode. An update since then is dropped with it.
			if (!(err instanceof Unsupported)) console.warn("auth reply not sent", err);
			this.#state = { kind: "done" };
			return this.#wire.unsupported(this.#stream, error(err).message).catch(() => void 0);
		});
	}

	update(grant: Grant): void {
		const state = this.#state;
		if (state.kind === "done") return;
		// A grant still waiting to be written is replaced, so a peer withholding stream credit
		// holds at most one.
		const queued = state.queued !== undefined;
		state.queued = grant;
		if (queued) return;
		this.#write(async () => {
			// A close since then sends the grant itself.
			const state = this.#state;
			if (state.kind === "done" || state.queued === undefined) return;
			const grant = state.queued;
			state.queued = undefined;
			await this.#send(grant);
		});
	}

	async #send(grant: Grant): Promise<void> {
		const expires = grant.expires?.since(wall()).asMillis();
		await this.#wire.grant(this.#stream, { publish: grant.publish, subscribe: grant.subscribe, expires });
	}

	revoke(code: SessionCode, reason: string): void {
		if (this.#state.kind === "done") return;
		// The peer never saw a grant still queued, so the refusal replaces it.
		this.#state = { kind: "done" };
		this.#write(() => this.#wire.refuse(this.#stream, code, reason));
		this.#writes = this.#writes.then(() => this.#stream.writer.close());
	}

	close(): void {
		const state = this.#state;
		if (state.kind === "done") return;
		this.#state = { kind: "done" };
		// The grant still queued is the last thing the peer hears before the end.
		const last = state.queued;
		if (last !== undefined) this.#write(() => this.#send(last));
		this.#writes = this.#writes.then(() => this.#stream.writer.close());
	}
}

/** The peer's tokens, queued for the application. */
class RequestQueue implements Requests {
	#queue: PeerRequest[] = [];
	// How many requests survived the last prune: pruning again only once the queue doubles
	// keeps a push amortized O(1).
	#survivors = 0;
	#waiters: ((request: PeerRequest | undefined) => void)[] = [];
	#closed = false;

	/** Queue the token for the application, or refuse it when closed. */
	push(request: PeerRequest): void {
		if (this.#closed) {
			request.reject(SessionCode.Unauthorized, "not accepting tokens");
			return;
		}
		// A withdrawn token gave its stream back, so it must not stay queued while the
		// application is busy: that would let a peer that keeps withdrawing grow the queue.
		if (this.#queue.length >= 2 * Math.max(this.#survivors, 1)) {
			this.#queue = this.#queue.filter((queued) => !queued.ended);
			this.#survivors = this.#queue.length;
		}
		const waiter = this.#waiters.shift();
		if (waiter) waiter(request);
		else this.#queue.push(request);
	}

	next(): Promise<Request | undefined> {
		let next = this.#queue.shift();
		while (next?.ended) next = this.#queue.shift();
		if (next || this.#closed) return Promise.resolve(next);
		return new Promise((resolve) => this.#waiters.push(resolve));
	}

	close(): void {
		this.#closed = true;
		for (const request of this.#queue.splice(0)) {
			request.reject(SessionCode.Unauthorized, "not accepting tokens");
		}
		for (const waiter of this.#waiters.splice(0)) waiter(undefined);
	}
}

/** Constructor options for {@link AuthSession}. @internal */
export interface AuthSessionProps {
	/** How this session's wire carries the exchange, or undefined when it carries none. */
	wire?: AuthWire;
	/**
	 * Whether a request can carry a token (moq-transport), so a token the wire cannot present
	 * is kept for the announcements that name it.
	 */
	requests?: boolean;
	/** What the default acceptor grants the peer's connection credential. */
	peerGrant: Grant;
	/** The handle the session is built on, or undefined for one of its own that ends with it. */
	handle?: Handle;
	/** Whether the session is draining after a GOAWAY or a local close, which frees its handle for a successor. */
	draining?: () => boolean;
	/**
	 * Whether the peer's SETUP, still to come, is what accepts the connection credential: a
	 * session without AUTH that is live before its peer has checked the credential.
	 */
	awaiting?: boolean;
	/**
	 * Whether the version never answers the connection credential (a moq-lite-03/04 client),
	 * so the peer refuses it only by closing the session. Its credential still counts as
	 * accepted, but {@link AuthSession.accepted} never says so.
	 */
	silent?: boolean;
}

/**
 * One session's side of a {@link Handle}: presents the handle's tokens and its own
 * credential, one stream each, and answers the peer's. The wire decides only the encoding;
 * see {@link AuthWire}.
 *
 * @internal
 */
export class AuthSession {
	/** The peer sent a malformed AUTH message; the owning connection closes the session. */
	readonly violated = new Once<ProtocolViolation>();
	/** The handle this session is built on. */
	readonly handle: Handle;
	#state: HandleState;
	#wire?: AuthWire;
	#requests: boolean;
	#peerGrant: Grant;
	#draining: () => boolean;
	#ended = new Signal(0);
	/** The peer's token streams being served. */
	#serving = new Slots(MAX_AUTH_STREAMS, { reason: "too many tokens" });

	#grants: { kind: "pending" | "replied"; tally: Tally } | { kind: "closed"; last?: { scope: Tally; union: Tally } } =
		{
			kind: "pending",
			tally: new Tally(),
		};
	#dirty = false;
	// Freeze the scope at close. A transport error is never a revocation.
	#scope = new GrantView(() => {
		if (this.#grants.kind === "closed") return this.#grants.last?.scope;
		return this.#grants.kind === "replied" ? this.#grants.tally : undefined;
	});
	#union = new GrantView(() => (this.#grants.kind === "closed" ? this.#grants.last?.union : this.#scope.current()));
	// Changed only through #add, #delete, and #answer, which keep #waiting and #setup in step.
	#presented = new Set<Presented>();
	// The handle's tokens as this session presents them, so a request carries only those.
	#byToken = new Map<Token, Presented>();
	// How many of #presented await a reply: at setup, and with bytes. Kept as each one's wait
	// starts and ends, so a reply costs work in its own token alone; #recount shows them.
	#waiting = { setup: 0, bytes: 0 };
	// The connection's own credential among #presented, whose grant #credentialGrant shows.
	#setup?: Presented;
	#setupPending = new Signal(0);
	#pending = new Signal(0);
	// The peer's verdict on the connection credential this session presented: null once accepted,
	// the refusal, or undefined while it has none.
	#credential = new Signal<Error | null | undefined>(undefined);
	// Whether the peer said it accepts the connection credential, which a silent version never does.
	#accepted = new Signal(false);
	// The connection credential's own grant on this session, undefined until its first and once it ends.
	#credentialGrant = new Signal<Grant | undefined>(undefined);
	#silent: boolean;
	// The session credential this side's moq-transport requests carry, and whether the dial's
	// URL brought it, which a token change leaves.
	#carried = new Signal<Uint8Array | undefined>(undefined);
	#replacement?: Token;
	#pinned = false;

	// Whoever answers the peer's tokens is decided once, after the task that established
	// the session: an app that calls requests() as soon as connect/accept resolves always
	// wins, however quickly the peer's first token arrives.
	#decided = yieldNow();

	/** Throws {@link Duplicate} while `handle` backs another active session, or the handle's end. */
	constructor({ wire, requests, peerGrant, handle, draining, awaiting, silent }: AuthSessionProps) {
		this.handle = handle ?? ownHandle();
		this.#state = stateOf(this.handle);
		this.#wire = wire;
		this.#requests = requests ?? false;
		this.#peerGrant = peerGrant;
		this.#draining = draining ?? (() => false);
		this.#silent = silent ?? false;
		this.#state.attach(this);
		// A session without AUTH has the peer's acceptance with its handshake, unless it awaits its SETUP.
		if (!wire && !awaiting) {
			this.#credential.set(null);
			if (!silent) this.#accepted.set(true);
		}

		// Present the connection's own credential right away, so both sides learn their
		// grant without waiting on the app.
		if (wire) this.#present(wire, new Presented(new Uint8Array(), true));
		for (const token of [...this.#state.tokens]) this.offer(token);
	}

	/** The session credential each of this side's moq-transport requests carries, if any. */
	get sessionCredential(): Getter<Uint8Array | undefined> {
		return this.#carried;
	}

	/**
	 * Carry `token` on this session's moq-transport requests: the one SETUP carried, or a
	 * `pinned` one the dial's URL brought, which a token change leaves.
	 */
	carry(token: Uint8Array | undefined, pinned: boolean): void {
		if (!this.#requests) return;
		this.#carried.set(token?.length ? token : undefined);
		this.#pinned = pinned;
	}

	/** A token change: an active session carries `token` from here, unless its URL pinned its own. */
	renew(token: Uint8Array | undefined, owner?: Pending): boolean {
		if (!this.#requests || this.#pinned || !this.active) return false;
		this.#replacement = owner instanceof Token ? owner : undefined;
		if (!sameBytes(this.#carried.peek(), token)) this.#carried.set(token?.length ? token : undefined);
		return !!token?.length;
	}

	/** A token-specific refusal applies only to the exact rotation this request carried. */
	refusedCarried(token: Uint8Array, code: SessionCode): void {
		if (this.active && this.#replacement && token === this.#carried.peek()) {
			this.#state.verdict(this.#replacement, new SessionError(code));
		}
	}

	/** Whether the session closed, which ended its tokens without any verdict. */
	get isClosed(): boolean {
		return this.#grants.kind === "closed";
	}

	/** Whether the session still takes new work: open, neither closing nor past a GOAWAY. */
	get active(): boolean {
		return !this.isClosed && !this.#draining();
	}

	/**
	 * The peer's verdict on the connection credential this session presented: `null` once it
	 * accepted it, its refusal, or undefined while it has none, which the session ending leaves
	 * to the session's own close.
	 */
	get credential(): Getter<Error | null | undefined> {
		return this.#credential;
	}

	/**
	 * Whether the peer said it accepts the connection credential: with its handshake, its SETUP,
	 * or the AUTH_OK to the connection's own credential (moq-lite-07). Never on a silent version.
	 * The session ending leaves it as it was.
	 */
	get accepted(): Getter<boolean> {
		return this.#accepted;
	}

	/**
	 * Whether the version never answers the connection credential (a moq-lite-03/04 client), so
	 * only uptime suggests the peer took it.
	 */
	get silent(): boolean {
		return this.#silent;
	}

	/** The peer's SETUP arrived, so it accepted the connection credential a session without AUTH presented. */
	accept(): void {
		if (this.#wire) return;
		this.#credential.set(null);
		this.#accepted.set(true);
	}

	/** The connection credential's own grant on this session: undefined until its peer grants it in band, and once it ends here. */
	get credentialGrant(): Getter<Grant | undefined> {
		return this.#credentialGrant;
	}

	/** The union of this session's grants, undefined until its peer first answers. */
	get grant(): GrantView {
		return this.#union;
	}

	/** The grant this session enforces: {@link grant}, kept as it was once the session ends. */
	get scope(): Getter<Grant | undefined> {
		return this.#scope;
	}

	/** Whether this session exchanges tokens at all. */
	get negotiated(): boolean {
		return this.#wire !== undefined;
	}

	/** Present a signed extra only here. Its lifetime ends with this session. */
	present(value: string): Pending {
		if (!this.#wire) throw new Unsupported();
		if (!this.active) throw new StreamError(StreamCode.GoingAway);
		const token = new Token(new TextEncoder().encode(value), this);
		const presented = new Presented(token.bytes, false, token);
		this.#byToken.set(token, presented);
		this.#present(this.#wire, presented);
		return token;
	}

	/** The handle's `token` grant on this session. */
	grantOf(token: Token): Grant | undefined {
		return this.#byToken.get(token)?.grant;
	}

	/** Whether this session still presents the handle's `token`. */
	presents(token: Token): boolean {
		const presented = this.#byToken.get(token);
		return presented !== undefined && !presented.ended && !presented.withdrawn;
	}

	/**
	 * Present one of the handle's tokens on this session. A draining session takes no new
	 * tokens, so its verdict never ends one its successor carries.
	 */
	offer(token: Token) {
		if (!this.active || this.#byToken.has(token)) return;
		if (!this.#wire && !this.#requests) {
			this.#state.verdict(token, new Unsupported());
			return;
		}
		const presented = new Presented(token.bytes, false, token);
		this.#byToken.set(token, presented);
		if (this.#wire) {
			this.#present(this.#wire, presented);
			return;
		}
		// Only a request carries it, and the peer judges it there: no grant to wait for.
		this.#answer(presented, true);
		this.#add(presented);
		token.answer();
	}

	/** Stop presenting one of the handle's tokens: withdrawn, or ended for good elsewhere. */
	withdraw(token: Token) {
		const presented = this.#byToken.get(token);
		if (!presented || presented.withdrawn) return;
		presented.withdrawn = true;
		this.#grant(presented, undefined);
		// The stream's loop notices and ends the presentation; one still opening or writing its
		// token gives up, and one waiting to retry wakes. One without a stream to come (carried
		// only by requests) ends here.
		if (presented.stream) presented.stream.abort(cancel());
		else if (presented.opening) presented.opening.abort();
		else if (presented.retry) presented.retry.abort();
		else if (!this.#wire) {
			presented.ended = true;
			this.#delete(presented);
			this.#byToken.delete(token);
			this.#ended.update((n) => n + 1);
		}
		this.#recompute(presented.owner);
	}

	/**
	 * The bytes a request carries for `token`: undefined for none, for one another handle
	 * issued, or for one that ended here.
	 */
	carried(token: Credential | undefined): Uint8Array | undefined {
		if (!this.#requests || !(token instanceof Token)) return undefined;
		const presented = this.#byToken.get(token);
		if (!presented || presented.ended || presented.withdrawn) return undefined;
		return presented.token;
	}

	/** Whether the peer answered every token presented here, which a session that closed first never says. */
	readonly answered: Getter<boolean> = new Derived(
		[this.#setupPending, this.#pending],
		(setup, tokens) => setup === 0 && tokens === 0 && !this.isClosed,
	);

	/** Bumps whenever one of this session's tokens ends, so a request carrying it drops it. */
	get ended(): Getter<number> {
		return this.#ended;
	}

	/** Resolves once every token the session presented at setup has its first reply. */
	async setupAnswered(): Promise<void> {
		while (this.#setupPending.peek() > 0) await this.#setupPending.changed();
	}

	/**
	 * Wait for presented tokens that might admit this path, without delaying a covered path.
	 * Resolves false once `until`, the request's own lifetime, settles first, so an abandoned
	 * request never waits on a token that may never be answered. `until` is called only once
	 * the request has to wait.
	 */
	async ready(
		path: Path.Valid,
		direction: "publish" | "subscribe",
		{ signal, until }: { signal?: AbortSignal; until?: () => PromiseLike<unknown> } = {},
	): Promise<boolean> {
		let started: Instant | undefined;
		let ended = false;
		let wake: (() => void) | undefined;
		const end = () => {
			ended = true;
			wake?.();
		};
		try {
			while (this.#pending.peek() > 0 && !this.#union.current()?.[direction].matches(path)) {
				if (ended) return false;
				if (started === undefined) {
					started = now();
					until?.().then(end, end);
				}
				signal?.throwIfAborted();
				await new Promise<void>((resolve, reject) => {
					const cleanup = () => {
						pending();
						grant();
						wake = undefined;
						signal?.removeEventListener("abort", abort);
					};
					const done = () => {
						cleanup();
						resolve();
					};
					const abort = () => {
						cleanup();
						reject(signal?.reason);
					};
					const pending = this.#pending.changed(done);
					const grant = this.#union.revision.changed(done);
					wake = done;
					signal?.addEventListener("abort", abort, { once: true });
				});
			}
			return true;
		} finally {
			if (started !== undefined) {
				console.debug(`request waited for authorization: path=${path} waited=${now().since(started)}`);
			}
		}
	}

	/** Answer one of the peer's token streams, for the life of its token. */
	async serve(stream: Stream): Promise<void> {
		const wire = this.#wire;
		if (!wire) throw new Error("auth not negotiated");
		if (!this.#serving.tryAcquire()) {
			// Undecided rather than a reset, which would say we take no tokens at all.
			await wire.refuse(stream, SessionCode.TooManyRequests, "too many tokens");
			stream.writer.close();
			// Its token goes unread, but stopping it before the reply arrives could lose the reply.
			await stream.writer.closed;
			stream.reader.stop(new StreamError(StreamCode.Cancel));
			return;
		}
		try {
			await this.#serve(wire, stream);
		} finally {
			this.#serving.release();
		}
	}

	async #serve(wire: AuthWire, stream: Stream): Promise<void> {
		let token: Uint8Array;
		try {
			token = await wire.accept(stream);
		} catch (err) {
			if (
				err instanceof StreamError ||
				err instanceof SessionError ||
				err instanceof Unsupported ||
				transportClosed(err)
			)
				throw err;
			throw new ProtocolViolation("malformed AUTH", { cause: err });
		}
		await this.#decided;
		const acceptor = this.#state.decide();

		const issued = new IssuedGrant(stream, wire);
		if (acceptor) {
			const request = new PeerRequest(token, issued);
			acceptor.push(request);
		} else if (token.byteLength > 0) {
			// Only the connection's own credential has a default answer; a token needs
			// someone to verify it.
			await wire.unsupported(stream, "no acceptor for tokens");
			return;
		} else {
			issued.update(this.#peerGrant);
		}

		const ended = await issued.closed;
		issued.close();
		if (ended instanceof ProtocolViolation) throw ended;
	}

	/**
	 * End the session: fail every pending token here, leaving the handle's tokens for the next
	 * session. A handle of the session's own ends with it, closing the requests.
	 */
	close(err: Error = new Error("session closed")) {
		if (this.#grants.kind === "closed") return;
		const last = this.#grants.kind === "replied" ? { scope: this.#grants.tally, union: new Tally() } : undefined;
		this.#grants = { kind: "closed", last };
		for (const presented of [...this.#presented]) {
			presented.ended = true;
			// Losing the session takes away the grant without revoking a peer's answer.
			if (presented.owner?.scope === this) presented.owner.end(presented.owner.inband ? null : err);
			this.#answer(presented, true);
			presented.opening?.abort();
			presented.retry?.abort();
			this.#delete(presented);
		}
		this.#byToken.clear();
		this.#dirty = last !== undefined;
		this.#recompute();
		this.#state.detach(this, err);
	}

	#present(wire: AuthWire, presented: Presented) {
		this.#add(presented);
		this.#recount();
		void this.#run(wire, presented);
	}

	async #run(wire: AuthWire, presented: Presented) {
		let result: Error | null = null;
		let closed = false;
		// The peer refused the last attempt with a reply, rather than losing its stream.
		let refused: Refused | undefined;
		// The peer granted the token, so a clean close ends the grant. A retry clears it.
		let granted = false;
		// The peer replied to an earlier attempt, so it knows AUTH.
		let replied = false;
		let delay: Duration | undefined;
		for (;;) {
			refused = undefined;
			// Whether the peer answered this token, so a close is not the peer predating AUTH:
			// a grant on this stream, or a reply to an earlier one that this retry follows.
			let answered = replied;
			try {
				presented.opening = new AbortController();
				const stream = await wire.present(presented.token, presented.opening.signal).finally(() => {
					presented.opening = undefined;
				});
				if (!stream) throw cancel();
				presented.stream = stream;
				if (presented.withdrawn || presented.ended) throw cancel();

				for (;;) {
					let reply: WireReply | undefined;
					try {
						reply = await wire.read(stream);
					} catch (err) {
						if (
							err instanceof StreamError ||
							err instanceof SessionError ||
							err instanceof Unsupported ||
							transportClosed(err)
						)
							throw err;
						throw new ProtocolViolation("malformed AUTH reply", { cause: err });
					}
					// The stream can have a buffered reply when its presentation ends.
					if (presented.withdrawn || presented.ended) throw cancel();
					if (!reply) {
						// The peer ended the grant without revoking it, or closed without ever
						// answering. Close our side too, which is what settles its Issued.closed.
						result = answered ? null : new Unsupported();
						stream.close();
						break;
					}
					if ("grant" in reply) {
						const expires =
							reply.grant.expires === undefined
								? undefined
								: wall().add(Duration.millis(reply.grant.expires));
						this.#grant(presented, {
							publish: reply.grant.publish,
							subscribe: reply.grant.subscribe,
							expires,
						});
						answered = granted = replied = true;
						delay = undefined;
						this.#reply();
						if (presented.setup) {
							this.#credential.set(null);
							this.#accepted.set(true);
						}
						this.#answered(presented);
						this.#recompute(presented.owner);
						continue;
					}
					console.warn("auth token refused", reply.refused);
					// A refused setup token leaves an empty union, not an unknown (unrestricted)
					// one. A grant the acceptor could not tell is unknown, not empty.
					if (!(reply.refused instanceof Unsupported)) this.#reply();
					result = reply.refused;
					replied = true;
					refused = reply.undecided ? "undecided" : "final";
					stream.close();
					break;
				}
			} catch (err: unknown) {
				// End both halves: a peer that reset only its own leaves ours open, and a retry that
				// abandoned it would hold the stream's credit until the session ends.
				presented.stream?.abort(cancel());
				closed = transportClosed(err);
				// A browser hears a closing session's streams reset before the close itself, the
				// same as a peer's code-0 reset. A token only this session presents (its own handle's,
				// or the connection credential) would end and empty the grant before the close
				// arrives, so it keeps the grant for the session's close to end instead. Before any reply, a reset is a peer that predates AUTH.
				if (
					answered &&
					(this.#state.own || presented.setup) &&
					!presented.withdrawn &&
					!presented.ended &&
					wire.gone(err)
				) {
					presented.stream = undefined;
					return;
				}
				if (presented.withdrawn || presented.ended) {
					result = null;
				} else if (!answered && err instanceof StreamError) {
					// A peer that predates AUTH resets a stream type it does not know.
					result = new Unsupported();
				} else {
					result = error(err);
					if (result instanceof ProtocolViolation && !this.isClosed && this.violated.peek() === undefined) {
						this.violated.set(result);
					}
					if (!this.isClosed) console.warn("auth token ended", result);
				}
			}
			presented.stream = undefined;

			// Present the token again after a backoff while it is still wanted on an active
			// session: after a refusal that may pass, such as an unreachable auth server (only
			// moq-lite's AUTH_ERROR carries such a code), or, on a shared handle, after its stream
			// was lost without a verdict, so the session never runs on without it. A handle of the
			// session's own ends a lost token instead, which tells the application.
			if (
				isVerdict(refused, granted, result) ||
				closed ||
				!this.active ||
				presented.withdrawn ||
				presented.ended ||
				result instanceof ProtocolViolation ||
				(refused === undefined && this.#state.own)
			)
				break;
			this.#grant(presented, undefined);
			granted = false;
			// Unanswered again, as on its first presentation: a request or publication the token
			// might cover waits for the retry's verdict rather than being judged without it.
			this.#answer(presented, false);
			this.#recompute(presented.owner);
			delay = delay === undefined ? RETRY_INITIAL : delay.mul(2).min(RETRY_MAX);
			presented.retry = new AbortController();
			await sleep(delay, { signal: presented.retry.signal }).catch(() => void 0);
			presented.retry = undefined;
			if (this.isClosed || presented.withdrawn || presented.ended) {
				refused = undefined;
				result = null;
				break;
			}
			// After a GOAWAY the peer must not see new streams: the successor presents it.
			if (this.#draining()) {
				refused = undefined;
				result = new StreamError(StreamCode.GoingAway);
				break;
			}
		}

		// Already ended by the session's close.
		if (presented.ended) return;
		// The peer's verdict on the credential: Unsupported is the moq-transport SETUP that
		// carried it accepting it before the peer declined AUTH. Anything else leaves it to the close.
		if (presented.setup && !presented.withdrawn && isVerdict(refused, granted, result)) {
			this.#credential.set(
				result instanceof Unsupported ? null : (result ?? new Error("the peer ended the credential")),
			);
		}
		presented.ended = true;
		if (!closed) this.#grant(presented, undefined);
		// A token that ends unanswered counts as answered for enforcement: its refusal is
		// the reply.
		this.#answer(presented, true);
		this.#delete(presented);
		const owner = presented.owner;
		if (owner && this.#byToken.get(owner) === presented) this.#byToken.delete(owner);
		this.#ended.update((n) => n + 1);
		// Only the peer's verdict ends one of the handle's tokens on every session: a refusal,
		// Unsupported, or a clean close after a grant. Anything else leaves it for the next
		// session, since an active one presents it again instead.
		// A draining session's verdict is stale while an active session still presents the
		// token: that session's own answer decides, even mid-retry with no grant right now.
		const superseded =
			!this.active &&
			owner !== undefined &&
			this.#state.sessions.some((session) => session !== this && session.active && session.presents(owner));
		// A handle of the session's own has no next session to present it, so any end is final.
		const settled =
			!this.isClosed &&
			!presented.withdrawn &&
			!superseded &&
			(this.#state.own || isVerdict(refused, granted, result));
		if (owner?.scope === this) {
			const verdict = isVerdict(refused, granted, result);
			if (verdict) owner.end(result ?? new Error("the peer ended the token"));
			else owner.end(owner.inband ? null : result);
		} else if (owner && settled) this.#state.verdict(owner, result);
		// Closed before the union shrinks, so the scope never reads it as a revocation.
		if (closed) this.close();
		else this.#recompute(presented.owner);
	}

	/** The peer granted `presented`: it counts as answered, and so does the handle's token. */
	#answered(presented: Presented) {
		this.#answer(presented, true);
		if (presented.owner) presented.owner.inband = true;
		presented.owner?.answer();
	}

	/** Show the presented tokens still awaiting a reply, for enforcement and the setup wait. */
	#recount() {
		this.#setupPending.set(this.#waiting.setup);
		this.#pending.set(this.#waiting.bytes);
	}

	#add(presented: Presented) {
		this.#presented.add(presented);
		if (presented.setup) this.#setup = presented;
		this.#wait(presented, 1);
	}

	#delete(presented: Presented) {
		if (!this.#presented.delete(presented)) return;
		if (this.#setup === presented) this.#setup = undefined;
		this.#wait(presented, -1);
	}

	/** Mark whether the peer answered `presented`, counting its wait in or out. */
	#answer(presented: Presented, answered: boolean) {
		const held = this.#presented.has(presented);
		if (held) this.#wait(presented, -1);
		presented.isAnswered = answered;
		if (held) this.#wait(presented, 1);
	}

	/** Count `presented`'s wait for a reply, if it awaits one, into #waiting (`by` 1) or out (-1). */
	#wait(presented: Presented, by: 1 | -1) {
		if (presented.isAnswered) return;
		if (presented.setup) this.#waiting.setup += by;
		if (presented.token.byteLength > 0) this.#waiting.bytes += by;
	}

	/** Set `presented`'s grant, counting it into the union in place of the one it held. */
	#grant(presented: Presented, grant: Grant | undefined) {
		if (this.#grants.kind === "closed") return;
		if (presented.regrant(this.#grants.tally, grant)) this.#dirty = true;
		if (presented.owner?.scope === this) publishGrant(presented.owner.grant, grant);
	}

	#reply() {
		if (this.#grants.kind !== "pending") return;
		this.#dirty = true;
		this.#grants.kind = "replied";
	}

	#recompute(token?: Token) {
		this.#recount();
		if (token === undefined) publishGrant(this.#credentialGrant, this.#setup?.grant);
		const changed = this.#dirty;
		this.#dirty = false;
		if (changed) {
			this.#union.revision.update((n) => n + 1);
			if (!this.isClosed) this.#scope.revision.update((n) => n + 1);
		}
		if (!this.isClosed) this.#state.refresh({ session: this, token, changed });
	}
}

/**
 * Log an error naming each broadcast our origin publishes that our grant does not cover. The
 * announcement paths withhold it until a later grant covers it, and the session stays up.
 *
 * Starts once the tokens the session presented at setup are answered, then checks each
 * broadcast when it first appears. A grant that later shrinks withdraws what it no longer
 * covers without closing anything: the grant is read before the table, so a revocation is
 * never mistaken for a new unauthorized publication. Only the dialing side enforces: a
 * server's publish origin is everything the peer may read, not what it intends to push.
 *
 * @internal
 */
export async function enforceGrant({
	quic,
	advertised,
	grant,
	setupAnswered,
	auth,
}: {
	quic: WebTransportLike;
	/** The broadcasts this side publishes, undefined once the origin ends. */
	advertised: Getter<ReadonlyMap<Path.Valid, unknown> | undefined>;
	grant: Getter<Grant | undefined>;
	setupAnswered: Promise<void>;
	auth?: AuthSession;
}): Promise<void> {
	const closed = quic.closed.then(
		() => "closed" as const,
		() => "closed" as const,
	);
	if ((await Promise.race([setupAnswered.then(() => "ready" as const), closed])) === "closed") return;
	// Ends an authorization wait with the session, without adding a reaction on `closed` per wait.
	const ended = new AbortController();
	void closed.then(() => ended.abort());

	// Every broadcast admitted or reported so far that is still published. Each is judged once: the
	// publisher announces and withdraws it as the grant changes, with nothing more to report.
	const judged = new Set<Path.Valid>();
	const cursor = new RouteCursor();
	for (;;) {
		// After the first answer only new advertisements need judging. A pending
		// authorization has its own grant waiter.
		const current = members(grant, "publish");
		let dispose: Dispose = () => {};
		const woke = new Promise<"changed">((resolve) => {
			const table = advertised.changed(() => resolve("changed"));
			const granted = current ? undefined : changes(grant)?.subscribe(() => resolve("changed"));
			dispose = () => {
				table();
				granted?.();
			};
		});

		const table = advertised.peek();
		if (!table) {
			dispose();
			return;
		}
		if (current) {
			const paths = cursor.read(table);
			if (!paths) {
				for (const path of judged) if (!table.has(path)) judged.delete(path);
			}
			// The tally mutates in place while ready waits. Admit every covered sibling
			// against the same grant before yielding to a possible revocation.
			const pending: Path.Valid[] = [];
			for (const path of paths ?? table.keys()) {
				if (!table.has(path)) {
					judged.delete(path);
					continue;
				}
				if (judged.has(path)) continue;
				if (current.matches(path)) judged.add(path);
				else pending.push(path);
			}
			for (const path of pending) {
				try {
					await auth?.ready(path, "publish", { signal: ended.signal });
				} catch (err) {
					dispose();
					if (ended.signal.aborted) return;
					throw err;
				}
				// The session's close ends the wait without a verdict: nothing left to judge.
				if (auth?.isClosed) {
					dispose();
					return;
				}
				// A broadcast withdrawn during the wait is no longer ours to judge.
				if (!advertised.peek()?.has(path)) continue;
				judged.add(path);
				if (members(grant, "publish")?.matches(path)) continue;
				console.error(`publishing outside our grant: broadcast=${path}`);
			}
		}

		// `race` drops its reaction on `closed` with the rest, which lives for the session.
		const why = await race([woke, closed]);
		dispose();
		if (why === "closed") return;
	}
}

function sameBytes(a: Uint8Array | undefined, b: Uint8Array | undefined): boolean {
	if (a === undefined || b === undefined) return a === b;
	return a.length === b.length && a.every((byte, i) => byte === b[i]);
}
