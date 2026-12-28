import { type Getter, Signal } from "@moq/signals";
import { type Grant, type Handle, Unsupported } from "../auth.ts";
import { AuthSession, ending, type Pending, renewCarried } from "../auth_session.ts";
import { error } from "../error.ts";
import { wireOf } from "../wire.ts";
import type { Session } from "./session.ts";

/** What one dial presents, decided from its URL, the offered versions, and the tokens. @internal */
export interface Presentation {
	/** The URL to dial, carrying the connection credential when an offered version has no SETUP token. */
	url: URL;
	/** The token SETUP carries, unless the URL brought its own credential. */
	setup?: string;
	/** The credential the connection presents, from the URL or SETUP. Never also presented on AUTH. */
	connection?: string;
	/** Whether the URL carries it for a relay that takes no token of its own, so its replacements wait for the next dial instead of riding AUTH. */
	carried?: boolean;
}

/** Where a dial carries its connection credential. @internal */
export interface Carrier {
	/** Whether every offered version carries a SETUP token, so the URL needs none. */
	setupToken: boolean;
	/** Whether the URL's `auth` parameter carries it in place of SETUP and `jwt`. */
	urlAuth?: boolean;
}

/**
 * Decide what one dial presents.
 *
 * A peer-supplied GOAWAY URL that carries a `jwt` keeps it (a per-peer credential), so every
 * token rides AUTH. A caller-configured URL carrying `jwt` is rejected alongside tokens.
 * Otherwise the first token is the connection credential: it rides the URL's `auth`
 * parameter alone when the carrier asks, else SETUP, and the URL's `jwt` too when no `setupToken`
 * is carried, since the URL is fixed before the version is negotiated.
 *
 * @internal
 */
export function credential(url: URL, tokens: readonly string[], carrier: Carrier): Presentation {
	const jwt = urlJwt(url);
	if (jwt) return { url, connection: jwt };
	const first = tokens[0];
	if (carrier.urlAuth) {
		// Even with no token yet, so one that arrives later waits for the next dial.
		const carried = { url, carried: true };
		return first === undefined ? carried : { ...carried, url: withAuth(url, first), connection: first };
	}
	if (first === undefined) return { url };
	return { url: carrier.setupToken ? url : withJwt(url, first), setup: first, connection: first };
}

/**
 * Decide what a dial to the WebSocket fallback's own URL presents.
 *
 * The fallback presents the credential its URL decides, never one taken from the primary:
 * its own `jwt`, else the primary URL's `jwt`, else the configured tokens as {@link credential}
 * decides them.
 *
 * @internal
 */
export function fallback(primary: URL, url: URL, tokens: readonly string[], carrier: Carrier): Presentation {
	const inherited = urlJwt(primary);
	if (inherited && !urlJwt(url)) return credential(withJwt(url, inherited), tokens, carrier);
	return credential(url, tokens, carrier);
}

/** The first non-empty `jwt` the URL carries, matching moq-net's `auth::jwt`. */
function urlJwt(url: URL): string | undefined {
	return url.searchParams.getAll("jwt").find((jwt) => jwt !== "");
}

/**
 * `url` with `jwt` appended to its query. A lone empty `jwt` is dropped first, since the service
 * reads it as no credential but refuses it beside a second one; any other `jwt` stays, so a
 * duplicate is still refused.
 *
 * @internal
 */
function withJwt(url: URL, jwt: string): URL {
	const next = new URL(url);
	const existing = next.searchParams.getAll("jwt");
	if (existing.length === 1 && existing[0] === "") next.searchParams.delete("jwt");
	next.searchParams.append("jwt", jwt);
	return next;
}

/** `url` with `auth` set to the credential, replacing any it carried, so it never repeats. */
function withAuth(url: URL, credential: string): URL {
	const next = new URL(url);
	next.searchParams.set("auth", credential);
	return next;
}

/**
 * The tokens to hold on their own AUTH streams, each once. A credential the URL carries takes
 * no token of the relay's own kind, so its replacement is no AUTH token either: the next dial
 * presents it.
 *
 * @internal
 */
export function extra(credential: Presentation, tokens: readonly string[]): string[] {
	const reserved = credential.carried ? tokens[0] : undefined;
	return [...new Set(tokens)].filter((token) => token !== credential.connection && token !== reserved);
}

/**
 * Where the peer stands on one configured token, from `Connection.watch`. Mirrors the Rust
 * `moq_net::auth::TokenStatus`.
 */
export interface TokenStatus {
	/**
	 * The peer's latest verdict: undefined while it has none, such as before the first dial,
	 * `null` once granted, in band or as the connection credential a dial carried, and an error
	 * once it ends: the refusal or revocation, `Unsupported` when the session cannot carry it in
	 * band, the close of a session that never answered the connection credential it carried, the
	 * peer refusing a dial before any session (a typed `Unauthorized` close) for the connection
	 * credential that dial carried, or the handle's end for a token held in band. Any other dial
	 * that fails before it yields a session answers nothing here: `answered()` reports it.
	 */
	readonly verdict: Error | null | undefined;
	/** Its own grant on the live session: undefined until the peer grants it in band, while no session is live, and once it ends. */
	readonly grant: Grant | undefined;
}

interface Entry {
	auth?: Pending;
	pending: boolean;
	/** Withdrawn by us, so its rejected answer is no refusal. */
	withdrawn: boolean;
	/** The peer's first verdict: `null` once granted, its refusal, or undefined while unanswered. */
	answer?: Error | null | "requests";
	/** Why the peer ended the token for good: its refusal or revocation, or the handle's end. */
	end?: Error;
}

/**
 * The configured tokens an auth handle holds on their own AUTH streams, beside the
 * latest dial's connection credential. A handle shared across reconnects keeps them on
 * every session it backs.
 *
 * A change presents the new tokens at once and withdraws the granted ones they replace only
 * after every new one has its answer, so the grant never narrows in between.
 *
 * @internal
 */
export class Held {
	#handle: Handle | AuthSession;
	#credential: Presentation;
	#entries = new Map<string, Entry>();
	#carried?: Entry;
	#unsupported = new Unsupported();
	#retiring: [string, Entry][] = [];
	#changed = new Signal(0);

	constructor(handle: Handle | AuthSession, credential: Presentation) {
		this.#handle = handle;
		this.#credential = credential;
	}

	/** Bumps whenever a held token is answered or ends. */
	get changed(): Signal<number> {
		return this.#changed;
	}

	/** The credential the latest dial presented as the connection's, which no AUTH stream carries. */
	get connection(): string | undefined {
		return this.#credential.connection;
	}

	/** Whether `token` rides its own AUTH stream. */
	has(token: string): boolean {
		return this.#entries.has(token);
	}

	/**
	 * The peer's first verdict on held `token`: `null` once granted in band, its refusal, or
	 * undefined while it has none. A request can succeed under the old grant until redial.
	 */
	verdict(token: string): Error | null | undefined {
		const entry = this.#entries.get(token);
		return entry && this.#answer(entry);
	}

	#answer(entry: Entry): Error | null | undefined {
		if (entry.answer === "requests") return entry === this.#carried ? undefined : this.#unsupported;
		return entry.answer;
	}

	/** Where the peer stands on `token` while it rides its own AUTH stream, or while it retires there with `retiring`. */
	status(token: string, retiring = false): TokenStatus | undefined {
		const entry = retiring
			? this.#retiring.find(([replaced]) => replaced === token)?.[1]
			: this.#entries.get(token);
		if (!entry) return undefined;
		const grant = entry.auth?.grant.peek();
		// Granted in band by some session, whatever an earlier one first answered.
		return { verdict: entry.end ?? (grant || entry.auth?.inband ? null : this.#answer(entry)), grant };
	}

	/** Why the peer ended the first of `tokens` that is held, for good. */
	ended(tokens: readonly string[]): Error | undefined {
		for (const token of tokens) {
			const end = this.#entries.get(token)?.end;
			if (end) return end;
		}
		return undefined;
	}

	/** A disconnected session cannot renew, but its pending primary can become an extra. */
	retainPrimary(primary: string | undefined): void {
		if (primary === undefined || this.#entries.get(primary) !== this.#carried) this.#carried = undefined;
	}

	/** A new dial on the handle, whose credential decides which tokens ride AUTH. */
	dialed(credential: Presentation, tokens: readonly string[]) {
		this.#credential = credential;
		this.#carried = undefined;
		this.update(tokens);
	}

	/** Hold exactly `tokens`, other than the connection credential. */
	update(tokens: readonly string[], renew = false) {
		const next = new Map<string, Entry>();
		for (const token of extra(this.#credential, tokens)) {
			next.set(token, this.#entries.get(token) ?? this.#present(token));
		}
		for (const [token, entry] of this.#entries) {
			if (next.has(token)) continue;
			// Only a granted token keeps the grant wide; one refused or still unanswered, such as
			// one retrying while its backend fails, is withdrawn at once so repeated updates never
			// pile up retrying streams.
			if (entry.auth?.held) this.#retiring.push([token, entry]);
			else this.#withdraw(entry);
		}
		this.#entries = next;
		// A signed set's own session is never renewed: its tokens belong to its dial.
		if (renew && !(this.#handle instanceof AuthSession)) {
			const first = tokens[0];
			const entry = first === undefined ? undefined : next.get(first);
			// A draining session takes no renewals. Changing extras cannot answer its pending primary.
			if (renewCarried(this.#handle, first, entry?.auth)) this.#carried = entry;
			else if (entry !== this.#carried) this.#carried = undefined;
		}
		this.#changed.update((n) => n + 1);
		this.#settle();
	}

	#present(token: string): Entry {
		const entry: Entry = { pending: true, withdrawn: false };
		const refused = (err: unknown) => {
			if (entry.withdrawn) return;
			if (err instanceof Unsupported) console.debug("the peer takes no tokens in band");
			else console.warn("a configured token was refused:", err);
		};
		let auth: Pending;
		try {
			// Registered synchronously, so a request sent right after waits on its answer.
			auth = this.#handle.present(token);
		} catch (err) {
			refused(err);
			entry.answer = error(err);
			entry.end = entry.answer;
			entry.pending = false;
			return entry;
		}
		entry.auth = auth;
		auth.answered
			.then(
				() => {
					entry.answer = auth.inband ? null : "requests";
				},
				(err: unknown) => {
					entry.answer = error(err);
					refused(err);
				},
			)
			.finally(() => {
				entry.pending = false;
				this.#changed.update((n) => n + 1);
				this.#settle();
			});
		// Withdrawn by us, it ends with no verdict of the peer's.
		void auth.closed.then((end) => {
			if (entry.withdrawn || (end === null && this.#handle instanceof AuthSession)) return;
			entry.end = end ?? new Error("the peer ended the token");
			this.#changed.update((n) => n + 1);
		});
		return entry;
	}

	#withdraw(entry: Entry) {
		entry.withdrawn = true;
		entry.auth?.close();
	}

	#settle() {
		if (this.#retiring.length === 0 || [...this.#entries.values()].some((entry) => entry.pending)) return;
		for (const [, entry] of this.#retiring) this.#withdraw(entry);
		this.#retiring = [];
		this.#changed.update((n) => n + 1);
	}
}

// The tokens each auth handle holds, so a handle shared across reconnects holds them once
// and a reconnecting wrapper can update them.
const held = new WeakMap<Handle, Held>();
const signed = new WeakMap<Session, Held>();

/** Present `tokens` on `connection`, beside the credential its dial carried. @internal */
export function hold(connection: Session, credential: Presentation, tokens: readonly string[], isolated = false): Held {
	if (isolated) {
		const local = new Held(wireOf(connection).auth, credential);
		local.update(tokens);
		signed.set(connection, local);
		return local;
	}
	const existing = held.get(connection.auth);
	if (existing) {
		existing.dialed(credential, tokens);
		return existing;
	}
	const tokensHeld = new Held(connection.auth, credential);
	tokensHeld.update(tokens);
	held.set(connection.auth, tokensHeld);
	return tokensHeld;
}

/** The tokens `connection` holds, if it was dialed with any. @internal */
export function heldOf(connection: Session): Held | undefined {
	return signed.get(connection) ?? held.get(connection.auth);
}

/** The latest dial's session, whose own answer to the connection credential counts. */
interface Connected {
	credential: Getter<Error | null | undefined>;
	/** The connection credential's own grant on that session. */
	grant: Getter<Grant | undefined>;
	/** Why the session closed, once it did. */
	closed?: Error;
}

/**
 * The peer's verdict on the tokens a connection last set, across its reconnects, like Rust's
 * `Tokens::poll_answered`.
 *
 * It covers the tokens the latest set newly presented, or the initial ones before any set: each
 * is granted in band, or is the connection credential a dial carried and the peer accepted.
 * A token the set kept, the connection credential included, counts only once the peer refuses
 * it. The first verdict is the answer, and nothing is re-checked after it: a later revocation, or
 * a new session that refuses a token an earlier one granted, changes nothing.
 *
 * @internal
 */
export class Verdict {
	#source?: Getter<readonly string[]>;
	#tokens: readonly string[];
	// The tokens the latest set newly presented whose verdict is not yet known.
	#fresh: string[];
	// The first verdict on the latest set: null once granted.
	#latched?: { outcome: Error | null };
	// The connection credential the latest dial presented, once it connected or the peer refused it.
	#dialed?: string;
	#connected?: Connected;
	// The peer's refusal of the latest dial before any session, which answers its connection credential.
	#refused?: Error;
	#held?: Held;
	// Why the loop ended, which answers a set no session will.
	#closed?: Error;
	// Why the loop stopped retrying its URL, such as a refused first dial: no session will answer
	// until a new key dials, so a waiting set fails with it, but it is no verdict to latch.
	#gaveUp?: Error;
	// Bumped whenever an input changes, so a waiting answer looks again.
	#epoch = new Signal(0);
	#stops: (() => void)[] = [];
	// Stops watching the latest session's credential.
	#unwatch?: () => void;

	constructor(source: Getter<readonly string[]> | undefined, handle: Handle) {
		this.#source = source;
		this.#tokens = source?.peek() ?? [];
		this.#fresh = [...new Set(this.#tokens)];
		this.#stops.push(
			ending(handle).subscribe((err) => {
				if (err) this.#end(err);
			}),
		);
	}

	/** Resolve once the peer first answers the latest set: rejects with its refusal, `Unsupported` when a session cannot carry a token in band, or the connection's end. */
	async answered(): Promise<void> {
		for (;;) {
			this.#sync();
			this.#record();
			if (this.#latched) {
				if (this.#latched.outcome) throw this.#latched.outcome;
				return;
			}
			if (this.#gaveUp) throw this.#gaveUp;
			await this.#epoch.changed();
		}
	}

	/** A dial starts: its session answers the connection credential from here, so the last one's answer is kept first. */
	dialing(): void {
		this.#sync();
		this.#record();
		this.#gaveUp = undefined;
		this.#dialed = undefined;
		this.#connected = undefined;
		this.#refused = undefined;
		if (!this.#source) this.#held = undefined;
		this.#release();
		this.#notify();
	}

	/** Each signed set needs a fresh verdict, even when the signer repeats a token. */
	signed(tokens: readonly string[]): void {
		this.#tokens = tokens;
		this.#fresh = [...new Set(tokens)];
		this.#latched = undefined;
		this.#notify();
	}

	/** The peer refused the latest dial with `err` before any session, which answers the connection credential `connection` it carried. */
	refused(connection: string, err: Error): void {
		this.#sync();
		this.#record();
		this.#dialed = connection;
		this.#refused = err;
		this.#notify();
	}

	/** The latest dial built `session`, even one that already closed: that close may be its answer. */
	connected(session: Session): void {
		this.#sync();
		this.#record();
		this.#release();
		const held = heldOf(session);
		if (held && this.#source && held !== this.#held) this.#stops.push(held.changed.subscribe(() => this.#notify()));
		this.#held = held;
		this.#dialed = held?.connection;
		const auth = wireOf(session).auth;
		const connected: Connected = { credential: auth.credential, grant: auth.credentialGrant };
		this.#connected = connected;
		const stop = connected.credential.subscribe(() => this.#notify());
		const stopExtras = this.#source ? undefined : held?.changed.subscribe(() => this.#notify());
		this.#unwatch = () => {
			stop();
			stopExtras?.();
		};
		void session.closed.then((end) => {
			// The close is the answer of a session still unanswered: the loop redials with the same credential.
			connected.closed = end ?? new Error("the session closed before the peer accepted its credential");
			if (this.#connected === connected) this.#notify();
		});
		this.#notify();
	}

	/** The loop stopped retrying its URL with `err`, which fails a set still waiting for a session. */
	gaveUp(err: Error): void {
		this.#gaveUp = err;
		this.#notify();
	}

	/** Bumps whenever a token's verdict may have changed, for {@link status} readers. */
	get epoch(): Getter<number> {
		return this.#epoch;
	}

	/**
	 * Where the peer stands on `token`: held on its own AUTH stream (a retiring one included while
	 * its grant is held), or the connection credential the latest dial carried. Anything else
	 * reads as unanswered with no grant.
	 */
	status(token: string): TokenStatus {
		// A refused dial never refreshes Held, so its credential can still be pending there.
		if (this.#dialed !== undefined && token === this.#dialed) {
			return { verdict: this.#credential(), grant: this.#connected?.grant.peek() };
		}
		return this.#held?.status(token) ?? this.#held?.status(token, true) ?? { verdict: undefined, grant: undefined };
	}

	/** The tokens the source holds may have changed, such as a set the effect has yet to see. */
	refresh(): void {
		this.#notify();
	}

	/** The loop ended with `err`, which answers a set no session will. */
	#end(err: Error): void {
		this.#sync();
		this.#record();
		this.#closed ??= err;
		this.#release();
		for (const stop of this.#stops.splice(0)) stop();
		this.#notify();
	}

	/** Take the tokens the source holds now, before an effect would have. */
	#sync(): void {
		if (!this.#source) return;
		const tokens = this.#source.peek();
		if (tokens === this.#tokens || sameTokens(tokens, this.#tokens)) return;
		const kept = new Set(this.#tokens);
		// A token still waiting on its verdict stays fresh when the new set keeps it.
		const fresh = [...new Set(tokens)].filter(
			(token) => !kept.has(token) || (this.#fresh.includes(token) && this.#verdict(token) === undefined),
		);
		this.#held?.retainPrimary(tokens[0]);
		this.#fresh = fresh;
		this.#tokens = tokens;
		this.#latched = undefined;
	}

	#release(): void {
		this.#unwatch?.();
		this.#unwatch = undefined;
	}

	#notify(): void {
		this.#sync();
		this.#record();
		this.#epoch.update((n) => n + 1);
	}

	/** The connection credential the latest dial presented, when the tokens still name it. */
	#named(): string | undefined {
		const connection = this.#dialed;
		return connection !== undefined && this.#tokens.includes(connection) ? connection : undefined;
	}

	/** The peer's verdict on the connection credential: `null` once accepted, undefined while it has none or no session is live. */
	#credential(): Error | null | undefined {
		const connected = this.#connected;
		if (!connected) return this.#refused;
		// A session closed before the peer answered is cut off: its close is the answer.
		const own = connected.credential.peek();
		return own !== undefined ? own : connected.closed;
	}

	/** The peer's verdict on `token` of the latest set, undefined while it has none. */
	#verdict(token: string): Error | null | undefined {
		if (this.#held?.has(token)) return this.#held.verdict(token);
		// Not presented until the first dial.
		return this.#named() === token ? this.#credential() : undefined;
	}

	/** The answer to the latest set: the first refusal of any token it names, or `null` once every fresh token is granted. Undefined while one still waits. */
	#answer(): Error | null | undefined {
		if (this.#latched) return this.#latched.outcome;
		if (this.#closed) return this.#closed;
		const ended = this.#held?.ended(this.#tokens);
		if (ended) return ended;
		const credential = this.#named() === undefined ? undefined : this.#credential();
		if (credential) return credential;
		let waiting = false;
		for (const token of this.#fresh) {
			const verdict = this.#verdict(token);
			if (verdict) return verdict;
			if (verdict === undefined) waiting = true;
		}
		return waiting ? undefined : null;
	}

	/** Keep each verdict the latest set has so far, before a dial, a new session, or a dropped one takes away where it came from. */
	#record(): void {
		if (this.#latched) return;
		const outcome = this.#answer();
		if (outcome !== undefined) {
			if (outcome === null) this.#fresh = [];
			this.#latched = { outcome };
			return;
		}
		this.#fresh = this.#fresh.filter((token) => this.#verdict(token) !== null);
	}
}

function sameTokens(a: readonly string[], b: readonly string[]): boolean {
	return a.length === b.length && a.every((token, i) => token === b[i]);
}
