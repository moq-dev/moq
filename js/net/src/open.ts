import { Duration, sleep } from "@moq/clock";
import { type Getter, race } from "@moq/signals";
import { isFirefox } from "./connection/browser.ts";
import { diagnosticsOf } from "./connection/diagnostics.ts";
import type { Probe, TransportStats } from "./connection/stats.ts";
import { transportStats } from "./connection/stats.ts";
import { transportOf } from "./connection/transport.ts";
import { type Egress, egressOf } from "./egress.ts";
import { StreamCode, StreamCredit, sessionFailure, toTransport } from "./error.ts";

/**
 * The one entry point every stream a session opens goes through.
 *
 * A peer grants a bounded number of concurrent streams in each direction, and an open beyond
 * that waits here for the peer to grant more. Whichever create the transport admits first is
 * handed to the most important open still waiting, ranked by the send order its stream will
 * have, so returning credit goes where it matters rather than to whatever asked first.
 *
 * Every open starts a create of its own, so opens never queue behind each other while credit
 * is free. An open that gives up leaves its create running: the stream goes to the next open
 * in line, or with nobody waiting is kept for the next open to arrive. Only one is kept: any
 * more are reset, returning their credit to the peer.
 *
 * Once the session closes, every open still waiting fails at once, whether or not the transport
 * ever settles its create.
 *
 * A create asks not to wait, so a refusal while the session is open says credit is out, and a
 * create merely slow to return says nothing. From then on one create at a time, for the highest
 * open in line, finds the credit that returns. `@moq/qmux` holds that create until it does.
 * Chrome refuses every create without credit (https://crbug.com/487117768) and reports no
 * credit returning, so the line asks it again after a pause.
 *
 * Chrome ignores a `sendOrder` set after a create, so there a stream handed to another open
 * keeps the send order it was created at.
 *
 * The session also lists the group streams it has open, each with its send order and whether
 * the peer has acknowledged everything written to it. A unidirectional open refused for credit
 * resets the lowest one below it to make room, at most one reset in flight per waiting open,
 * since each frees credit only once the peer's MAX_STREAMS arrives.
 *
 * Firefox alone never refuses: a create without credit stays pending, just as a slow one does.
 * There an open makes room once it has waited {@link PATIENCE}, so a create slower than that
 * resets a stream with credit to spare.
 *
 * Each line counts the streams the transport admits, so an open that must not wait on credit
 * the peer never returns can tell a slow return from none: see {@link STALL}.
 */

const live = Symbol("live");

/**
 * How long an open that watches for a stall waits while its line admits nothing before it
 * takes the peer's credit as held for good, failing with {@link StreamCredit}. Credit returns
 * about a round trip after a stream ends, and a burst of setups gets it back in waves as their
 * temporary streams retire, so this spans many round trips. Checked as it elapses, so an open
 * gives up between one and two of it after the line's last admission. Mirrors the Rust `STALL`.
 */
const STALL = Duration.millis(5_000);

/**
 * How long a create stays pending in Firefox before the peer's credit is taken as out, or a round
 * trip where that is longer. Also the longest pause before asking a browser that refuses again.
 */
const PATIENCE = Duration.millis(100);

/**
 * The first pause before asking a browser that refuses again, or a round trip where that is
 * longer: what a reset stream's credit takes to return. Each pause after it doubles.
 */
const PAUSE = Duration.millis(10);

/** A send order, or a way to read it while it can still move. */
export type Rank = number | (() => number);

interface Waiting<T> {
	rank: () => number;
	resolve: (stream: T) => void;
	reject: (err: unknown) => void;
	/** Aborted once the open leaves the line, ending its wait to make room. */
	left: AbortController;
	/** Whether its create has been pending long enough to take credit as out, in Firefox. */
	impatient: boolean;
}

/** What a line knows of the peer's credit, from how the transport answers its creates. */
type Credit =
	/** Not known to be out: every open has a create of its own. */
	| { state: "free" }
	/** Refused before, and a create now in flight says whether credit has returned. */
	| { state: "asking" }
	/** Out: the create in flight waits for credit to return. */
	| { state: "held" }
	/** Out when last asked, by a transport that cannot wait: ask again once `wake` aborts or a pause ends. */
	| { state: "paused"; wake: AbortController };

/** The transport a line opens its streams on. */
interface Opener<T> {
	quic: WebTransport;
	/** Create a stream, asking the transport to `wait` for credit or refuse without it. */
	create: (sendOrder: number, wait: boolean) => Promise<T>;
	rank: (stream: T, sendOrder: number) => void;
	/** Reset a stream no open took. */
	reset: (stream: T) => void;
	/** Settles once the session closes, after which every create fails. */
	closed: Promise<unknown>;
	/** The round trip time, or undefined before any sample. */
	rtt: () => Promise<Duration | undefined>;
	/** What the line resets to make room. */
	room?: Room;
}

interface Room {
	streams: OpenStreams;
	/** Whether a create without credit stays pending instead of being refused. */
	silent: () => boolean;
}

/** An admitted stream, with the send order it was created at. */
interface Admitted<T> {
	stream: T;
	order: number;
}

/** The opens of one direction waiting for the peer's stream credit. */
class Line<T> {
	readonly #opener: Opener<T>;
	/** In arrival order, which breaks a tie in rank. */
	#waiting: Waiting<T>[] = [];
	/** A stream admitted after the open that created it gave up. */
	#spare?: Admitted<T>;
	/** Creates still waiting on the transport, never more than the opens waiting. */
	#creating = 0;
	/** Streams the transport admitted: the peer's credit returning. */
	#admitted = 0;
	#credit: Credit = { state: "free" };
	/** Whether the transport can hold a create until credit returns: taken so until it refuses one asked to. */
	#waits = true;
	/** How long the next pause is, unless a round trip is longer. */
	#pause = PAUSE;
	/** What every open fails with, once the session closed. */
	#closed?: Error;
	/**
	 * Streams reset to make room whose credit has yet to reach an open, never more than the
	 * opens waiting: the first this many in line are owed one.
	 */
	#resets = 0;

	constructor(opener: Opener<T>) {
		this.#opener = opener;
		const close = (cause: unknown) => {
			this.#closed = sessionFailure(cause);
			// A create still in flight may never settle, so the line does not wait on it.
			while (this.#waiting.length > 0) this.#remove(0).reject(this.#closed);
			this.#wake();
			if (this.#spare) opener.reset(this.#spare.stream);
			this.#spare = undefined;
		};
		opener.closed.then(close, close);
	}

	/**
	 * Wait for a stream at `rank`, read again whenever a stream is handed out, or undefined once
	 * `cancel` settles or aborts first. With `stall`, fail with {@link StreamCredit} once the
	 * line admits nothing for {@link STALL} while it waits.
	 */
	open(rank: Rank): Promise<T>;
	open(rank: Rank, cancel: Promise<unknown> | AbortSignal, stall?: boolean): Promise<T | undefined>;
	async open(rank: Rank, cancel?: Promise<unknown> | AbortSignal, stall = false): Promise<T | undefined> {
		const current = typeof rank === "number" ? () => rank : rank;
		// A caller already cancelled takes nothing, not even a stream that is free now. A signal
		// says so at once, so the open keeps its place in call order. A fresh settled promise,
		// observed after `cancel`, loses only to a cancel already settled.
		if (cancel instanceof AbortSignal) {
			if (cancel.aborted) return undefined;
		} else if (cancel && (await race([cancel, Promise.resolve(live)])) !== live) return undefined;
		if (this.#closed) throw this.#closed;
		if (this.#spare && this.#waiting.length === 0) {
			const spare = this.#spare;
			this.#spare = undefined;
			return this.#handed(spare, current());
		}

		let waiting!: Waiting<T>;
		const ticket = new Promise<T>((resolve, reject) => {
			waiting = { rank: current, resolve, reject, left: new AbortController(), impatient: false };
		});
		this.#waiting.push(waiting);
		if (stall) void this.#stall(waiting);
		// An open ranked above one a reset is owed to takes its place, so that one is owed another.
		this.#makeRoom();
		if (this.#opener.room?.silent()) void this.#impatient(this.#opener.room, waiting);

		// An open that gave up leaves its create running for the next one, so cancellation
		// churn never queues more creates than opens wait.
		if (this.#credit.state === "free" && this.#creating < this.#waiting.length) void this.#ask(current());
		// Credit may have returned since the last refusal, so room is made only on a fresh one.
		this.#wake();

		if (!cancel) return ticket;
		const signalled = cancel instanceof AbortSignal ? aborted(cancel) : undefined;
		// `race`, so a cancel shared across many opens gains no reaction per open.
		let opened: T | undefined;
		try {
			opened = (await race([ticket, signalled?.promise ?? cancel])) as T | undefined;
		} catch (err: unknown) {
			if (this.#leave(waiting)) throw err;
			return ticket;
		} finally {
			signalled?.done();
		}
		if (opened !== undefined || !this.#leave(waiting)) return opened ?? ticket;
		return undefined;
	}

	/** Leave the line, or false once a stream was already handed over. */
	#leave(waiting: Waiting<T>): boolean {
		const index = this.#waiting.indexOf(waiting);
		if (index === -1) return false;
		this.#remove(index);
		return true;
	}

	#remove(index: number): Waiting<T> {
		const [left] = this.#waiting.splice(index, 1);
		left.left.abort();
		// Never more resets owed than opens left to owe them to.
		this.#resets = Math.min(this.#resets, this.#waiting.length);
		return left;
	}

	/** Fail `waiting` once it waits {@link STALL} while the line admits nothing. */
	async #stall(waiting: Waiting<T>) {
		let seen = this.#admitted;
		try {
			for (;;) {
				await sleep(STALL, { signal: waiting.left.signal, ref: false });
				if (this.#admitted === seen) break;
				seen = this.#admitted;
			}
		} catch {
			// Left the line first.
			return;
		}
		if (this.#leave(waiting)) {
			diagnosticsOf(this.#opener.quic)?.record("credit_stall", "stream credit stalled");
			waiting.reject(new StreamCredit());
		}
	}

	/** Take credit as out once `waiting` has waited {@link PATIENCE} with its create still pending. */
	async #impatient(room: Room, waiting: Waiting<T>) {
		try {
			const rtt = await this.#opener.rtt();
			if (waiting.left.signal.aborted) return;
			await sleep(rtt?.max(PATIENCE) ?? PATIENCE, { signal: waiting.left.signal, ref: false });
		} catch {
			// Left the line first.
			return;
		}
		if (!room.silent()) return;
		waiting.impatient = true;
		this.#makeRoom();
	}

	/** The opens in line, the highest rank first and the earliest arrival among equals. */
	#ranked(): { rank: number; impatient: boolean }[] {
		return this.#waiting
			.map((waiting) => ({ rank: waiting.rank(), impatient: waiting.impatient }))
			.sort((a, b) => b.rank - a.rank);
	}

	/**
	 * Reset the lowest open group stream below each waiting open not yet owed a reset, where
	 * credit is known to be `out` or the open has waited long enough to take it so. Returns
	 * whether it reset any.
	 */
	#makeRoom(out = this.#credit.state === "held"): boolean {
		if (!this.#opener.room) return false;
		const owed = this.#ranked()
			.slice(this.#resets)
			.filter((waiting) => out || waiting.impatient)
			.map((waiting) => waiting.rank);
		if (owed.length === 0) return false;
		const open = this.#opener.room.streams.list();
		let reset = false;
		for (const rank of owed) {
			const lowest = open.shift();
			// The opens behind rank lower still.
			if (!lowest || lowest.sendOrder >= rank) break;
			diagnosticsOf(this.#opener.quic)?.preempt(lowest.sendOrder, rank);
			lowest.preempt();
			this.#resets++;
			reset = true;
		}
		return reset;
	}

	/** Create a stream at `order`, waiting for credit with `wait`. */
	async #ask(order: number, wait = false) {
		this.#creating++;
		let stream: T;
		try {
			stream = await this.#opener.create(order, wait);
		} catch {
			// A closing session fails its creates just before it settles `closed`.
			await Promise.resolve();
			this.#creating--;
			this.#refuse(wait);
			return;
		}
		this.#creating--;
		this.#admit({ stream, order });
	}

	/** Ask for the highest open in line, or take credit as free again once nobody waits. */
	#next(wait = false) {
		const [first] = this.#ranked();
		if (!first) {
			this.#credit = { state: "free" };
			return;
		}
		this.#credit = { state: wait ? "held" : "asking" };
		void this.#ask(first.rank, wait);
	}

	/** End a pause early. */
	#wake() {
		if (this.#credit.state === "paused") this.#credit.wake.abort();
	}

	/** Ask again after about a round trip, and up to {@link PATIENCE} later each time it is refused. */
	async #retry() {
		const wake = new AbortController();
		this.#credit = { state: "paused", wake };
		const rtt = (await this.#opener.rtt()) ?? Duration.ZERO;
		const pause = this.#pause.max(rtt);
		try {
			await sleep(pause, { signal: wake.signal, ref: false });
			this.#pause = pause.mul(2).min(PATIENCE);
		} catch {
			// Woken early, by an open joining or the session closing: this pause never ran out.
		}
		this.#next();
	}

	/** Hand an admitted stream to the highest ranked open in line, or keep one for the next. */
	#admit(admitted: Admitted<T>) {
		this.#admitted++;
		this.#pause = PAUSE;
		let best = -1;
		let order = 0;
		for (let i = 0; i < this.#waiting.length; i++) {
			const rank = this.#waiting[i].rank();
			if (best === -1 || rank > order) {
				best = i;
				order = rank;
			}
		}
		if (best === -1) {
			if (this.#spare || this.#closed) this.#opener.reset(admitted.stream);
			else this.#spare = admitted;
			this.#credit = { state: "free" };
			return;
		}
		// Whichever open the credit reaches, a reset's credit may be the one it took.
		this.#resets = Math.max(this.#resets - 1, 0);
		const next = this.#remove(best);
		// Credit is returning, though maybe not enough for the rest of the line.
		if (this.#credit.state !== "free" && this.#creating === 0) this.#next();
		// A rank read again may have moved an impatient open out of those still owed a reset.
		this.#makeRoom();
		next.resolve(this.#handed(admitted, order));
	}

	/** A create failed: the session closed, or the peer's credit is out. */
	#refuse(waited: boolean) {
		if (this.#closed) return;
		if (waited) this.#waits = false;
		if (this.#credit.state === "free") this.#credit = { state: "asking" };
		// The creates still in flight say whether credit returned since.
		if (this.#creating > 0) return;
		// A reset stream's credit is due in about a round trip, however long the line has waited.
		if (this.#makeRoom(true)) this.#pause = PAUSE;
		if (this.#waits || this.#waiting.length === 0) this.#next(true);
		else void this.#retry();
	}

	#handed(admitted: Admitted<T>, sendOrder: number): T {
		if (admitted.order !== sendOrder) this.#opener.rank(admitted.stream, sendOrder);
		return admitted.stream;
	}
}

/** Resolve once `signal` aborts, until `done` stops listening, so a long-lived signal gathers no listeners. */
function aborted(signal: AbortSignal): { promise: Promise<void>; done: () => void } {
	const { promise, resolve } = Promise.withResolvers<void>();
	const onAbort = () => resolve();
	signal.addEventListener("abort", onAbort, { once: true });
	return { promise, done: () => signal.removeEventListener("abort", onAbort) };
}

type SendStream = WritableStream<Uint8Array> & { sendOrder?: number };

/** One of a session's open group streams. */
export interface OpenStream {
	/** The send order the stream has now, where HIGHER values are sent first. */
	readonly sendOrder: number;
	/**
	 * Whether the peer has acknowledged every byte written to it so far, or undefined when the
	 * transport cannot tell.
	 */
	acknowledged(): Promise<boolean | undefined>;
	/** Reset the stream to make room for a higher one, failing its writer as too far behind. */
	preempt(): void;
}

/** The group streams a session has open, from when each opens until it is closed or reset. */
export class OpenStreams {
	readonly #open = new Set<OpenStream>();

	add(stream: OpenStream) {
		this.#open.add(stream);
	}

	delete(stream: OpenStream) {
		this.#open.delete(stream);
	}

	/** The open group streams, the lowest send order first, and the earliest opened among equals. */
	list(): OpenStream[] {
		return [...this.#open].sort((a, b) => a.sendOrder - b.sendOrder);
	}
}

/** The lines of one session's opens, and the group streams it has open. */
export interface Lines {
	/** The dial's shared sample, only while negotiating SETUP. @internal */
	initial?: Promise<TransportStats | undefined>;
	uni: Line<SendStream>;
	bi: Line<WebTransportBidirectionalStream>;
	streams: OpenStreams;
	/** What the send streams still owe, including those finished but not yet delivered. */
	egress: Egress;
	/** The peer's PROBE estimates, whose RTT stands in for a transport that reports none. */
	probe?: Getter<Probe>;
}

/**
 * What a create asks of the transport, noting whether the transport reads `waitUntilAvailable`.
 *
 * A class rather than a literal with its own getter: V8 keeps a literal getter's closure in the
 * hidden class it caches for the literal, which would hold the last session here after it closed.
 */
class CreateOptions {
	sendOrder?: number;
	readonly #wait: boolean;
	readonly #read: () => void;

	constructor(wait: boolean, read: () => void) {
		this.#wait = wait;
		this.#read = read;
	}

	get waitUntilAvailable(): boolean {
		this.#read();
		return this.#wait;
	}
}

const sessions = new WeakMap<WebTransport, Lines>();

/** The lines `quic`'s opens wait in, and its open group streams, shared by everything opening on it. */
export function lines(quic: WebTransport): Lines {
	const lines = sessions.get(quic);
	if (lines) return lines;
	const websocket = transportOf(quic) === "websocket";
	const streams = new OpenStreams();
	// Firefox never reads `waitUntilAvailable`, so a create without credit stays pending unsaid,
	// until a version reads it and refuses as asked.
	let silent = !websocket && isFirefox();
	// `@types/web` doesn't declare `waitUntilAvailable` yet. 0 is the transport's default order,
	// so it is left unset.
	const options = (sendOrder: number, wait: boolean) => {
		const options = new CreateOptions(wait, () => {
			silent = false;
		});
		if (sendOrder !== 0) options.sendOrder = sendOrder;
		return options;
	};
	const closed = quic.closed;
	const unused = () => toTransport(StreamCode.Cancel, "unused stream");
	const rtt = async () => {
		// A zero RTT is a transport that has not sampled yet.
		const sampled = (rtt?: Duration) => (rtt?.isZero() ? undefined : rtt);
		return sampled((await transportStats(quic, session.initial)).rtt) ?? sampled(session.probe?.peek().rtt);
	};
	const session: Lines = {
		uni: new Line({
			quic,
			create: (sendOrder, wait) =>
				quic.createUnidirectionalStream(options(sendOrder, wait)) as Promise<SendStream>,
			rank: (stream, sendOrder) => {
				stream.sendOrder = sendOrder;
			},
			reset: (stream) => {
				stream.abort(unused()).catch(() => {});
			},
			closed,
			rtt,
			room: { streams, silent: () => silent },
		}),
		bi: new Line({
			quic,
			create: (sendOrder, wait) => quic.createBidirectionalStream(options(sendOrder, wait)),
			rank: (stream, sendOrder) => {
				(stream.writable as SendStream).sendOrder = sendOrder;
			},
			reset: (stream) => {
				stream.writable.abort(unused()).catch(() => {});
				stream.readable.cancel(unused()).catch(() => {});
			},
			closed,
			rtt,
		}),
		streams,
		egress: egressOf(quic),
	};
	sessions.set(quic, session);
	return session;
}
