/**
 * Grouped-frame producer and consumer for one protected group.
 *
 * @module
 */
import { type Group as NetGroup, Track as NetTrack, type Time } from "@moq/net";
import { Failure } from "./failure.ts";
import type { Reader, Writer } from "./internal.ts";
import { type Key, openNonce, sealNonce } from "./key.ts";
import { MAX_GROUPED_PAYLOAD, TAG_LEN } from "./limits.ts";

/** A plaintext grouped frame: what a producer writes and a consumer reads back. */
export interface Frame {
	/**
	 * Presentation timestamp, or on a scale-less track {@link Time.Timestamp.unscaled} at the
	 * group's key. Not authenticated.
	 */
	timestamp: Time.Timestamp;
	/** Application bytes. */
	payload: Uint8Array;
}

/**
 * Exclusive writer for one group, sealed under the group's own key; frames are numbered in
 * write order after frame 0, which opened the group.
 *
 * Writes run through the track's serial pump, so each frame's index is its net write order.
 */
export class Producer {
	/** Where the group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;

	#inner: NetGroup.Producer;
	#writer: Writer;
	#key: Key;
	// Frames encrypted so far: the next frame's index, equal to the net group's frame count. The
	// track wrote frame 0.
	#next = 1;
	#closed = false;
	#aborted?: Error;

	private constructor(inner: NetGroup.Producer, writer: Writer, key: Key) {
		this.#inner = inner;
		this.#writer = writer;
		this.#key = key;
		this.start = inner.start;
	}

	/** @internal */
	static make(inner: NetGroup.Producer, writer: Writer, key: Key): Producer {
		return new Producer(inner, writer, key);
	}

	/** The group's final outcome after finish drains queued writes, or an abort. */
	get closed(): NetGroup.Producer["closed"] {
		return this.#inner.closed;
	}

	/**
	 * Encrypt `frame` at the next frame index and write the ciphertext.
	 *
	 * The bytes are copied, so the caller may reuse its buffer. Predictable failures (an
	 * oversize payload, a closed group, a timestamp the track refuses) are refused before an
	 * identity is spent. Once encrypted, a failed net write aborts the group, since its transport
	 * index could no longer match the nonce. Rejects with {@link Failure} `oversize` or
	 * `identity`, or a net error.
	 */
	async writeFrame(frame: Frame): Promise<void> {
		if (this.#closed || this.#writer.closed)
			throw this.#aborted ?? this.#writer.aborted ?? new Error("group is closed");
		if (frame.payload.byteLength + TAG_LEN > MAX_GROUPED_PAYLOAD) throw new Failure("oversize");
		const at = NetTrack.rescaleIn(this.#writer.track, frame.timestamp, this.start);
		const owned = frame.payload.slice();
		return this.#writer.pump.run(() => this.#write(at, owned));
	}

	async #write(timestamp: Time.Timestamp, plaintext: Uint8Array<ArrayBuffer>): Promise<void> {
		this.#check();
		const index = this.#next;
		const iv = sealNonce(this.start, index, plaintext.byteLength, MAX_GROUPED_PAYLOAD);
		this.#next = index + 1;
		try {
			const payload = await this.#key.encrypt(iv, plaintext);
			this.#check();
			this.#inner.writeFrame({ payload, timestamp });
		} catch (err) {
			const error = err instanceof Error ? err : new Error(String(err));
			this.#abort(error);
			throw error;
		}
	}

	#check(): void {
		const aborted = this.#aborted ?? this.#writer.aborted;
		if (aborted) throw aborted;
		if (this.#inner.closed.peek() !== undefined) throw new Error("group is closed");
	}

	/** Finish the group after every pending write. Idempotent; no new writes are accepted. */
	finish(): void {
		if (this.#closed) return;
		this.#closed = true;
		void this.#writer.pump.run(() => {
			if (!this.#aborted) this.#inner.finish();
		});
	}

	/**
	 * Give up this copy of the group for now, rejecting pending writes, as the net group's `abort`
	 * does; a finished or aborted group keeps its outcome.
	 */
	abort(): void {
		if (this.#closed) return;
		this.#abort(new Error("group aborted"));
	}

	// Pending writes reject with `error`; readers see the net group's abort.
	#abort(error: Error): void {
		this.#closed = true;
		this.#aborted ??= error;
		this.#inner.abort();
	}
}

/**
 * Reader for one protected group.
 *
 * A frame that fails to open ends the track: pending reads reject with its {@link Failure} and
 * the underlying subscription is released.
 */
export class Consumer {
	/** Where the group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;

	#inner: NetGroup.Consumer;
	#reader: Reader;
	// Derived from the start; a start past the profile bounds fails the first read.
	#key: Key | Failure;
	// Reads run one at a time, so frames open in transport order.
	#tail: Promise<unknown> = Promise.resolve();

	private constructor(inner: NetGroup.Consumer, reader: Reader) {
		this.#inner = inner;
		this.#reader = reader;
		this.start = inner.start;
		try {
			this.#key = reader.keys.key(inner.start);
		} catch (err) {
			// Only a Failure is thrown.
			this.#key = err as Failure;
		}
	}

	/** @internal */
	static make(inner: NetGroup.Consumer, reader: Reader): Consumer {
		return new Consumer(inner, reader);
	}

	/**
	 * Read the next decrypted frame, or `undefined` at the end of the group.
	 *
	 * Rejects with {@link Failure} `identity`, `oversize`, or `authentication` when a frame fails
	 * to open, which ends the track, or a net error from the underlying group.
	 */
	readFrame(): Promise<Frame | undefined> {
		const result = this.#tail.then(() => this.#read());
		this.#tail = result.catch(() => {});
		return result;
	}

	async #read(): Promise<Frame | undefined> {
		this.#check();
		let frame: Awaited<ReturnType<NetGroup.Consumer["readFrameIndex"]>>;
		try {
			frame = await this.#inner.readFrameIndex();
		} catch (err) {
			this.#check();
			throw err;
		}
		this.#check();
		if (!frame) return undefined;

		// The frame's transport index is the nonce half, so a group resumed above frame 0 still opens.
		try {
			const key = this.#key;
			if (key instanceof Failure) throw key;
			const iv = openNonce(this.start, frame.index, frame.payload.byteLength, MAX_GROUPED_PAYLOAD);
			// A failure queued ahead of this open ends it before any crypto runs.
			const payload = await this.#reader.pump.run(() => {
				this.#check();
				return key.decrypt(iv, frame.payload);
			});
			this.#check();
			return { timestamp: frame.timestamp, payload };
		} catch (err) {
			// Every refusal means the frame did not come from the publisher as addressed. Every
			// reader reports the first failure, which a sibling may have recorded mid-open.
			if (err instanceof Failure) {
				const first = this.#reader.terminal.fail(err);
				this.#inner.close();
				throw first;
			}
			throw err;
		}
	}

	// Once the track has failed, drop this group's net reader too, releasing its demand.
	#check(): void {
		const failed = this.#reader.terminal.failed;
		if (!failed) return;
		this.#inner.close();
		throw failed;
	}

	/** Stop reading this group, releasing its demand. Idempotent. */
	// fallow-ignore-next-line unused-class-member
	close(): void {
		this.#inner.close();
	}
}
