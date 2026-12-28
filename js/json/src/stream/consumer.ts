import type { Timed } from "@moq/net";
import * as Moq from "@moq/net";
import { race } from "@moq/signals";
import { readInfo } from "../track.ts";
import { Decoder } from "./decoder.ts";
import type { Config as CodecConfig } from "./encoder.ts";

/**
 * Thrown by a stream read when the track carried a second group, which a lossless log cannot do.
 *
 * A stream is a single group by construction: a publisher that cannot write a record ends the
 * track rather than rolling. A second group therefore means whatever would have completed the
 * first is gone, so the read reports it instead of handing back the remainder as a continuous log.
 *
 * Mirrors the Rust `moq_json::Error::Rolled`.
 */
export class Rolled extends Error {
	constructor() {
		super("rolled: the stream carried a second group, so records are missing");
		this.name = "Rolled";
	}
}

// The log is read oldest first whatever order was asked, so a second group a broken publisher opens
// is caught as Rolled rather than read ahead of the first. Mirrors the Rust `Consumer::new`.
function ascending(subscription?: Moq.Track.Subscription): Moq.Track.Subscription {
	const ranges = subscription?.ranges ?? Moq.Track.Subscription.default().ranges ?? [];
	return { ...subscription, ranges: ranges.map((range) => ({ ...range, order: "ascending" })) };
}

/**
 * Consumes an ordered log of JSON records from a track, yielding every record in order with its
 * frame's timestamp.
 *
 * A {@link Decoder} that owns its track, reading one record per frame. The log is a single group,
 * which is what makes the mode lossless: rolling to a second group means the records that would
 * have completed the first are gone, so a {@link Producer} that cannot write ends the track
 * instead. A second group is therefore a broken publisher, and reading it would present a gap as a
 * continuous log, so it throws {@link Rolled} rather than yielding the remainder. When something
 * else already owns the track, use the {@link Decoder} directly.
 *
 * The failure does not wait for the first group to end: whatever has already arrived in it is
 * yielded, and the read then throws rather than blocking on a group a broken publisher may never
 * finish.
 *
 * Pass a `Track.Consumer`. The consumer opens its own subscription, which {@link close} ends.
 *
 * @example
 * ```ts
 * import { Stream } from "@moq/json";
 * import type { Track } from "@moq/net";
 * declare const track: Track.Consumer;
 * const reader = new Stream.Consumer({ track });
 * try {
 *     console.log(await reader.next());
 * } finally {
 *     reader.close();
 * }
 * ```
 */
export class Consumer<T> {
	#track: Moq.Track.Subscriber;
	#decoder: Decoder<T>;

	#group?: Moq.Group.Consumer;
	// The read in flight: overlapping reads take turns in call order, since two at once would await
	// the same `recvGroup` and the second would take the first's group for a rolled log.
	#reading: Promise<unknown> = Promise.resolve();
	// Whether the log's one group has been taken, so a second is a rolled log rather than the first.
	#taken = false;
	#closed = false;
	// The in-flight `recvGroup`, tagged for the race and built once: a frame read that wins leaves it
	// outstanding, a second call would take a second group off the track, and tagging it per read
	// would chain a reaction onto it for every record in the log. Cleared only when the group it
	// carries is taken, so a second group stays resolved here and every later read fails on it again.
	#pending?: Promise<{ group: Moq.Group.Consumer | undefined }>;

	constructor(config: Consumer.Config<T>) {
		this.#track = config.track.subscribe(ascending(config.subscription));
		this.#decoder = new Decoder({ schema: config.schema });
	}

	/** Replace what the consumer asks of the track. The log is still read oldest first. */
	// fallow-ignore-next-line unused-class-member
	update(subscription: Moq.Track.Subscription): void {
		if (!this.#closed) this.#track.update(ascending(subscription));
	}

	/**
	 * Resolve the track's immutable publisher properties on the consumer's own subscription, such as
	 * its timescale, or `undefined` once {@link close} ends it first. Mirrors the Rust `poll_info`.
	 */
	// fallow-ignore-next-line unused-class-member
	info(): Promise<Moq.Track.Info | undefined> {
		return readInfo(this.#track, () => this.#closed);
	}

	/** End the consumer's subscription; a pending or later read returns `undefined`. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#group?.close();
		this.#group = undefined;
		this.#track.close();
	}

	/**
	 * Get the next record with its frame's timestamp, or `undefined` once the track ends. Overlapping
	 * reads take turns in call order.
	 */
	next(): Promise<Timed<T> | undefined> {
		// A closed consumer has ended, even while a canceled read is still unwinding.
		if (this.#closed) return Promise.resolve(undefined);
		const read = this.#reading
			.then(() => this.#read())
			.then(
				// A read the close interrupted ends quietly, even with a record in hand or a failed
				// track, so this check settles last.
				(record) => (this.#closed ? undefined : record),
				(err: unknown) => {
					if (this.#closed) return undefined;
					throw err;
				},
			);
		this.#reading = read.catch(() => undefined);
		return read;
	}

	async #read(): Promise<Timed<T> | undefined> {
		for (;;) {
			if (this.#closed) return undefined;
			if (!this.#group) {
				const { group } = await this.#recvGroup();
				if (this.#closed) {
					group?.close();
					return undefined;
				}
				if (!group) return undefined;
				// The resolved `#pending` is the whole record of the failure: it is left in place, so
				// every later read arrives back here and throws again rather than reading on.
				if (this.#taken) {
					group.close();
					throw new Rolled();
				}
				this.#pending = undefined;
				this.#taken = true;
				this.#group = group;
			}

			const frame = await this.#readFrame(this.#group).catch((err: unknown) => {
				// An aborted group carries no reason, but a producer that gives it up closes the track
				// too, so a reader gets the track's error rather than the group's bare cancel.
				throw this.#track.closed.peek() ?? err;
			});
			if (this.#closed) return undefined;
			if (frame) return { value: this.#decoder.decode(frame.payload), at: frame.timestamp };

			// The log's one group is exhausted. Keep reading the track so a clean end still
			// reports the log as complete, and so a second group is caught as Rolled.
			this.#group = undefined;
		}
	}

	// Read the group's next frame, throwing {@link Rolled} if the track hands over a second group
	// first. A stream is one group, so the track is watched while the group is held: a publisher
	// that opens a second and leaves the first open would otherwise park this read forever on a log
	// that has already lost records.
	async #readFrame(group: Moq.Group.Consumer): Promise<Moq.Group.Frame | undefined> {
		// Drain what already arrived before consulting the track, so only a read that would really
		// block depends on which of the two lands first.
		const buffered = group.tryReadFrame();
		if (buffered) return buffered;

		const frame = group.readFrame();
		const winner = await race([frame.then((frame) => ({ frame }) as const), this.#recvGroup()]);
		if ("frame" in winner) return winner.frame;
		if (this.#closed) {
			winner.group?.close();
			return undefined;
		}

		if (winner.group) {
			// Close both rather than drain the rest of a log that has already lost records. Closing the
			// held group settles the read that just lost, which otherwise stays registered on the
			// group's signals and keeps this consumer's subscription reachable after the caller drops
			// it. The next read then waits on the track, where the second group is still resolved.
			group.close();
			winner.group.close();
			this.#group = undefined;
			throw new Rolled();
		}

		// The track is finished, which does not truncate the group in hand.
		return await frame;
	}

	// Receive the track's next group, reusing the in-flight read a frame may have raced and won.
	//
	// Arrival order rather than sequence order, because there is only ever one group to take and a
	// second one has to be seen whatever its sequence. The monotonic `nextGroup` would drop a late
	// lower sequence, which is the very loss this reports.
	#recvGroup(): Promise<{ group: Moq.Group.Consumer | undefined }> {
		this.#pending ??= this.#track.recvGroup().then((group) => ({ group }));
		return this.#pending;
	}

	/** Iterate over every record in order, until the track ends. */
	async *[Symbol.asyncIterator](): AsyncIterator<Timed<T>> {
		for (;;) {
			const record = await this.next();
			if (record === undefined) return;
			yield record;
		}
	}
}

/** Types for {@link Consumer}. */
export namespace Consumer {
	/** Stream consumer options, including the source track. */
	export type Config<T> = CodecConfig<T> & {
		/**
		 * The track to read: a {@link Moq.Track.Consumer}, or a {@link Moq.Track.Producer} to read
		 * in-process.
		 */
		track: Pick<Moq.Track.Consumer, "subscribe">;
		/**
		 * What the consumer asks of the track, always oldest first. Defaults to
		 * `Track.Subscription.default()`, joining at the latest group: the log, which is one group.
		 */
		subscription?: Moq.Track.Subscription;
	};
}
