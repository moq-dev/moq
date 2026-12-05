import type * as Moq from "@moq/net";
import { Errors as NetError } from "@moq/net";

import { frameTime } from "../time.ts";
import { type Config as CodecConfig, Encoder } from "./encoder.ts";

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
		// Encode first, so a record that cannot be encoded never opens the group.
		let payload: Uint8Array;
		try {
			payload = this.#encoder.encode(value);
		} catch (err) {
			if (err instanceof NetError.FrameTooLarge) throw err;
			// A record that can't be encoded is as lost as one the group rejects: the log is missing it
			// either way. Nothing was published, so this only has to end the track.
			this.#abort(err);
			throw err;
		}

		try {
			if (this.#group) {
				this.#group.writeFrame({ payload, timestamp: frameTime(this.#group, at) });
			} else {
				this.#group = this.#track.appendGroup({ payload, timestamp: at });
			}
		} catch (err) {
			// The group is live, so the record is a hole in the log and a second group would hand
			// consumers that gap dressed up as a complete log.
			this.#abort(err);
			throw err;
		}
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
		const abort = err instanceof Error ? err : new Error(String(err));

		// The track's abort ends the open group with `abort`, so its readers see the cause; the
		// group's own abort after it only covers a copy the track no longer reaches.
		this.#track.abort(abort);
		this.#group?.abort();
		this.#group = undefined;
		this.#closed = true;
	}

	/** Finish the track, closing the group. Idempotent; a later append throws. */
	finish(): void {
		if (this.#closed) return;
		this.#group?.finish();
		this.#group = undefined;
		this.#track.finish();
		this.#track.close();
		// Terminal only once the track ended, so an abort after a failed finish still reaches readers.
		this.#closed = true;
	}
}

/** Types for {@link Producer}. */
export namespace Producer {
	/** Stream producer options, including the destination track. */
	export type Config<T> = CodecConfig<T> & { track: Moq.Track.Producer };
}
