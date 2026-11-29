import type * as Moq from "@moq/net";
import { Error as NetError } from "@moq/net";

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
	// Whether the track already ended, cleanly or not, so a later finish or abort changes nothing.
	#closed = false;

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
	 * second group. The track is aborted rather than closed cleanly, so a consumer sees the failure
	 * instead of a log that merely looks complete.
	 *
	 * `at` is when the value was captured, written as its frame timestamp. On a scale-less track it
	 * is {@link Moq.Time.Timestamp.unscaled} at a group key instead: the first record opens the log's
	 * group there, and every record carries that group's key.
	 */
	append(value: T, at: Moq.Time.Timestamp): void {
		// Encode first, so a value that can't be serialized doesn't publish an empty group that
		// subscribers would advance into and wait on. Opening the group afterwards is safe because
		// the record stays uncommitted until the write lands.
		let record: Pending;
		try {
			record = this.#encoder.encode(value);
		} catch (err) {
			if (err instanceof NetError.FrameTooLarge) throw err;
			// A record that can't be encoded is as lost as one the group rejects: the log is missing it
			// either way. Nothing was published, so this only has to end the track.
			this.#abort(err);
			throw err;
		}

		this.#group ??= this.#track.appendGroup(at);

		try {
			this.#group.writeFrame({ payload: record.payload, timestamp: frameTime(this.#group, at) });
		} catch (err) {
			// The group is live, so the record is a hole in the log and a second group would hand
			// consumers that gap dressed up as a complete log.
			this.#abort(err);
			throw err;
		}

		record.commit();
	}

	/**
	 * Abort the track with `err`, so readers see the cause rather than a complete log. Idempotent,
	 * and a no-op after {@link finish}: the log is already complete.
	 */
	abort(err: Error): void {
		this.#abort(err);
	}

	// End the track with an error, so a consumer sees the failure rather than a clean end.
	#abort(err: unknown): void {
		if (this.#closed) return;
		this.#closed = true;
		const abort = err instanceof Error ? err : new Error(String(err));

		// Close the group with the same error first. A consumer that already pulled it holds its own
		// handle, which the track's close no longer reaches, so dropping ours would leave a reader
		// sitting in the group with a generic error instead of the failure that ended the log.
		this.#group?.abort(abort);
		this.#group = undefined;
		this.#track.abort(abort);
	}

	/** Finish the track, closing the group, and return it as {@link Finished}. */
	finish(): Finished {
		if (this.#closed) return this;
		this.#group?.finish();
		this.#group = undefined;
		this.#track.finish();
		this.#track.close();
		// Terminal only once the track ended, so an abort after a failed finish still reaches readers.
		this.#closed = true;
		return this;
	}
}

/** Types for {@link Producer}. */
export namespace Producer {
	/** Stream producer options, including the destination track. */
	export type Config<T> = CodecConfig<T> & { track: Moq.Track.Producer };
}
