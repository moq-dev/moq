import type * as Moq from "@moq/net";

import { Rejoining } from "../track.ts";
import { Decoder, type Event, type Group, type Span } from "./decoder.ts";

/**
 * Consumes a sliding window of JSON records from a track, yielding one event per change.
 *
 * A {@link Decoder} that owns its track: it reads groups and turns each group's header into just the changes this reader has not been told about.
 * When something else already owns the track, use the {@link Decoder} directly.
 *
 * Group rolls never surface. A header restating the
 * window yields nothing for records already delivered, so this reads as one continuous stream of
 * {@link Event}s regardless of how the publisher framed them.
 *
 * Each event carries the timestamp of the frame that produced it, which on a scale-less track is
 * its group's key. The wire has no per-record time, so a record a reader first learns of from a
 * group header (one it joined after, or missed while behind) gets the header frame's time, not
 * its original push time.
 *
 * A frame that fails to decode (malformed JSON, a repeated key, an op that cannot apply) costs only
 * its group: the consumer logs a warning, drops the rest of that group, and resyncs from the next
 * group's header. A record that fails the `schema` ends the consumer instead: its read and every
 * later one reject.
 *
 * A newest group whose delivery fails is read again by joining the track again, so the reader does
 * not wait for a live publisher's next group, and reads on from the frame it lost. No event is
 * yielded twice.
 *
 * Pass a `Track.Consumer`. The consumer opens its own subscription, which {@link close} ends.
 *
 * @example
 * ```ts
 * import { Window } from "@moq/json";
 * import type { Track } from "@moq/net";
 * declare const track: Track.Consumer;
 * const reader = new Window.Consumer({ track });
 * try {
 *     console.log(await reader.next());
 * } finally {
 *     reader.close();
 * }
 * ```
 *
 * @public
 */
export class Consumer<T> {
	#track: Rejoining;
	#decoder: Decoder<T>;

	#group?: Moq.Group.Consumer;
	#framesRead = 0;
	// The newest group decoded from, until it is read whole or refused, and how many of its frames
	// were decoded. One read again continues past those, since the decoder already applied them.
	#decoding?: { group: bigint; frames: number; codec: Group };
	// Timestamp of the frame whose events the decoder is draining.
	#at?: Moq.Time.Timestamp;
	// The read in flight: reads share the group and decoder, so each starts once the last settles.
	#reading: Promise<unknown> = Promise.resolve();
	#closed = false;

	constructor(config: Consumer.Config<T>) {
		this.#track = new Rejoining(config.track, config.subscription);
		this.#decoder = new Decoder({ schema: config.schema });
	}

	/** Replace what the consumer asks of the track, now and each time it subscribes again. */
	// fallow-ignore-next-line unused-class-member
	update(subscription: Moq.Track.Subscription): void {
		this.#track.update(subscription);
	}

	/**
	 * Resolve the track's immutable publisher properties on the consumer's own subscription, such as
	 * its timescale, or `undefined` once {@link close} ends it first. Mirrors the Rust `poll_info`.
	 */
	info(): Promise<Moq.Track.Info | undefined> {
		return this.#track.info();
	}

	/** Absolute index of the oldest record in the window. */
	// fallow-ignore-next-line unused-class-member
	get offset(): number {
		return this.#decoder.offset;
	}

	/** Absolute index of the next record to arrive. */
	// fallow-ignore-next-line unused-class-member
	get end(): number {
		return this.#decoder.end;
	}

	/** Absolute index of the oldest record in the window, and of the next to arrive. */
	// fallow-ignore-next-line unused-class-member
	get range(): Span {
		return this.#decoder.range;
	}

	/** End the consumer's subscription; a pending or later read returns `undefined`. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#group?.close();
		this.#group = undefined;
		this.#decoding = undefined;
		this.#track.close();
	}

	/**
	 * Get the next event and its frame's timestamp, or `undefined` once the track ends. Overlapping
	 * reads take turns in call order.
	 */
	next(): Promise<Moq.Timed<Event<T>> | undefined> {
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

	async #read(): Promise<Moq.Timed<Event<T>> | undefined> {
		for (;;) {
			if (this.#closed) return undefined;

			// Drain what the last frame produced before reading more, so every queued event is that
			// frame's and shares its timestamp.
			let event: Event<T> | undefined;
			try {
				event = this.#decoder.next();
			} catch (err) {
				// A schema failure ends delivery for good: stop receiving what nobody will read.
				this.#group?.close();
				this.#group = undefined;
				this.#track.close();
				throw err;
			}
			// An event follows the frame that produced it, so that frame's timestamp is set.
			if (event && this.#at) return { value: event, at: this.#at };

			if (!this.#group) {
				const next = await this.#track.nextGroup();
				if (this.#closed) {
					next?.close();
					return undefined;
				}
				if (!next) return undefined;
				this.#group = next;
				this.#framesRead = 0;
			}

			const group = this.#group;
			let frame: Moq.Group.Frame | undefined;
			try {
				frame = await group.readFrame();
				if (this.#closed) return undefined;
			} catch {
				if (this.#closed) return undefined;
				// A failed group is that group's gap: the next group starts with a checkpoint that
				// accounts for everything missed, as this one does read again. Only the track's own
				// error, from the next group read, ends the consumer.
				group.close();
				this.#group = undefined;
				this.#track.lose(group.start);
				continue;
			}
			if (frame === undefined) {
				// This group is exhausted. Wait for a later one, which restates the window; the stream
				// ends only when the track does.
				this.#pass(group.start);
				continue;
			}

			this.#framesRead += 1;
			if (this.#decoding?.group !== group.start) {
				this.#decoding = { group: group.start, frames: 0, codec: this.#decoder.group() };
			}
			const decoding = this.#decoding;
			// Decoded before the group was lost.
			if (this.#framesRead <= decoding.frames) continue;
			try {
				decoding.codec.decode(frame.payload);
			} catch (err) {
				// A refused frame leaves the rest of its group misnumbered: drop the group and resync
				// from the next one's header, which restates what this reader missed. Reading it again
				// would refuse it again.
				console.warn(`window frame refused; waiting for a newer group: group=${group.start}`, err);
				group.close();
				this.#pass(group.start);
				continue;
			}
			decoding.frames = this.#framesRead;
			this.#at = frame.timestamp;
			this.#track.advance(group.start);
			this.#track.progress();
		}
	}

	// Be done with the group at `start`, which is never read again.
	#pass(start: bigint): void {
		this.#group = undefined;
		this.#decoding = undefined;
		this.#track.advance(start + 1n);
	}

	/** Iterate over events until the track ends. */
	async *[Symbol.asyncIterator](): AsyncIterator<Moq.Timed<Event<T>>> {
		for (;;) {
			const event = await this.next();
			if (event === undefined) return;
			yield event;
		}
	}
}

/** Types for {@link Consumer}. */
export namespace Consumer {
	/** Window consumer options, including the source track. */
	export type Config<T = unknown> = Decoder.Config<T> & {
		/**
		 * The track to read: a {@link Moq.Track.Consumer}, or a {@link Moq.Track.Producer} to read
		 * in-process. The consumer subscribes to it with `subscription`, and again when its newest group
		 * is lost, unless `subscribe` returns the same subscription.
		 */
		track: Pick<Moq.Track.Consumer, "subscribe">;
		/**
		 * What the consumer asks of the track, each time it subscribes. Defaults to
		 * `Track.Subscription.default()`, joining at the latest group, whose header restates the
		 * retained window. A reader that falls behind learns which records it missed, so give it a
		 * live join with a longer `max` to miss fewer.
		 */
		subscription?: Moq.Track.Subscription;
	};
}
