import { Queue } from "./queue.ts";
import { Ready, type Waiter } from "./ready.ts";

/** Prioritized send scheduler for a QMux session.
 *
 * A single writer loop owns the socket. Frames are written in priority order:
 * control frames (flow control, resets, pings, close) always preempt stream
 * data, and among stream data the highest `sendOrder` wins (W3C WebTransport
 * convention - larger value is sent first), with round-robin among equal
 * priorities. Prioritization only bites under backpressure; when the sink has
 * room every frame is written as soon as it's queued.
 *
 * On the record-framed drafts, whatever is queued when the sink has room shares
 * one record, still in priority order, saving a WebSocket frame (and its mask and
 * TLS record) for each one. Nothing ever waits for company.
 */

/** A write sink over the underlying socket, exposing backpressure. */
export interface SendSink {
	/** Resolve once the sink can accept another write without exceeding its
	 *  high-water mark. Rejects if the socket is closed/errored. */
	ready(): Promise<void> | undefined;
	/** Recheck a parked writer when new work arrives. */
	wake?(): void;
	/** Hand bytes to the socket, or wait for a closing socket's failure. */
	write(bytes: Uint8Array): void | Promise<void>;
	/** Synchronous backpressure probe: true when the sink can take a write now
	 *  without buffering past its high-water mark. Used to drop datagrams the
	 *  instant the transport starts queuing, rather than letting them pile up
	 *  behind a stream/control backlog and arrive stale. */
	wantsMore(): boolean;
	/** Resolve once every accepted write has reached the socket. Rejects if a
	 *  write failed. */
	flush(): Promise<void>;
}

export interface SchedulerOptions {
	/** The connection's opening frame, written before anything else. A close
	 *  never drops it, since the peer rejects any other frame first. */
	first?: Uint8Array;
	/** Called after each write, once the sink has room again (to track send activity). */
	onActivity?: () => void;
	/** Called once if the sink fails, after which nothing more is sent. */
	onFail?: (err: Error) => void;
	/** Encodes the next pending update (MAX_DATA, MAX_STREAMS, MAX_STREAM_DATA), or
	 *  returns undefined once none is owed. Polled after {@link SendScheduler.notify}. */
	pending?: () => Uint8Array | undefined;
	/** The most bytes of frames to pack into one write, read before each; a larger frame
	 *  goes alone. Omit it to write every frame alone. */
	maxRecordSize?: () => number;
}

/** Frames bound for one write, and the streams it finishes, to tell once the sink has it. */
interface Batch {
	frames: Uint8Array[];
	size: number;
	waiters: Waiter[];
}

/** The largest window update {@link SchedulerOptions.pending} encodes: a one-byte type, a
 *  stream ID, and a limit. Taking one commits to sending it, so there must be room first. */
const MAX_UPDATE_SIZE = 1 + 8 + 8;

/** Default `sendOrder` for streams that don't set one. */
export const DEFAULT_SEND_ORDER = 0;

/** How many outbound datagrams to buffer before dropping. Datagrams are
 *  unreliable, so a backpressured transport sheds them here rather than growing
 *  an unbounded queue. */
const DATAGRAM_QUEUE_LIMIT = 1024;

export class SendScheduler {
	#sink: SendSink;
	#onActivity: () => void;
	#onFail: (err: Error) => void;
	#closed?: Error;

	// Control frames preempt all stream data, FIFO among themselves. Lossless and
	// uncapped, so whatever the peer can trigger here must be bounded by design: a
	// stream's state allows it at most one RESET_STREAM and one STOP_SENDING, and the
	// peer opens streams only as fast as it reads the MAX_STREAMS we send.
	#control = new Queue<Uint8Array>();

	// Window updates are not queued at all: the session flags them and this polls
	// `#pending` for the newest values when it next writes, so one is owed at most per
	// window however often credit returns.
	#pending: () => Uint8Array | undefined;
	#maxRecordSize: () => number;
	#notified = false;

	// Control frames where only the newest matters (QX_PING requests and
	// responses), keyed by kind. A newer frame replaces one still unsent, so a peer
	// that pings faster than it reads our responses can't grow this lane.
	#latest = new Map<string, Uint8Array>();

	// Datagrams: serviced after control, ahead of stream data. Bounded and lossy
	// (unlike #control) since unreliable datagrams are meant to be droppable -
	// shed on transport backpressure or a full lane.
	#datagrams = new Queue<Uint8Array>();

	// Per-stream send priority and the single pending frame per ready stream.
	// Invariant: a stream has at most one Waiter at a time: its later frames are
	// pulled through `next` as each is taken, and its writer task awaits each
	// enqueue. This keeps per-stream byte order (offsets) sequential.
	#sendOrders = new Map<bigint, number>();
	#ready = new Ready();
	#seq = 0;

	// Resolver for the loop when it's parked with no work.
	#wake?: () => void;
	// Settles when the writer loop exits.
	#done = Promise.withResolvers<void>();

	constructor(sink: SendSink, options?: SchedulerOptions) {
		this.#sink = sink;
		this.#onActivity = options?.onActivity ?? (() => {});
		this.#onFail = options?.onFail ?? (() => {});
		this.#pending = options?.pending ?? (() => undefined);
		this.#maxRecordSize = options?.maxRecordSize ?? (() => 0);
		// Start the writer loop. It never rejects - failures are captured by #fail.
		queueMicrotask(() => void this.#run(options?.first));
	}

	/** Queue a pre-encoded control frame. Preempts all stream data. */
	enqueueControl(bytes: Uint8Array): void {
		if (this.#closed) throw this.#closed;
		this.#control.push(bytes);
		this.#signal();
	}

	/** Flag that a window update is pending; the loop polls for it after the control lane. */
	notify(): void {
		if (this.#closed) return;
		this.#notified = true;
		this.#signal();
	}

	/** Queue a control frame that supersedes any unsent one with the same `key`.
	 *  Serviced after the FIFO control lane, ahead of datagrams and stream data. */
	replaceControl(key: string, bytes: Uint8Array): void {
		if (this.#closed) throw this.#closed;
		this.#latest.set(key, bytes);
		this.#signal();
	}

	/** Queue a datagram frame - best-effort, serviced after control but ahead of
	 *  stream data. Dropped (rather than queued) when:
	 *   - the scheduler is closed;
	 *   - the transport is backpressured - the socket is already queuing stream/
	 *     control data, so a datagram behind it would arrive stale; or
	 *   - the datagram lane is full, bounding a synchronous burst that outruns the
	 *     writer loop even while the transport has room.
	 *  An unreliable datagram is meant to be droppable, so this sheds rather than
	 *  applying backpressure to the caller. */
	enqueueDatagram(bytes: Uint8Array): void {
		if (this.#closed) return;
		if (!this.#sink.wantsMore()) return; // transport is queuing - drop, don't delay
		if (this.#datagrams.length >= DATAGRAM_QUEUE_LIMIT) return; // burst cap
		this.#datagrams.push(bytes);
		this.#signal();
	}

	/** Set (or update) a stream's send priority. Takes effect immediately,
	 *  including for the stream's already-queued frame, so promoting a stream lets it jump a lower-priority
	 *  backlog without reordering its own bytes. */
	setSendOrder(streamId: bigint, order: number): void {
		this.#sendOrders.set(streamId, order);
		this.#ready.reorder(streamId, order);
	}

	/** Queue a stream-data frame, and whatever `next` returns as each frame is taken for
	 *  a write, so a stream with more to send never misses its turn to a lower priority.
	 *  Resolves once the sink takes the last of them, whether or not the socket has
	 *  drained them. Rejects if the session closes or the stream is dropped first. */
	enqueueStream(streamId: bigint, bytes: Uint8Array, next?: () => Uint8Array | undefined): Promise<void> {
		if (this.#closed) return Promise.reject(this.#closed);
		// Enforce the one-frame-per-stream invariant: a producer must await each
		// enqueue before the next. A duplicate would orphan the previous promise.
		if (this.#ready.has(streamId)) {
			return Promise.reject(new Error(`stream ${streamId} already has a queued frame`));
		}
		return new Promise<void>((resolve, reject) => {
			const order = this.#sendOrders.get(streamId) ?? DEFAULT_SEND_ORDER;
			this.#ready.push({ id: streamId, order, seq: this.#seq++, bytes, next, resolve, reject });
			this.#signal();
		});
	}

	/** Drop a stream's pending data (reset / abort). Rejects its in-flight frame. */
	dropStream(streamId: bigint, err: Error): void {
		this.#sendOrders.delete(streamId);
		this.#ready.remove(streamId)?.reject(err);
	}

	/** Forget a stream that finished cleanly (its FIN is already queued/sent).
	 *  Frees the per-stream priority entry so it doesn't accumulate. */
	forget(streamId: bigint): void {
		this.#sendOrders.delete(streamId);
	}

	/** Close the scheduler: drop everything still queued and reject pending
	 *  stream frames, then send `final` (the session's close frame) next.
	 *  Resolves once the loop has nothing left to write: every accepted write,
	 *  `final` included, reached the socket, or the sink failed. A write already
	 *  in flight finishes first. */
	close(err: Error, final?: Uint8Array): Promise<void> {
		if (this.#closed) return this.#done.promise;
		this.#closed = err;
		this.#ready.clear(err);
		this.#sendOrders.clear();
		// Nothing queued means anything once closed, so the close frame goes next.
		this.#control.clear();
		this.#notified = false;
		this.#latest.clear();
		this.#datagrams.clear();
		if (final) this.#control.push(final);
		this.#signal();
		return this.#done.promise;
	}

	#signal(): void {
		this.#sink.wake?.();
		const wake = this.#wake;
		if (wake) {
			this.#wake = undefined;
			wake();
		}
	}

	/** Take the queued frames that share the next write, highest priority first: control,
	 *  window updates, pings, datagrams, then streams by sendOrder, oldest seq to break
	 *  ties (round-robin, since a stream re-arms with a fresh seq each frame). Stops at
	 *  the first that doesn't fit rather than let a lower-priority frame pass it. */
	#take(): Batch {
		const max = this.#maxRecordSize();
		const batch: Batch = { frames: [], size: 0, waiters: [] };
		const fits = (size: number) => batch.frames.length === 0 || batch.size + size <= max;
		const add = (bytes: Uint8Array) => {
			batch.frames.push(bytes);
			batch.size += bytes.byteLength;
		};

		for (let bytes = this.#control.peek(); bytes; bytes = this.#control.peek()) {
			if (!fits(bytes.byteLength)) return batch;
			this.#control.shift();
			add(bytes);
		}
		while (this.#notified) {
			if (!fits(MAX_UPDATE_SIZE)) return batch;
			const bytes = this.#pending();
			if (bytes) add(bytes);
			else this.#notified = false;
		}
		for (const [key, bytes] of this.#latest) {
			if (!fits(bytes.byteLength)) return batch;
			this.#latest.delete(key);
			add(bytes);
		}
		for (let bytes = this.#datagrams.peek(); bytes; bytes = this.#datagrams.peek()) {
			if (!fits(bytes.byteLength)) return batch;
			this.#datagrams.shift();
			add(bytes);
		}
		for (let waiter = this.#ready.peek(); waiter; waiter = this.#ready.peek()) {
			if (!fits(waiter.bytes.byteLength)) return batch;
			this.#ready.remove(waiter.id);
			add(waiter.bytes);
			const bytes = waiter.next?.();
			if (bytes) this.#ready.push({ ...waiter, seq: this.#seq++, bytes });
			else batch.waiters.push(waiter);
		}
		return batch;
	}

	async #run(first?: Uint8Array): Promise<void> {
		try {
			if (first) {
				const ready = this.#sink.ready();
				if (ready !== undefined) await ready;
				const written = this.#sink.write(first);
				if (written !== undefined) await written;
				const drained = this.#sink.ready();
				if (drained !== undefined) await drained;
				this.#onActivity();
			}

			while (true) {
				if (
					this.#control.length === 0 &&
					!this.#notified &&
					this.#latest.size === 0 &&
					this.#datagrams.length === 0 &&
					this.#ready.size === 0
				) {
					if (this.#closed) break;
					await new Promise<void>((resolve) => {
						this.#wake = resolve;
					});
					continue;
				}

				// Block until the socket can take a write, THEN pick - so a frame
				// that arrives during backpressure is considered before we commit.
				const ready = this.#sink.ready();
				if (ready !== undefined) await ready;

				const batch = this.#take();
				if (batch.frames.length === 0) continue; // dropped, or no update was owed
				try {
					const written = this.#sink.write(join(batch));
					if (written !== undefined) await written;
				} catch (err) {
					const error = err instanceof Error ? err : new Error(String(err));
					for (const waiter of batch.waiters) waiter.reject(error);
					throw error;
				}
				// Let the stream queue its next write while we wait for room. If the
				// socket still has room, we keep sending queued records synchronously.
				for (const waiter of batch.waiters) waiter.resolve();
				// A write stuck behind a dead peer is not activity.
				if (this.#closed) break;
				const drained = this.#sink.ready();
				if (drained !== undefined) await drained;
				this.#onActivity();
			}
			// Closed: the close frame counts as sent only once the socket holds it.
			await this.#sink.flush();
		} catch (err) {
			this.#fail(err instanceof Error ? err : new Error(String(err)));
		} finally {
			this.#done.resolve();
		}
	}

	#fail(err: Error): void {
		this.#closed ??= err;
		this.#ready.clear(err);
		this.#control.clear();
		this.#notified = false;
		this.#latest.clear();
		this.#datagrams.clear();
		this.#onFail(err);
	}
}

/** The batch as one buffer: its only frame, or a copy of them all. */
function join({ frames, size }: Batch): Uint8Array {
	if (frames.length === 1) return frames[0];
	const record = new Uint8Array(size);
	let offset = 0;
	for (const frame of frames) {
		record.set(frame, offset);
		offset += frame.byteLength;
	}
	return record;
}
