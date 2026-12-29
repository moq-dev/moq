import { parse } from "../parse.ts";
import type { Schema } from "../schema.ts";

function object(value: unknown, label: string): Record<string, unknown> {
	if (value === null || typeof value !== "object" || Array.isArray(value)) {
		throw new Error(`${label} must be an object`);
	}
	return value as Record<string, unknown>;
}

function index(value: unknown, label: string): number {
	if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
		throw new Error(`${label} must be a nonnegative safe integer`);
	}
	return value;
}

/**
 * One change to the window, as the consumer sees it.
 *
 * The first header delivers its records as one `checkpoint`, even if the first write happened after
 * subscription. Subsequent single appends are `push` events, including those that open a group.
 */
export type Event<T> =
	| {
			/** The unseen suffix of the initial header or a catch-up header. Any pops and skips come first. */
			checkpoint: {
				/** Absolute index of the first record in this batch. */
				index: number;
				/** Consecutive records, oldest first. Always nonempty. */
				records: T[];
			};
	  }
	| {
			/** A record reached this consumer. */
			push: {
				/** The record's position in the window's sequence. */
				index: number;
				/** The decoded record. */
				value: T;
			};
	  }
	| {
			/** Records that left the window. */
			pop: Span;
	  }
	| {
			/** Records dropped before this consumer saw them. */
			skip: Span;
	  };

/** A half-open range of absolute record indices. */
export interface Span {
	/** First index in the span. */
	start: number;

	/** One past the last index in the span. */
	end: number;
}

/** Decodes the frames in one MoQ group, requiring a header at frame zero. */
export interface Group {
	/** Decode the next frame in this group. */
	decode(payload: Uint8Array): void;
}

/**
 * Reconstructs window events from frame payloads.
 *
 * The track-free core of {@link Consumer}. It tracks indices, not contents: it knows where the
 * window starts and how far it has delivered, so only unseen records reach the reader.
 *
 * Group rolls are invisible here on purpose. A header restates the window, and this decoder emits
 * only what is new, so a reader sees one continuous stream of edits no matter how often the
 * publisher rolled.
 *
 * @public
 */
export class Decoder<T> {
	#schema?: Schema<T>;
	// The schema failure that ended delivery: the rejected record is already consumed, so reading
	// on would leave a gap that a later pop covers.
	#failed?: { error: unknown };
	#generation = 0;

	// Absolute index of the window's front, once a group header has positioned us.
	#front = 0;
	// Next index to deliver, or undefined before the first header. A fresh consumer adopts the first
	// header's offset rather than skipping everything that came before it.
	#delivered?: number;
	#events: Event<T>[] = [];
	#nextEvent = 0;

	/** Create a decoder that has not yet been positioned by a group header. */
	constructor(config: Decoder.Config<T> = {}) {
		this.#schema = config.schema;
	}

	/** Create the decoder for one MoQ group. */
	group(): Group {
		const generation = ++this.#generation;
		let positioned = false;

		return {
			decode: (payload) => {
				if (this.#failed) throw this.#failed.error;
				if (generation !== this.#generation) throw new Error("stale window group");
				const frame = object(parse(payload), "window frame");

				if (!positioned) {
					if (!Array.isArray(frame.records)) throw new Error("window header records must be an array");
					const offset = index(frame.offset, "window offset");
					const start = frame.start === undefined ? offset : index(frame.start, "window checkpoint start");
					this.#applyHeader(offset, start, frame.records as T[]);
					positioned = true;
					return;
				}

				const keys = Object.keys(frame);
				if (keys.length !== 1) throw new Error("window op must contain exactly one operation");

				switch (keys[0]) {
					case "push":
						this.#applyPush(frame.push as T);
						break;
					case "pop":
						this.#applyPop(index(frame.pop, "window pop count"));
						break;
					default:
						throw new Error("unrecognized window op");
				}
			},
		};
	}

	/** Absolute index of the oldest record in the window. */
	get offset(): number {
		return this.#front;
	}

	/** Absolute index of the next record to arrive. */
	get end(): number {
		return this.#delivered ?? 0;
	}

	/** Absolute index of the oldest record in the window, and of the next to arrive. */
	get range(): Span {
		return { start: this.offset, end: this.end };
	}

	/**
	 * Take the next event produced by the frames decoded so far. If any record fails the `schema`,
	 * this call and every later one throw the same error. No partial checkpoint is delivered.
	 */
	next(): Event<T> | undefined {
		if (this.#failed) throw this.#failed.error;
		const event = this.#events[this.#nextEvent];
		if (!event) return undefined;
		if (++this.#nextEvent === this.#events.length) this.#clearEvents();
		if (!this.#schema) return event;
		try {
			if ("push" in event) {
				event.push.value = this.#schema.parse(event.push.value);
			} else if ("checkpoint" in event) {
				const { records } = event.checkpoint;
				for (let i = 0; i < records.length; i++) records[i] = this.#schema.parse(records[i]);
			}
			return event;
		} catch (error) {
			this.#failed = { error };
			// Nothing is delivered after a failure, so hold nothing either.
			this.#clearEvents();
			throw error;
		}
	}

	#clearEvents(): void {
		this.#events = [];
		this.#nextEvent = 0;
	}

	/** Apply a logical window range and its decodable suffix. */
	#applyHeader(offset: number, start: number, records: T[]): void {
		if (start < offset) throw new Error("window checkpoint starts before its offset");
		const end = start + records.length;
		if (!Number.isSafeInteger(end)) throw new Error("window range exceeds the safe integer range");
		if (this.#delivered !== undefined) {
			if (offset < this.#front || end < this.#delivered) throw new Error("window header moved backwards");
			this.#range("pop", this.#front, Math.min(this.#delivered, offset));
		}
		// Adopt the first offset. Keep even an arbitrarily large gap in one span.
		const delivered = this.#delivered ?? offset;
		this.#range("skip", delivered, start);

		// A roll can carry an ordinary append, including every push with ops disabled.
		const index = Math.max(delivered, start);
		if (this.#delivered === index && offset === this.#front && end === index + 1) {
			this.#events.push({ push: { index, value: records[records.length - 1] as T } });
		} else if (index < end) {
			this.#events.push({
				checkpoint: { index, records: index === start ? records : records.slice(index - start) },
			});
		}

		this.#front = offset;
		this.#delivered = end;
	}

	/** One record joined the back. */
	#applyPush(value: T): void {
		if (this.#delivered === undefined) throw new Error("window op before group header");

		const index = this.#delivered;
		if (!Number.isSafeInteger(index + 1)) throw new Error("window range exceeds the safe integer range");
		this.#events.push({ push: { index, value } });
		this.#delivered = index + 1;
	}

	/** Records left the front. */
	#applyPop(count: number): void {
		if (this.#delivered === undefined) throw new Error("window op before group header");
		const len = this.#delivered - this.#front;
		if (count > len) throw new Error(`pop of ${count} exceeds the ${len} record(s) in the window`);
		this.#range("pop", this.#front, this.#front + count);
		this.#front += count;
	}

	#range(kind: "pop" | "skip", start: number, end: number): void {
		if (start >= end) return;
		this.#events.push(kind === "pop" ? { pop: { start, end } } : { skip: { start, end } });
	}
}

/** Types for {@link Decoder}. */
export namespace Decoder {
	/** Window decoder options. */
	export interface Config<T> {
		/** Validate each record as it is delivered. */
		schema?: Schema<T>;
	}
}
