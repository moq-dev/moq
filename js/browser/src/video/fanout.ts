import type { Effect } from "@moq/signals";

// How many values a reader may fall behind before it starts losing its oldest.
const QUEUE = 4;

/**
 * A live source with an independent, bounded queue per subscriber.
 *
 * The owner stops the source. Readers cancel only their own streams.
 */
export interface Fanout<T> {
	/**
	 * Subscribe until `effect` ends or the stream is cancelled. A slow reader loses its oldest
	 * values first. Pass a positive integer for `queue` (1 for just the newest picture).
	 *
	 * Each video reader owns every frame it receives and must close it, even after teardown.
	 * The returned `ReadableStream` is transferable, but its chunks are cloned. To release
	 * sender handles deterministically, read on demand and transfer each frame explicitly
	 * with `worker.postMessage(frame, [frame])`. Use `latestFrame` for local drawing.
	 */
	subscribe(effect: Effect, queue?: number): ReadableStream<T>;
}

/** Options for the owner of a fanout. */
interface FanoutProps<T> {
	/** Positive safe integer of values each reader may buffer before its oldest is dropped. Defaults to 4. */
	queue?: number;

	/**
	 * Produce a reader's own copy of a value.
	 *
	 * Required for values that own a resource (a `VideoFrame`), since each reader closes what it
	 * receives. Omit it for plain immutable data, which every reader can share.
	 */
	clone?: (value: T) => T;

	/** Release a value the fanout is discarding: dropped from a full queue, or never delivered. */
	release?: (value: T) => void;
}

/**
 * Distributes one stream to any number of readers.
 *
 * Each reader gets its own bounded queue, so one that falls behind loses its own oldest values
 * rather than stalling the source or the other readers. Head-of-line blocking would be worse than
 * dropping here: the source is a live capture that can't be asked to wait.
 *
 * This exists because a `Signal` is the wrong channel for media. Signal writes coalesce within a
 * microtask, so a burst delivers only the newest value and the rest are destroyed without any
 * reader seeing them, which for an encoder means silently skipped frames.
 */
export class Distributor<T> implements Fanout<T> {
	readonly #queue: number;
	readonly #clone: ((value: T) => T) | undefined;
	readonly #release: ((value: T) => void) | undefined;

	readonly #readers = new Set<Reader<T>>();
	readonly #reader?: ReadableStreamDefaultReader<T>;

	// "ended" once the source finishes cleanly: readers keep draining what they queued, and only
	// the owner's close() discards it.
	#state: "open" | "ended" | "closed" | { error: unknown } = "open";

	constructor(source?: ReadableStream<T>, props?: FanoutProps<T>) {
		this.#queue = validateQueue(props?.queue ?? QUEUE);
		this.#clone = props?.clone;
		this.#release = props?.release;
		if (source) {
			this.#reader = source.getReader();
			void this.#pump(this.#reader);
		}
	}

	/** Attach a reader with its own drop policy. */
	subscribe(effect: Effect, queue = this.#queue): ReadableStream<T> {
		const reader: Reader<T> = {
			queue: [],
			limit: validateQueue(queue),
			waiting: undefined,
			done: this.#state !== "open",
		};
		if (!reader.done) this.#readers.add(reader);

		const detach = () => {
			this.#readers.delete(reader);
			this.#drain(reader);
			reader.done = true;
			reader.waiting?.();
			reader.waiting = undefined;
		};
		effect.cleanup(detach);

		return new ReadableStream<T>(
			{
				pull: async (controller) => {
					for (;;) {
						const value = reader.queue.shift();
						if (value !== undefined) {
							controller.enqueue(value);
							return;
						}

						if (reader.done) {
							this.#readers.delete(reader);

							// A source that failed has to reach the reader as an error. Closing
							// cleanly would look like a finished capture, and the consumer would
							// just stop rather than report it.
							if (typeof this.#state === "object") controller.error(this.#state.error);
							else controller.close();
							return;
						}

						await new Promise<void>((resolve) => {
							reader.waiting = resolve;
						});
					}
				},
				cancel: detach,
			},
			// A stream buffers ahead by default, which would pull values out of the queue above and
			// hold them where the drop policy can't reach: the reader would keep a stale value and
			// lose a fresh one instead. Pulling only on demand keeps that queue the single buffer.
			{ highWaterMark: 0 },
		);
	}

	/** Stop distributing, cancel the source, and release anything still queued. */
	close(failure?: { error: unknown }): void {
		if (this.#state !== "open" && this.#state !== "ended") return;
		this.#state = failure ?? "closed";

		// The source is ours to release. Without this the pump stays parked on a read, holding the
		// stream locked and letting a swapped-out capture keep producing into nothing.
		// Cancelling an errored stream rejects with that error. We already recorded it, so swallow
		// the rejection rather than letting it surface as unhandled.
		this.#reader?.cancel().catch(() => {});

		for (const reader of this.#readers) {
			this.#drain(reader);
			reader.done = true;
			reader.waiting?.();
			reader.waiting = undefined;
		}

		this.#readers.clear();
	}

	async #pump(reader: ReadableStreamDefaultReader<T>): Promise<void> {
		try {
			for (;;) {
				const { value, done } = await reader.read();
				if (done) break;
				try {
					this.publish(value);
				} finally {
					// With copies (or nobody attached), the source value is still ours.
					if (this.#clone || !this.#readers.size) this.#release?.(value);
				}
			}
		} catch (error) {
			// Surface it through every reader rather than only logging: a silent stall would leave
			// the encoders waiting on a source that is never coming back.
			console.error("fanout source failed:", error);
			this.close({ error });
			return;
		}

		// Already closed by the owner, which discarded everything.
		if (this.#state !== "open") return;
		this.#state = "ended";

		// A clean end leaves each queue to drain, so an encoder still gets the final frames.
		for (const reader of this.#readers) {
			reader.done = true;
			reader.waiting?.();
			reader.waiting = undefined;
		}
	}

	/** Distribute synchronously so a decoder can close its borrowed frame on return. */
	publish(value: T): void {
		if (this.#state !== "open") return;
		for (const target of this.#readers) {
			this.#push(target, this.#clone ? this.#clone(value) : value);
		}
	}

	#push(reader: Reader<T>, value: T): void {
		// Drop this reader's oldest rather than stalling the source for everyone.
		while (reader.queue.length >= reader.limit) {
			const dropped = reader.queue.shift();
			if (dropped !== undefined) this.#release?.(dropped);
		}

		reader.queue.push(value);

		reader.waiting?.();
		reader.waiting = undefined;
	}

	#drain(reader: Reader<T>): void {
		for (const value of reader.queue) this.#release?.(value);
		reader.queue.length = 0;
	}
}

function validateQueue(queue: number): number {
	if (!Number.isSafeInteger(queue) || queue <= 0) {
		throw new RangeError(`fanout queue must be a positive safe integer, got ${queue}`);
	}

	return queue;
}

// One attached reader: what it hasn't consumed yet, plus a resolver parked on an empty queue.
type Reader<T> = {
	queue: T[];
	limit: number;
	waiting: (() => void) | undefined;
	done: boolean;
};
