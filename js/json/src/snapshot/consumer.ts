import type { Duration } from "@moq/clock";
import type { Timed } from "@moq/net";
import * as Moq from "@moq/net";

import { Rejoining } from "../track.ts";
import { Decoder } from "./decoder.ts";
import type { Config as CodecConfig } from "./encoder.ts";

// `subscription` with each live join reaching back `delay`, when one is set.
function delayed(subscription?: Moq.Track.Subscription, delay?: Duration): Moq.Track.Subscription | undefined {
	if (delay === undefined) return subscription;
	const asked = subscription?.ranges ? subscription : Moq.Track.Subscription.default();
	const ranges = asked.ranges?.map((range) =>
		typeof range.start === "object" ? { ...range, start: { live: { ...range.start.live, max: delay } } } : range,
	);
	return { ...asked, ranges };
}

/**
 * Consumes a JSON value from a track, reconstructing it from snapshots and deltas.
 *
 * A {@link Decoder} that owns its track: it reads groups, routes each frame by its position, and
 * yields each reconstructed value with the timestamp of the frame that produced it. Two reads:
 * {@link next} yields each state in order, skipping every group a newer one supersedes,
 * and {@link latest} skips to the newest state, for a caller that only wants the current value.
 * What {@link latest} skips is gone, so a later {@link next} resumes after it. Overlapping reads
 * take turns in call order.
 * A frame that fails to decode (malformed JSON, a repeated key, a delta that cannot apply, a value past `maxSize`) costs
 * only its group: the consumer logs a warning, drops the rest of that group, and resyncs from the
 * next group's snapshot.
 * A newest group whose delivery fails is read again by joining the track again, so the reader does
 * not wait for a live publisher's next group: under the track's `refresh` ratio the group is cheap to
 * repeat, and past it a join may ask for a fresh one.
 * A value that fails the `schema` rejects the read like any other failure: the publisher broke the
 * contract, so the caller ends the subscription instead of reading on.
 * When something else already owns the track, use the {@link Decoder} directly.
 *
 * A snapshot is superseded the moment a newer one exists, so by default the consumer subscribes
 * itself as a live join at a zero max: a group is skipped once a newer one arrives, and a lower group
 * the subscription still owes never holds up a newer one. The `subscription` option asks for something
 * else, and `delay` keeps superseded groups for a reader that applies each snapshot at its timestamp.
 * {@link close} ends the subscription.
 *
 * Pass a `Track.Consumer`. The consumer opens its own subscription.
 *
 * @example
 * ```ts
 * import { Snapshot } from "@moq/json";
 * import type { Track } from "@moq/net";
 * declare const track: Track.Consumer;
 * const reader = new Snapshot.Consumer({ track });
 * try {
 *     console.log(await reader.next());
 * } finally {
 *     reader.close();
 * }
 * ```
 */
export class Consumer<T> {
	#track: Rejoining;
	#decoder: Decoder<T>;
	#subscription?: Moq.Track.Subscription;
	// What replaces the max of each live join asked for.
	#delay?: Duration;
	#snapshotOnly: boolean;
	#check?: (frame: Uint8Array) => void;

	#group?: Moq.Group.Consumer;
	#framesRead = 0;
	// The last state yielded, by its group and the frames applied. A group read again passes it first.
	#yielded?: { group: bigint; frames: number };
	#closed = false;
	// The read in flight: reads share the group and decoder, so each starts once the last settles.
	#reading: Promise<unknown> = Promise.resolve();

	constructor(config: Consumer.Config<T>) {
		this.#snapshotOnly = config.snapshotOnly ?? false;
		this.#check = config.check;
		this.#subscription = config.subscription;
		this.#delay = config.delay;
		this.#track = new Rejoining(config.track, delayed(config.subscription, config.delay));
		this.#decoder = new Decoder(config);
	}

	// Whether a newer group supersedes the rest at once. A source holding one subscription, such as a
	// window of history, may read every one.
	#supersedes(): boolean {
		return this.#track.ranges.every(
			({ start }) =>
				typeof start === "object" && (start.live.max === undefined || start.live.max?.isZero() === true),
		);
	}

	/**
	 * Replace what the consumer asks of the track, now and each time it subscribes again. A delay set
	 * with {@link setDelay} still applies.
	 */
	// fallow-ignore-next-line unused-class-member
	update(subscription: Moq.Track.Subscription): void {
		this.#track.update(delayed(subscription, this.#delay) ?? subscription);
		this.#subscription = subscription;
	}

	/**
	 * Replace the `delay` option: how long a superseded snapshot stays deliverable, or `undefined` for
	 * what the subscription asks.
	 */
	setDelay(delay?: Duration): void {
		this.#track.update(delayed(this.#subscription, delay) ?? Moq.Track.Subscription.default());
		this.#delay = delay;
	}

	/**
	 * Resolve the track's immutable publisher properties on the consumer's own subscription, such as
	 * its timescale, or `undefined` once {@link close} ends it first. Mirrors the Rust `poll_info`.
	 */
	// fallow-ignore-next-line unused-class-member
	info(): Promise<Moq.Track.Info | undefined> {
		return this.#track.info();
	}

	/** End the consumer's subscription; a pending or later read returns `undefined`. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#group?.close();
		this.#track.close();
	}

	/**
	 * Get the next state in order, or `undefined` once the track ends.
	 *
	 * Yields one state per frame from the group it is reading, and skips every group a newer one
	 * supersedes. Each yield copies the whole state; use {@link latest} to skip straight to the head. A state already yielded is not
	 * yielded again when its group is read again.
	 */
	next(): Promise<Timed<T> | undefined> {
		return this.#queue(false);
	}

	/**
	 * Get the newest state, or `undefined` once the track ends.
	 *
	 * Skips to the newest group and applies every frame already buffered in it, yielding only the
	 * last: a late joiner (or any consumer that has fallen behind) catches up to the head in one
	 * step instead of replaying every superseded state. Frames are still applied in order (the
	 * merge patches are sequential), each at the cost of its own size rather than the state's; only
	 * the state yielded is copied. Blocks
	 * when nothing newer than the last yield has arrived. A frame that fails to decode drops its
	 * whole group, frames already applied included, and the read waits for the next snapshot.
	 */
	latest(): Promise<Timed<T> | undefined> {
		return this.#queue(true);
	}

	#queue(skip: boolean): Promise<Timed<T> | undefined> {
		const read = this.#reading.then(() => this.#read(skip));
		this.#reading = read.catch(() => undefined);
		return read;
	}

	async #read(skip: boolean): Promise<Timed<T> | undefined> {
		for (;;) {
			// Checked again after every wait: a read that resumes after close ends, not reads on.
			if (this.#closed) return undefined;
			if (skip) {
				// Jump to the newest group the reader already has; a newer one supersedes the rest.
				// Taking groups, not the track's largest position, ignores datagrams (which share
				// the sequence space).
				// Mirrors the Rust consumer. A newer group restarts from a full snapshot, so switching mid-group loses
				// nothing but stale state.
				for (let group = this.#track.tryNextGroup(); group; group = this.#track.tryNextGroup()) {
					this.#group?.close();
					this.#group = group;
					this.#framesRead = 0;
				}
			}

			if (!this.#group) {
				let next = await this.#track.nextGroup();
				if (this.#closed) {
					next?.close();
					return undefined;
				}
				if (!next) return undefined;
				// The track hands over every group it holds, however old. An error it ends with waits for
				// the read after this group.
				while (this.#supersedes()) {
					let newer: Moq.Group.Consumer | undefined;
					try {
						newer = this.#track.tryNextGroup();
					} catch {
						break;
					}
					if (!newer) break;
					next.close();
					next = newer;
				}
				this.#group = next;
				// The next frame is the new group's snapshot, which also restarts the decoder's window.
				this.#framesRead = 0;
			}

			const group = this.#group;
			let frame: Moq.Group.Frame | undefined;
			try {
				frame = await group.readFrame();
			} catch {
				if (this.#closed) return undefined;
				// A failed group is that group's gap. Resync from a group read from its snapshot
				// (frame 0), so no partial state is presented; only the track's own error, from the
				// next group read, ends the consumer.
				group.close();
				this.#group = undefined;
				this.#track.lose(group.start);
				continue;
			}
			if (this.#closed) return undefined;

			if (!frame) {
				// The group is exhausted; advance to the next one.
				this.#group = undefined;
				continue;
			}

			if (!this.#apply(group, frame.payload)) continue;
			if (this.#snapshotOnly) {
				group.close();
				this.#group = undefined;
			} else if (skip) {
				// Apply the rest of the backlog but yield only the head. A group that fails here is
				// a gap too: yield what it held, and the next read resyncs from the next group.
				let applied = true;
				for (;;) {
					let more: Moq.Group.Frame | undefined;
					try {
						more = group.tryReadFrame();
					} catch {
						group.close();
						this.#group = undefined;
						this.#track.lose(group.start);
						break;
					}
					if (!more) break;
					applied = this.#apply(group, more.payload);
					if (!applied) break;
					frame = more;
				}
				// A frame that failed to decode left no state to yield (unlike a lost group, the
				// decoder already cleared it); resync from the next group.
				if (!applied) continue;
			}

			// A track joined again repeats what was already read.
			const last = this.#yielded;
			if (last && (group.start < last.group || (group.start === last.group && this.#framesRead <= last.frames)))
				continue;
			this.#yielded = { group: group.start, frames: this.#framesRead };
			this.#track.advance(group.start);
			this.#track.progress();

			// Every group starts with a snapshot, so a frame has been applied to one by now.
			return { value: this.#decoder.decode() as T, at: frame.timestamp };
		}
	}

	/** Iterate over every state in order, as {@link next} yields them, until the track ends. */
	async *[Symbol.asyncIterator](): AsyncIterator<Timed<T>> {
		for (;;) {
			const state = await this.next();
			if (state === undefined) return;
			yield state;
		}
	}

	// Frame 0 of a group is a snapshot, the rest are merge patches. A frame that fails to decode
	// leaves nothing to apply the rest of its group to, so the group is dropped and the read resyncs
	// from the next group's snapshot; returns false when that happened.
	#apply(group: Moq.Group.Consumer, payload: Uint8Array): boolean {
		this.#check?.(payload);
		try {
			if (this.#framesRead === 0) {
				this.#decoder.snapshot(payload);
			} else {
				this.#decoder.delta(payload);
			}
		} catch (err) {
			console.warn(`snapshot frame refused; waiting for a newer group: group=${group.start}`, err);
			group.close();
			this.#group = undefined;
			this.#framesRead = 0;
			return false;
		}
		this.#framesRead += 1;
		return true;
	}
}

/** Types for {@link Consumer}. */
export namespace Consumer {
	/** Snapshot consumer options, including the source track. */
	export type Config<T> = Pick<CodecConfig<T>, "schema"> & {
		/**
		 * The track to read: a {@link Moq.Track.Consumer}, or a {@link Moq.Track.Producer} to read
		 * in-process. The consumer subscribes to it with `subscription`, and again when its newest group
		 * is lost, unless `subscribe` returns the same subscription.
		 */
		track: Pick<Moq.Track.Consumer, "subscribe">;
		/**
		 * Maximum bytes in a frame or the compact JSON of the reconstructed value.
		 *
		 * Defaults to 32 MiB, the most a producer puts in a group. `Infinity` leaves only the transport's
		 * own frame limit, so a group of deltas can grow the value without bound. A {@link Consumer} skips
		 * a group that exceeds it, like any frame that fails to decode, logging a warning.
		 */
		maxSize?: number;
		/**
		 * What the consumer asks of the track, each time it subscribes. Defaults to
		 * `Track.Subscription.default()`, which skips a snapshot the moment a newer one arrives.
		 */
		subscription?: Moq.Track.Subscription;
		/**
		 * The reader's playout delay behind the live edge, which replaces the `max` of every live join in
		 * `subscription`; omitted, each keeps its own. A reader that holds each snapshot until media
		 * reaches its timestamp sets its delay, so a superseded snapshot it may still need stays
		 * deliverable that long and `next()` yields it.
		 */
		delay?: Duration;
		/** Read each group's snapshot and nothing after it. Defaults to `false`. @internal */
		snapshotOnly?: boolean;
		/** Throws to refuse a frame before it is parsed, which rejects the read. @internal */
		check?: (frame: Uint8Array) => void;
	};
}
