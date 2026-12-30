import { type ClaimOptions, Claims } from "./claims.ts";
import {
	LinkError,
	ResetCode,
	ResetError,
	resetCode,
	streamCode,
	toReset,
	transportReason,
	violation,
} from "./error.ts";
import { concat, Reader } from "./io.ts";
import { anyCovers, check, covers, parts } from "./path.ts";
import { type Handler, type Opened, type Port, type Service, ServiceId } from "./service.ts";
import type { BidirectionalStream } from "./transport.ts";
import { checkIdentity, decodeAnswer, decodeDial, Encoder, encodeAnswer, encodeDial } from "./wire.ts";

/** Tunnels the peer may have open at once here, past which it hears `NoCapacity`. */
const MAX_INCOMING = 1024;

/** Why a tunnel never opened. Codes from `0x40` up are the application's. */
export const RefuseCode = {
	/** No reason given. */
	Refused: 0x0,
	/** The dialer may not dial the path. */
	Unauthorized: 0x1,
	/** Nobody reachable accepts the path. */
	Unroutable: 0x2,
	/** The accepting end has no room for another tunnel now. */
	NoCapacity: 0x3,
	/** The accepting end does not speak the protocol asked for. */
	UnsupportedProtocol: 0x4,
	/** What was said of the dialer breaks a rule. */
	InvalidMetadata: 0x5,
} as const;

const KNOWN: ReadonlySet<number> = new Set(Object.values(RefuseCode));

/** The tunnel never opened, so the same bytes may be sent elsewhere. */
export class Refused extends Error {
	/** Why, a {@link RefuseCode} or a code of the application's. */
	readonly code: number;

	constructor(code: number) {
		super(`tunnel refused: 0x${code.toString(16)}`);
		this.name = "Refused";
		this.code = code;
	}
}

/** How to dial a tunnel. */
export interface DialOptions {
	/** Reach only the claim of this identity, rather than the best one of the path. */
	identity?: string;
	/** What the two ends speak inside, such as `http/1.1`, at most 256 bytes. */
	protocol?: string;
}

/**
 * Both directions of a tunnel. Each errors with a `ResetError` once it is reset, which its `abort`
 * and `cancel` do to the other end with the code of the `ResetError` they are given.
 */
export interface Tunnel {
	/** The bytes of the other end. */
	readonly readable: ReadableStream<Uint8Array>;
	/** The bytes sent to it. */
	readonly writable: WritableStream<Uint8Array>;
}

/**
 * A tunnel dialed from here. What is written leaves at once, without waiting for an answer, and
 * cancelling `readable` before there is one hangs up.
 */
export interface Dialed extends Tunnel {
	/** Resolves once the other end accepted. Rejects with {@link Refused}, or a `ResetError` if it was cut. */
	readonly accepted: Promise<void>;
}

/** A tunnel that awaits an answer from here. */
export interface Incoming {
	/** The path dialed. */
	readonly path: string;
	/** The prefix accepted here that it came for. */
	readonly prefix: string;
	/** What the dialer speaks inside, or empty when it does not say. */
	readonly protocol: string;
	/** What the relay says of who dials, or undefined when it says nothing. */
	readonly metadata?: ReadonlyMap<string, string>;
	/**
	 * What the dialer sends, which may be read before the answer but not acted on: a dialer that is
	 * refused may send the same bytes elsewhere.
	 */
	readonly readable: ReadableStream<Uint8Array>;
	/** Aborted once the tunnel ended without an answer, as when the dialer hangs up. */
	readonly signal: AbortSignal;
	/** Open the tunnel. It takes one answer. */
	accept(): Tunnel;
	/** Refuse the tunnel, for a {@link RefuseCode} or a code of the application's. */
	refuse(code?: number): void;
}

/** Takes the tunnels dialed beneath a prefix, in order, until it is closed. */
export interface Acceptor extends AsyncIterable<Incoming> {
	/** Every path from here down. */
	readonly prefix: string;
	/** What tells it from others accepting the same prefix. */
	readonly identity: string;
	/** The next tunnel, or undefined once closed. */
	next(): Promise<Incoming | undefined>;
	/** Withdraw the prefix, and refuse the tunnels nobody took. Those taken go on. */
	close(): void;
}

/** One direction or both of a tunnel, over its raw stream once that is open. */
class Pipe {
	readonly path: string;
	/** The grant right the peer needs for it, which cuts it once lost. */
	readonly right: "dial" | "accept";
	readonly readable: ReadableStream<Uint8Array>;
	readonly writable: WritableStream<Uint8Array>;
	/** Aborted once both directions ended. */
	readonly ended = new AbortController();
	/** Why this end cut it, if it did. */
	cause?: Error;

	readonly #raw: Promise<Raw>;
	/** Until it resolves nothing reads, and cancelling ends both directions. */
	readonly #answered: Promise<unknown>;
	#awaiting = true;
	#reading = true;
	#writing = true;
	#incoming!: ReadableStreamDefaultController<Uint8Array>;
	#outgoing!: WritableStreamDefaultController;

	constructor(path: string, right: "dial" | "accept", raw: Promise<Raw>, answered: Promise<unknown>) {
		this.path = path;
		this.right = right;
		this.#raw = raw;
		this.#answered = answered;
		answered.then(
			() => {
				this.#awaiting = false;
			},
			() => {},
		);
		this.readable = new ReadableStream<Uint8Array>(
			{
				start: (controller) => {
					this.#incoming = controller;
				},
				pull: () => this.#pull(),
				cancel: (reason) => {
					if (this.#awaiting) this.cut(resetCode(reason));
					else this.#stop(resetCode(reason));
				},
			},
			// The transport's window is the only buffer.
			{ highWaterMark: 0 },
		);
		this.writable = new WritableStream<Uint8Array>({
			start: (controller) => {
				this.#outgoing = controller;
				// `abort` below waits for a write in flight, which a peer that stopped reading never lets end.
				controller.signal.addEventListener("abort", () => this.#reset(resetCode(controller.signal.reason)));
			},
			write: async (chunk) => {
				const { writer } = await this.#raw;
				await writer.write(chunk).catch(fail);
			},
			close: async () => {
				const { writer } = await this.#raw;
				await writer.close().catch(fail);
				this.#wrote();
			},
			abort: async (reason) => this.#reset(resetCode(reason)),
		});
		// The peer may stop reading while nothing is written.
		raw.then(({ writer }) => writer.closed.catch((err) => this.#stopped(toReset(err))), ignore);
	}

	async #pull(): Promise<void> {
		await this.#answered;
		let chunk: Uint8Array | undefined;
		try {
			chunk = await (await this.#raw).reader.chunk();
		} catch (err) {
			this.#read();
			throw toReset(err);
		}
		if (chunk) return this.#incoming.enqueue(chunk);
		if (!this.#reading) return;
		this.#incoming.close();
		this.#read();
	}

	#stop(code: number): void {
		if (!this.#reading) return;
		this.#read();
		void this.#raw.then(({ reader }) => reader.cancel(transportReason(code)), ignore);
	}

	#reset(code: number): void {
		if (!this.#writing) return;
		this.#wrote();
		void this.#raw.then((raw) => reset(raw, code), ignore);
	}

	#stopped(err: ResetError): void {
		if (!this.#writing) return;
		this.#wrote();
		this.#outgoing.error(err);
	}

	/** End both directions here, for `err`, without a word to the peer. */
	fail(err: Error): void {
		this.cause ??= err;
		if (this.#reading) {
			this.#read();
			this.#incoming.error(err);
		}
		if (this.#writing) {
			this.#wrote();
			this.#outgoing.error(err);
		}
	}

	/** Reset both directions. */
	cut(code: number, err: Error = new ResetError(code)): void {
		const [reading, writing] = [this.#reading, this.#writing];
		this.fail(err);
		void this.#raw.then((raw) => {
			if (reading) raw.reader.cancel(transportReason(code));
			if (writing) reset(raw, code);
		}, ignore);
	}

	#read(): void {
		this.#reading = false;
		if (!this.#writing) this.ended.abort();
	}

	#wrote(): void {
		this.#writing = false;
		if (!this.#reading) this.ended.abort();
	}
}

/** A raw stream, and how much of what was written on it the peer needs to make sense of a reset. */
interface Raw {
	readonly reader: Reader;
	readonly writer: WritableStreamDefaultWriter<Uint8Array>;
	readonly stream: WritableStream<Uint8Array>;
	/** The bytes of the DIAL or the answer, once they were written. */
	head: number;
}

// The transport may deliver a prefix ahead of a reset, as qmux-02 does.
type ResetsAt = WritableStream<Uint8Array> & { resetAt(offset: number, reason: Error): void; reliableReset: boolean };

function reset({ stream, writer, head }: Raw, code: number): void {
	if (head > 0 && "reliableReset" in stream && stream.reliableReset === true) {
		(stream as ResetsAt).resetAt(head, transportReason(code));
	} else {
		// It fails only on a stream that already ended.
		writer.abort(transportReason(code)).catch(ignore);
	}
}

/** Write what a stream begins with, which a reset then leaves whole where it can. */
function begin(raw: Raw, head: Uint8Array): void {
	raw.writer.write(head).then(() => {
		raw.head = head.length;
	}, ignore);
}

function fail(err: unknown): never {
	throw toReset(err);
}

function ignore(): void {}

interface Accepting {
	readonly acceptor: Acceptor;
	readonly rank: { priority: number; cost: bigint };
	readonly push: (incoming: Incoming) => void;
}

/**
 * The Stream service of a link: byte streams to and from whoever claims a path, through any number
 * of relays. Give one to `connect`, and to the next link once that one closed.
 */
export class Switch implements Service {
	readonly id = ServiceId.Stream;
	/** What is accepted here and elsewhere. {@link accept} claims what it takes. */
	readonly claims: Claims = new Claims();
	readonly #accepting = new Set<Accepting>();
	readonly #pipes = new Set<Pipe>();
	#incoming = 0;
	#port?: Port;

	/** Take the tunnels dialed at `prefix` and beneath it, now and over every link to come. */
	accept(prefix: string, options: ClaimOptions = {}): Acceptor {
		const claim = this.claims.claim(prefix, options);
		const queue = new Set<Incoming>();
		const waiting: ((incoming: Incoming | undefined) => void)[] = [];
		let closed = false;
		const next = async () => {
			for (const incoming of queue) {
				queue.delete(incoming);
				return incoming;
			}
			return closed ? undefined : new Promise<Incoming | undefined>((resolve) => waiting.push(resolve));
		};
		const acceptor: Acceptor = {
			prefix: claim.prefix,
			identity: claim.identity,
			next,
			close: () => {
				if (closed) return;
				closed = true;
				claim.close();
				this.#accepting.delete(accepting);
				for (const incoming of queue) incoming.refuse(RefuseCode.Unroutable);
				queue.clear();
				for (const resolve of waiting.splice(0)) resolve(undefined);
			},
			async *[Symbol.asyncIterator]() {
				for (let incoming = await next(); incoming; incoming = await next()) yield incoming;
			},
		};
		const accepting: Accepting = {
			acceptor,
			rank: { priority: options.priority ?? 0, cost: options.cost ?? 0n },
			push: (incoming) => {
				const waiter = waiting.shift();
				if (waiter) return waiter(incoming);
				queue.add(incoming);
				incoming.signal.addEventListener("abort", () => queue.delete(incoming), { once: true });
			},
		};
		this.#accepting.add(accepting);
		return acceptor;
	}

	/** Open a tunnel to whoever accepts `path`. It throws only for an argument no tunnel can carry. */
	dial(path: string, options: DialOptions = {}): Dialed {
		const { identity, protocol } = options;
		const head = concat([
			new Encoder().varint(this.id).finish(),
			encodeDial({ path: check(path), identity: identity && checkIdentity(identity), protocol }),
		]);
		const port = this.#port;
		const answer = Promise.withResolvers<void>();
		answer.promise.catch(ignore);
		const raw = this.#dial(port, path, head);
		const pipe = this.#track(new Pipe(path, "accept", raw, answer.promise));
		// Whatever ends it first is why there is no answer.
		pipe.ended.signal.addEventListener("abort", () =>
			answer.reject(pipe.cause ?? new ResetError(ResetCode.Cancelled)),
		);
		raw.then(async ({ reader }) => {
			const message = await reader.typed();
			// Cutting it here ends the read too, which says nothing of the peer.
			if (pipe.cause) throw pipe.cause;
			if (!message) throw violation("a tunnel finished before its answer");
			const { refused } = decodeAnswer(message.type, message.body);
			if (refused !== undefined)
				throw new Refused(KNOWN.has(refused) || refused >= 0x40 ? refused : RefuseCode.Refused);
			answer.resolve();
		}).catch((err) => {
			if (err instanceof LinkError && !port?.signal.aborted) port?.fail(err);
			const reason = err instanceof Refused ? err : toReset(err);
			answer.reject(reason);
			// The end that refused reads no more, and one that reset its answer is gone.
			pipe.cut(ResetCode.Cancelled, reason);
		});
		return { readable: pipe.readable, writable: pipe.writable, accepted: answer.promise };
	}

	async #dial(port: Port | undefined, path: string, head: Uint8Array): Promise<Raw> {
		if (!port) throw new Refused(RefuseCode.Unroutable);
		// The peer may not accept it, so it is not even asked.
		if (!anyCovers(port.issued.peek().accept, path)) throw new Refused(RefuseCode.Unroutable);
		const { readable, writable } = await port.openBi();
		const raw: Raw = { reader: new Reader(readable), writer: writable.getWriter(), stream: writable, head: 0 };
		begin(raw, head);
		return raw;
	}

	#track(pipe: Pipe): Pipe {
		this.#pipes.add(pipe);
		pipe.ended.signal.addEventListener("abort", () => this.#pipes.delete(pipe), { once: true });
		return pipe;
	}

	/** Run over a link. @internal */
	attach(port: Port): Handler {
		this.#port = port;
		const dispose = port.issued.subscribe((issued) => {
			for (const pipe of [...this.#pipes])
				if (!anyCovers(issued[pipe.right], pipe.path)) pipe.cut(ResetCode.Unauthorized);
		});
		port.signal.addEventListener(
			"abort",
			() => {
				dispose();
				this.#port = undefined;
				const { reason } = port.signal;
				const code = reason instanceof ResetError ? reason.code : ResetCode.SessionClosed;
				for (const pipe of [...this.#pipes]) pipe.cut(code, new ResetError(code, undefined, { cause: reason }));
			},
			{ once: true },
		);
		return {
			bi: (opened) => {
				this.#serve(port, opened).catch((err) => {
					// A dialer gone before its DIAL ends that tunnel alone.
					if (streamCode(err) === undefined) port.fail(err);
				});
			},
		};
	}

	async #serve(port: Port, { buffer, readable, writable }: Opened & BidirectionalStream): Promise<void> {
		const raw: Raw = {
			reader: new Reader(readable, buffer),
			writer: writable.getWriter(),
			stream: writable,
			head: 0,
		};
		const refuse = (code: number) => {
			raw.writer.write(encodeAnswer(code)).catch(ignore);
			raw.writer.close().catch(ignore);
			raw.reader.cancel(transportReason(ResetCode.Cancelled));
		};
		if (this.#incoming >= MAX_INCOMING) return refuse(RefuseCode.NoCapacity);
		this.#incoming++;
		let pipe: Pipe | undefined;
		try {
			const body = await raw.reader.message();
			if (!body) throw violation("a tunnel finished before its DIAL");
			const { path, identity, minted, node, protocol, metadata } = decodeDial(body);
			if (port.signal.aborted) return reset(raw, ResetCode.SessionClosed);
			if (!anyCovers(port.issued.peek().dial, path)) return refuse(RefuseCode.Unauthorized);
			if (metadata === "invalid") return refuse(RefuseCode.InvalidMetadata);
			// Nothing here is a routing node, or has an identity a relay chose.
			const accepting = node || minted ? undefined : this.#best(path, identity);
			if (!accepting) return refuse(RefuseCode.Unroutable);

			pipe = this.#track(new Pipe(path, "dial", Promise.resolve(raw), Promise.resolve()));
			pipe.ended.signal.addEventListener("abort", () => this.#incoming--, { once: true });
			const { ended, readable, writable } = pipe;
			const { acceptor } = accepting;
			let answered = false;
			const answer = () => {
				if (answered) throw new Error("the tunnel was answered already");
				answered = true;
			};
			// The dialer hangs up by stopping the answer, which ends the tunnel both ways.
			const unanswered = new AbortController();
			raw.writer.closed.catch(() => {
				if (!answered) pipe?.cut(ResetCode.Cancelled);
			});
			ended.signal.addEventListener("abort", () => answered || unanswered.abort(), { once: true });
			accepting.push({
				path,
				prefix: acceptor.prefix,
				protocol,
				metadata: metadata === "absent" ? undefined : metadata,
				readable,
				signal: unanswered.signal,
				accept: () => {
					answer();
					if (!ended.signal.aborted) begin(raw, encodeAnswer());
					return { readable, writable };
				},
				refuse: (code = RefuseCode.Refused) => {
					const message = encodeAnswer(code);
					answer();
					if (ended.signal.aborted) return;
					raw.writer.write(message).catch(ignore);
					raw.writer.close().catch(ignore);
					raw.reader.cancel(transportReason(ResetCode.Cancelled));
					pipe?.fail(new Refused(code));
				},
			});
		} catch (err) {
			reset(raw, ResetCode.Cancelled);
			throw err;
		} finally {
			if (!pipe) this.#incoming--;
		}
	}

	/** Whoever accepts the longest prefix of `path`, and of those the one that ranks first. */
	#best(path: string, identity: string | undefined): Accepting | undefined {
		let best: Accepting | undefined;
		for (const accepting of this.#accepting) {
			const { acceptor, rank } = accepting;
			if (!covers(acceptor.prefix, path) || (identity !== undefined && identity !== acceptor.identity)) continue;
			if (!best || precedes(acceptor.prefix, rank, best)) best = accepting;
		}
		return best;
	}
}

/** Whether what accepts `prefix` with `rank` comes ahead of `other`. */
function precedes(prefix: string, rank: Accepting["rank"], other: Accepting): boolean {
	const deeper = parts(prefix).length - parts(other.acceptor.prefix).length;
	if (deeper !== 0) return deeper > 0;
	if (rank.priority !== other.rank.priority) return rank.priority > other.rank.priority;
	return rank.cost < other.rank.cost;
}
