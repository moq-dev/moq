import type * as Moq from "@moq/net";
import { Errors as NetError } from "@moq/net";

import { frameTime } from "../time.ts";
import { type Config as CodecConfig, Encoder, type Pending } from "./encoder.ts";

/**
 * A log its producer finished: it takes no more records. {@link Producer.finish} returns it,
 * mirroring the Rust `stream::Finished`; the producer itself still refuses an append after the
 * finish.
 */
// biome-ignore lint/suspicious/noEmptyInterface: nothing is left to call once the track is released.
export interface Finished {}

/**
 * Publishes an ordered log of JSON records to a track, one record per frame in a single group.
 *
 * An {@link Encoder} that owns its track. When something else already owns the track, use the
 * {@link Encoder} directly.
 */
export class Producer<T> {
	#track: Moq.Track.Producer;
	#encoder: Encoder<T>;

	// The single group carrying the whole log, opened on the first append.
	#group?: Moq.Group.Producer;
	// Whether the track already ended, cleanly or not, so a later finish or close changes nothing.
	#closed = false;
	// The append failure that ended the log, which every later append and finish reports.
	#failed?: Error;

	/** Wrap a track to publish a record log into it. */
	constructor(config: Producer.Config<T>) {
		this.#track = config.track;
		this.#encoder = new Encoder(config);
	}

	/**
	 * Append one record to the log.
	 *
	 * A record beyond the whole-frame limit throws `FrameTooLarge` before it is written.
	 *
	 * A record that cannot be written ends the track: a log missing a record is not the
	 * lossless log this mode promises, so the failure is surfaced rather than papered over with a
	 * second group. The track closes without finishing, so a consumer sees it end short instead of
	 * a log that merely looks complete, and every later append or finish throws the cause.
	 *
	 * `at` is when the value was captured, written as its frame timestamp. On a scale-less track it
	 * is {@link Moq.Time.Timestamp.unscaled} at a group key instead: the first record opens the log's
	 * group there, and every record carries that group's key.
	 */
	append(value: T, at: Moq.Time.Timestamp): void {
		if (this.#failed) throw this.#failed;
		// A stale append to an ended log is the caller's mistake, not a hole in the log: refused
		// before the track does, it can't record a failure that would fail a completed log's finish.
		if (this.#closed) throw new Error("track is closed");
		// Encode first: the group opens with its first record, and the record stays uncommitted until
		// the write lands.
		let record: Pending;
		try {
			record = this.#encoder.encode(value);
		} catch (err) {
			if (err instanceof NetError.FrameTooLarge) throw err;
			// A record that can't be encoded is as lost as one the group rejects: the log is missing it
			// either way. Nothing was published, so this only has to end the track.
			this.#fail(err);
			throw err;
		}

		try {
			if (this.#group) {
				this.#group.writeFrame({ payload: record.payload, timestamp: frameTime(this.#group, at) });
			} else {
				this.#group = this.#track.appendGroup({ payload: record.payload, timestamp: at });
			}
		} catch (err) {
			// The group is live, so the record is a hole in the log and a second group would hand
			// consumers that gap dressed up as a complete log.
			this.#fail(err);
			throw err;
		}

		record.commit();
	}

	#fail(err: unknown): void {
		this.#failed = err instanceof Error ? err : new Error(String(err));
		this.close();
	}

	/**
	 * Release the track without finishing it, so readers see it end short rather than a complete
	 * log. Idempotent, and a no-op after {@link finish}: the log is already complete.
	 */
	close(): void {
		if (this.#closed) return;
		this.#group?.abort();
		this.#group = undefined;
		this.#track.close();
		this.#closed = true;
	}

	/**
	 * Finish the track, closing the group, and return it as {@link Finished}. A log a failed append
	 * already ended can't finish, so this throws that append's cause.
	 */
	finish(): Finished {
		if (this.#failed) throw this.#failed;
		if (this.#closed) return this;
		this.#group?.finish();
		this.#group = undefined;
		this.#track.finish();
		this.#track.close();
		// Terminal only once the track ended, so a close after a failed finish still releases it.
		this.#closed = true;
		return this;
	}
}

/** Types for {@link Producer}. */
export namespace Producer {
	/** Stream producer options, including the destination track. */
	export type Config<T> = CodecConfig<T> & { track: Moq.Track.Producer };
}
