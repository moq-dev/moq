/**
 * Test doubles for in-process testing.
 *
 * Creates paired client/server transports connected by in-memory streams.
 */

import { Duration, Instant, now, sleep } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import type { Getter } from "@moq/signals";
import { Consumer as BroadcastConsumer } from "./broadcast.ts";
import type { TransportStats } from "./connection/stats.ts";
import type { Frame } from "./group.ts";
import type { SendStream } from "./stream.ts";
import { Timestamp } from "./time.ts";

/** A frame's payload decoded as UTF-8, or `undefined` at the end of what was read. */
export function frameText(frame: { payload: Uint8Array } | undefined): string | undefined {
	return frame && new TextDecoder().decode(frame.payload);
}

/** A frame's payload parsed as JSON, or `undefined` at the end of what was read. */
export function frameJson(frame: { payload: Uint8Array } | undefined): unknown {
	const text = frameText(frame);
	return text === undefined ? undefined : JSON.parse(text);
}
/** A UTF-8 text frame stamped `timestamp` (now by default), for a test writing to a timed track. */
export function textFrame(text: string, timestamp = Timestamp.fromInstant(now())): Frame {
	return { payload: new TextEncoder().encode(text), timestamp };
}

/** A Manual clock installed in this realm until disposed, for a test that moves time itself. */
export function manual(): Manual & Disposable {
	const clock = new Manual();
	const installed = clock.install();
	return Object.assign(clock, { [Symbol.dispose]: () => installed.close() });
}

/** Whether `work` settles once everything pending has run and `clock` has advanced `duration`. */
export async function settlesWithin(
	work: PromiseLike<unknown>,
	clock: Manual,
	duration = Duration.ZERO,
): Promise<boolean> {
	let settled = false;
	const done = () => {
		settled = true;
	};
	Promise.resolve(work).then(done, done);
	await clock.advance(duration);
	return settled;
}

/** Resolves with `getter`'s value once `ready` holds for it, for a test awaiting a state change. */
export async function waitFor<T>(getter: Getter<T>, ready: (value: T) => boolean): Promise<T> {
	let value = getter.peek();
	while (!ready(value)) value = await getter.changed();
	return value;
}

/**
 * A broadcast as a session hands it out: no producer, so it ends once no handle holds it,
 * which is how a test sees the origin let go of an answer.
 */
export class SessionBroadcast extends BroadcastConsumer {
	// biome-ignore lint/complexity/noUselessConstructor: widens the protected base constructor to public
	constructor() {
		super();
	}
}

// High watermark to prevent writes from blocking on backpressure.
// Real WebTransport has kernel buffers; we simulate this with a large queue.
const WRITABLE_STRATEGY: QueuingStrategy<Uint8Array> = { highWaterMark: 256 };
const READABLE_STRATEGY: QueuingStrategy<Uint8Array> = { highWaterMark: 256 };

/** Every stream of a transport pair, so a session close can fail the ones still open. */
type StreamSet = Set<(err: Error) => void>;

/** The data one side writes, queued in order while {@link MockTransport.hold} stalls its delivery. */
type Held = { queue?: (() => void)[] };

type Written = { first?: number; bytes: number; chunks: Uint8Array[] };

/** How fast a side sends its uni streams, and the delay the queue in front of them holds. */
export interface Bottleneck {
	/** Bytes per second. */
	rate: number;
	queue: Duration;
}

/**
 * A side's uni streams crossing a {@link Bottleneck}, as a bufferbloated link holds what its sender's
 * congestion window put there. A writer finding the queue full waits, and the streams waiting go in
 * send order. Mirrors the Rust mock's `Pipe`.
 */
class Pipe {
	#busy = Instant.ZERO;
	readonly #limit: Bottleneck;
	#waiting = new Set<{ order: () => number }>();

	constructor(limit: Bottleneck) {
		this.#limit = limit;
	}

	/** Take `bytes` of a stream ranked by `order` once it has room, unless `ended` meanwhile. */
	async send(bytes: number, order: () => number, ended: () => boolean): Promise<void> {
		const time = Duration.micros(Math.ceil((bytes * 1_000_000) / this.#limit.rate));
		const turn = { order };
		this.#waiting.add(turn);
		try {
			while (!ended()) {
				const full = this.#busy.since(now()).saturatingSub(this.#limit.queue);
				// Room goes to the stream first in line, which gets this write's time to take it.
				const behind = [...this.#waiting].some((other) => other.order() > order());
				if (full.isZero() && !behind) break;
				await sleep(full.isZero() ? time : full);
			}
		} finally {
			this.#waiting.delete(turn);
		}
		this.#busy = now().saturatingAdd(this.#busy.since(now())).saturatingAdd(time);
	}

	/** When what was sent last leaves. */
	get busy(): Instant {
		return this.#busy;
	}
}

/**
 * What the peer sees of a local reset or stop reason: only its code, as on a real wire.
 * WebTransport sends a `WebTransportError`'s `streamErrorCode` and 0 for anything else.
 */
function onWire(reason: unknown, message: string): Error {
	const { source, streamErrorCode } = (reason ?? {}) as { source?: unknown; streamErrorCode?: unknown };
	const code = source === "stream" && typeof streamErrorCode === "number" ? streamErrorCode : 0;
	return Object.assign(new Error(`${message}: ${code}`), { source: "stream" as const, streamErrorCode: code });
}

/**
 * One direction of a stream. A reset (`abort`) reaches the reader, and a stop (`cancel`) the
 * writer, carrying only the code. A TransformStream would hand the peer the local reason.
 */
function newStream(
	streams: StreamSet,
	held: Held,
	latency?: Duration,
	written?: Written,
	pipe?: Pipe,
): { readable: ReadableStream<Uint8Array>; writable: WritableStream<Uint8Array> } {
	let reader!: ReadableStreamDefaultController<Uint8Array>;
	// On a link with latency each write, close and reset lands that long after it was made, in
	// order, since timers of one duration fire in the order they were armed.
	const land = (op: () => void) => {
		if (!latency) {
			op();
			return;
		}
		const queued = pipe ? pipe.busy.since(now()) : Duration.ZERO;
		void sleep(latency.add(queued)).then(() => {
			try {
				op();
			} catch {
				// The stream ended meanwhile.
			}
		});
	};
	let writer!: WritableStreamDefaultController;
	// Set once either side ends early, so a write waiting on a full reader gives up.
	let ended = false;
	let wake: (() => void) | undefined;
	const resume = () => {
		wake?.();
		wake = undefined;
	};
	const end = () => {
		ended = true;
		resume();
	};

	const readable = new ReadableStream<Uint8Array>(
		{
			start(controller) {
				reader = controller;
			},
			pull: resume,
			cancel(reason) {
				writer.error(onWire(reason, "stop sending"));
				end();
			},
		},
		READABLE_STRATEGY,
	);

	const writable = new WritableStream<Uint8Array>(
		{
			start(controller) {
				writer = controller;
				controller.signal.addEventListener("abort", end);
			},
			async write(chunk) {
				if (written) {
					written.first ??= chunk[0];
					written.bytes += chunk.byteLength;
				}
				// Copy each chunk to simulate real WebTransport's kernel-boundary copy.
				// Without this, Writer's scratch buffer reuse corrupts queued data.
				const copy = new Uint8Array(chunk);
				if (written) written.chunks.push(copy);
				if (held.queue) {
					// Sent, as into a kernel buffer, but not yet delivered.
					held.queue.push(() => reader.enqueue(copy));
					return;
				}
				if (pipe)
					await pipe.send(
						copy.byteLength,
						() => (writable as SendStream).sendOrder ?? 0,
						() => ended,
					);
				if (latency) {
					// In flight, as through a deep buffer: the writer never waits on the reader.
					land(() => reader.enqueue(copy));
					return;
				}
				reader.enqueue(copy);
				// Backpressure: wait for the reader to drain, as a TransformStream would.
				while (!ended && (reader.desiredSize ?? 0) <= 0) {
					await new Promise<void>((resolve) => {
						wake = resolve;
					});
				}
			},
			close() {
				if (held.queue) held.queue.push(() => reader.close());
				else land(() => reader.close());
			},
			abort(reason) {
				land(() => reader.error(onWire(reason, "reset stream")));
			},
		},
		// A bottleneck's own queue is the one that fills.
		pipe ? { highWaterMark: 1 } : WRITABLE_STRATEGY,
	);

	streams.add((err) => {
		reader.error(err);
		writer.error(err);
		end();
	});

	return { readable, writable };
}

/** Deliver what `held` stalled, in the order it was written, and stop holding. */
function deliver(held: Held): void {
	const queue = held.queue ?? [];
	held.queue = undefined;
	for (const write of queue) {
		try {
			write();
		} catch {
			// The stream ended meanwhile.
		}
	}
}

/** A fake {@link WebTransport} backed by in-memory streams, paired with a peer. */
export class MockTransport implements WebTransport {
	#uniWrites?: Written[];
	#bidiWrites?: Written[];
	readonly protocol: string;
	readonly ready: Promise<undefined>;
	readonly closed: Promise<WebTransportCloseInfo>;

	readonly incomingBidirectionalStreams: ReadableStream<WebTransportBidirectionalStream>;
	readonly incomingUnidirectionalStreams: ReadableStream<ReadableStream<Uint8Array>>;

	readonly datagrams: WebTransportDatagramDuplexStream;
	readonly congestionControl: WebTransportCongestionControl;
	readonly reliability = "supports-unreliable";

	/**
	 * Every outgoing stream this transport opened, in call order, split by stream kind. Each
	 * carries a live {@link SendStream.sendOrder} (set when it opened, and by any later
	 * re-rank), so a test can assert how the wire layer prioritized it. The mock always
	 * delivers in creation order, so nothing else observes it.
	 */
	readonly sendStreams: { uni: SendStream[]; bidi: SendStream[]; datagrams: SendStream[] } = {
		uni: [],
		bidi: [],
		datagrams: [],
	};

	#closeResolve!: (info: WebTransportCloseInfo) => void;
	#bidiController!: ReadableStreamDefaultController<WebTransportBidirectionalStream>;
	#uniController!: ReadableStreamDefaultController<ReadableStream<Uint8Array>>;
	// Incoming-datagram controller (only set when datagrams are enabled); the peer's
	// writable enqueues into it.
	#datagramController?: ReadableStreamDefaultController<Uint8Array>;

	// Reference to the peer so we can enqueue streams to them
	#peer?: MockTransport;

	// Shared with the peer: a session close fails every stream either side opened, the way
	// a real WebTransport session does.
	#streams: StreamSet = new Set();

	// The stream data this side wrote while held.
	#held: Held = {};

	// While set, each uni stream this side opens holds its own data, oldest first.
	#heldUnis?: Held[];

	// How long stream data takes to reach the peer, in each direction.
	#latency?: Duration;
	#pipe?: Pipe;

	constructor(
		protocol: string,
		datagramsEnabled = true,
		datagramWritable: DatagramWritableApi = "writable",
		datagramReadable = true,
	) {
		this.protocol = protocol;
		this.ready = Promise.resolve(undefined);
		this.closed = new Promise((resolve) => {
			this.#closeResolve = resolve;
		});

		this.incomingBidirectionalStreams = new ReadableStream({
			start: (controller) => {
				this.#bidiController = controller;
			},
		});

		this.incomingUnidirectionalStreams = new ReadableStream({
			start: (controller) => {
				this.#uniController = controller;
			},
		});

		this.congestionControl = "default";

		if (datagramsEnabled) {
			// A real datagram duplex: writes enqueue into the peer's incoming readable,
			// so a peer pair actually exchanges datagrams (unlike a real qmux Session,
			// whose datagram streams are inert stubs).
			const readable = datagramReadable
				? new ReadableStream<Uint8Array>({
						start: (controller) => {
							this.#datagramController = controller;
						},
					})
				: undefined;
			const writable = () =>
				new WritableStream<Uint8Array>({
					write: (chunk) => {
						const peer = this.#peer;
						if (!peer) return;
						const controller = peer.#datagramController;
						if (!controller) return;
						try {
							// Copy so the caller's scratch buffer reuse can't corrupt queued data.
							controller.enqueue(new Uint8Array(chunk));
						} catch {
							// Peer closed; drop (datagrams are best-effort).
						}
					},
				});
			const datagrams: {
				readable?: ReadableStream<Uint8Array>;
				writable?: WritableStream<Uint8Array>;
				maxDatagramSize: number;
				incomingHighWaterMark: number;
				outgoingHighWaterMark: number;
				incomingMaxAge: null;
				outgoingMaxAge: null;
				createWritable?: (options?: WebTransportSendStreamOptions) => SendStream;
			} = {
				readable,
				incomingHighWaterMark: 0,
				outgoingHighWaterMark: 0,
				incomingMaxAge: null,
				outgoingMaxAge: null,
				maxDatagramSize: 1200,
			};
			if (datagramWritable === "writable") {
				datagrams.writable = writable();
			} else if (datagramWritable === "createWritable") {
				datagrams.createWritable = (options) =>
					this.#sendStream(writable(), this.sendStreams.datagrams, options);
			}
			this.datagrams = datagrams as WebTransportDatagramDuplexStream;
		} else {
			// Simulate a transport that doesn't carry datagrams (maxDatagramSize 0): the
			// wire layer must fall back to not sending, with no group fallback.
			this.datagrams = {
				readable: new ReadableStream(),
				writable: new WritableStream(),
				incomingHighWaterMark: 0,
				outgoingHighWaterMark: 0,
				incomingMaxAge: null,
				outgoingMaxAge: null,
				maxDatagramSize: 0,
			};
		}
	}

	/**
	 * Stall delivery of the stream data this side writes until {@link release}, as a link that
	 * stops delivering: writes still complete, and streams still open, but the peer reads nothing
	 * new from them.
	 */
	hold(): void {
		this.#held.queue ??= [];
	}

	/**
	 * Deliver what {@link hold} and {@link holdUnis} stalled, each stream's in
	 * the order it was written, and stop holding.
	 */
	release(): void {
		deliver(this.#held);
		for (const held of this.#heldUnis?.splice(0) ?? []) deliver(held);
		this.#heldUnis = undefined;
	}

	/**
	 * Stall each uni stream this side opens from now on, as Rust's `MockSession::hold_unis`:
	 * the peer reads nothing from one until {@link releaseOldestUni} or {@link releaseNewestUni}
	 * picks it.
	 */
	holdUnis(): void {
		this.#heldUnis ??= [];
	}

	/** How many uni streams {@link holdUnis} still stalls. */
	heldUnis(): number {
		return this.#heldUnis?.length ?? 0;
	}

	/** Deliver the oldest stalled uni stream, and let it flow from now on. */
	releaseOldestUni(): void {
		const held = this.#heldUnis?.shift();
		if (held) deliver(held);
	}

	/** Deliver the newest stalled uni stream, and let it flow from now on. */
	releaseNewestUni(): void {
		const held = this.#heldUnis?.pop();
		if (held) deliver(held);
	}

	setPeer(peer: MockTransport, latency?: Duration, bottleneck?: Bottleneck) {
		this.#peer = peer;
		this.#pipe = bottleneck && new Pipe(bottleneck);
		this.#streams = peer.#streams;
		this.#latency = latency;
	}

	async createBidirectionalStream(options?: WebTransportSendStreamOptions): Promise<WebTransportBidirectionalStream> {
		const peer = this.#peer;
		if (!peer) throw new Error("no peer");

		// One stream for each direction
		let written: Written | undefined;
		if (this.#bidiWrites) {
			written = { bytes: 0, chunks: [] };
			this.#bidiWrites.push(written);
		}
		const c2s = newStream(this.#streams, this.#held, this.#latency, written);
		const s2c = newStream(this.#streams, peer.#held, this.#latency);

		// Local side: writes to c2s, reads from s2c
		const local = {
			readable: s2c.readable,
			writable: this.#sendStream(c2s.writable, this.sendStreams.bidi, options),
		} as WebTransportBidirectionalStream;

		// Peer side: writes to s2c, reads from c2s
		const remote = {
			readable: c2s.readable,
			writable: s2c.writable,
		} as WebTransportBidirectionalStream;

		try {
			peer.#bidiController.enqueue(remote);
		} catch {
			// Peer closed
		}

		return local;
	}

	/** Record the first byte and size of what this side writes on bidi streams it opens from now on. */
	recordBidiWrites(): readonly Written[] {
		this.#bidiWrites ??= [];
		return this.#bidiWrites;
	}

	/** Record the first byte and payload size of outgoing uni streams opened from now on. */
	recordUniWrites(): readonly Written[] {
		this.#uniWrites ??= [];
		return this.#uniWrites;
	}

	async createUnidirectionalStream(options?: WebTransportSendStreamOptions): Promise<WritableStream<Uint8Array>> {
		const peer = this.#peer;
		if (!peer) throw new Error("no peer");

		let held = this.#held;
		if (this.#heldUnis) {
			held = { queue: [] };
			this.#heldUnis.push(held);
		}
		let written: Written | undefined;
		if (this.#uniWrites) {
			written = { bytes: 0, chunks: [] };
			this.#uniWrites.push(written);
		}
		const c2s = newStream(this.#streams, held, this.#latency, written, this.#pipe);

		// Record before handing the peer its end, so a peer that waits for the stream to arrive
		// always finds it here.
		const stream = this.#sendStream(c2s.writable, this.sendStreams.uni, options);

		try {
			peer.#uniController.enqueue(c2s.readable);
		} catch {
			// Peer closed
		}

		return stream;
	}

	// Give a writable the send order it opened with and record it, so a test sees both that
	// order and any later re-rank (which assigns the same property, as on a real send stream).
	#sendStream(
		writable: WritableStream<Uint8Array>,
		log: SendStream[],
		options?: WebTransportSendStreamOptions,
	): SendStream {
		const stream = writable as SendStream;
		stream.sendOrder = options?.sendOrder;
		log.push(stream);
		return stream;
	}

	close(_closeInfo?: WebTransportCloseInfo): void {
		// As a browser's does, so an unbounded reason fails here as it would there.
		if (new TextEncoder().encode(_closeInfo?.reason ?? "").byteLength > 1024) {
			throw new DOMException("close reason exceeds 1024 bytes", "SyntaxError");
		}
		const info = _closeInfo ?? { closeCode: 0, reason: "" };
		this.#closeResolve(info);

		// Shaped like the WebTransportError a real session close fails its streams with.
		const closed = Object.assign(new Error("session closed"), { source: "session", streamErrorCode: null });
		for (const fail of this.#streams) {
			fail(closed);
		}
		this.#streams.clear();

		try {
			this.#bidiController.close();
		} catch {
			// Already closed
		}
		try {
			this.#uniController.close();
		} catch {
			// Already closed
		}

		try {
			this.#datagramController?.close();
		} catch {
			// Already closed
		}

		// Also close peer's incoming streams
		if (this.#peer) {
			try {
				this.#peer.#bidiController.close();
			} catch {
				// Already closed
			}
			try {
				this.#peer.#uniController.close();
			} catch {
				// Already closed
			}
			try {
				this.#peer.#datagramController?.close();
			} catch {
				// Already closed
			}
			this.#peer.#closeResolve(info);
		}
	}

	/** The snapshot {@link getStats} resolves with (default empty). */
	stats: TransportStats = {};

	/** `datagrams` is the one member the W3C stats dictionary requires. */
	async getStats() {
		return { datagrams: {}, ...this.stats };
	}
}

type DatagramWritableApi = "writable" | "createWritable" | "none";

/** Options for {@link createMockTransportPair}. */
export interface MockTransportOptions {
	/**
	 * Whether the paired transports carry QUIC datagrams (default true). Set false to
	 * simulate a transport that reports `maxDatagramSize` 0 (e.g. a qmux/WebSocket
	 * session), so the wire layer must fall back to not sending datagrams.
	 */
	datagrams?: boolean;

	/** Which outgoing datagram API shape the mock exposes. */
	datagramWritable?: DatagramWritableApi;

	/** Whether the incoming datagram readable stream is exposed. */
	datagramReadable?: boolean;

	/** The snapshot `getStats()` resolves with on both transports (default empty). */
	stats?: TransportStats;

	/**
	 * How long stream data, ends and resets take to reach the peer, each way, on the installed
	 * clock (default none). Datagrams and the session's own close stay immediate.
	 */
	latency?: Duration;

	/** What the server's uni streams cross on their way to the client, with a {@link latency}. */
	bottleneck?: Bottleneck;
}

/**
 * Creates a pair of connected MockTransport instances.
 *
 * @param protocol - The WebTransport protocol identifier (e.g. "moqt-18", "moql", "")
 * @param options - Optional behavior toggles for datagram availability
 * @returns An object containing `client` and `server` transports
 */
export function createMockTransportPair(
	protocol = "",
	options?: MockTransportOptions,
): { client: MockTransport; server: MockTransport } {
	const datagrams = options?.datagrams ?? true;
	const client = new MockTransport(protocol, datagrams, options?.datagramWritable, options?.datagramReadable);
	const server = new MockTransport(protocol, datagrams, options?.datagramWritable, options?.datagramReadable);
	if (options?.stats) {
		// Copy per side so a test advancing one transport's counters doesn't move the other's.
		client.stats = { ...options.stats };
		server.stats = { ...options.stats };
	}
	client.setPeer(server, options?.latency);
	server.setPeer(client, options?.latency, options?.bottleneck);
	return { client, server };
}
