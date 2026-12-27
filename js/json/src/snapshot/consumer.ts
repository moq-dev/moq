import { Duration } from "@moq/clock";
import type * as Moq from "@moq/net";
import type { Timed } from "@moq/net";

import { Decoder } from "./decoder.ts";
import type { Config as CodecConfig } from "./encoder.ts";

/**
 * How many times in a row a reader joins the track again for one group without reading a new frame
 * of it, so a group that is always reset is given up until the next one. Through an origin, which
 * itself asks twice more, that survives 26 resets; a publisher short of stream credit was seen to
 * reset one nine times within an update or two.
 */
const MAX_REJOINS = 8;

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
 * itself as a live join at a zero max, and keeps that subscription to itself: a group is skipped once a
 * newer one arrives, and a lower group the subscription still owes never holds up a newer one.
 * The `delay` option keeps superseded groups for a reader that applies each snapshot at
 * its timestamp.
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
	#source: Pick<Moq.Track.Consumer, "subscribe">;
	#subscriber: Moq.Track.Subscriber;
	#track: Moq.Track.Ordered;
	#decoder: Decoder<T>;
	#priority: number;
	// How long superseded groups remain deliverable.
	#delay: Duration;
	#snapshotOnly: boolean;
	#check?: (frame: Uint8Array) => void;

	#group?: Moq.Group.Consumer;
	#framesRead = 0;
	// The last state yielded, by its group and the frames applied. A group read again passes it first.
	#yielded?: { group: bigint; frames: number };
	// The newest group lost, how many times the track was joined again for it since `frames` of it
	// were read, and whether no group past it was taken, nor the track joined again, since it was
	// last lost.
	#lost?: { group: bigint; frames: number; rejoins: number; waiting: boolean };
	#closed = false;
	// The read in flight: reads share the group and decoder, so each starts once the last settles.
	#reading: Promise<unknown> = Promise.resolve();

	constructor(config: Consumer.Config<T>) {
		this.#priority = config.priority ?? 0;
		this.#snapshotOnly = config.snapshotOnly ?? false;
		this.#check = config.check;
		const delay = config.delay ?? Duration.ZERO;
		this.#delay = delay;
		this.#source = config.track;
		this.#subscriber = this.#subscribe();
		this.#track = this.#subscriber.ordered();
		this.#decoder = new Decoder(config);
	}

	#subscription(): Moq.Track.Subscription {
		return { ranges: [{ start: { live: { min: null, max: this.#delay } }, priority: this.#priority }] };
	}

	// Whether a newer group supersedes the rest at once. A source holding one subscription, such as a
	// window of history, may read every one.
	#supersedes(): boolean {
		return (this.#track.subscription.peek()?.ranges ?? []).every(
			({ start }) =>
				typeof start === "object" && (start.live.max === undefined || start.live.max?.isZero() === true),
		);
	}

	#subscribe(): Moq.Track.Subscriber {
		return this.#source.subscribe(this.#subscription());
	}

	/** Update the live join window used to retain superseded snapshots. */
	setDelay(delay: Consumer.Delay): void {
		if (this.#closed) return;
		this.#delay = delay.max;
		this.#track.update(this.#subscription());
	}

	/**
	 * Resolve the track's immutable publisher properties on the consumer's own subscription, such as
	 * its timescale, or `undefined` once {@link close} ends it first. Mirrors the Rust `poll_info`.
	 */
	// fallow-ignore-next-line unused-class-member
	async info(): Promise<Moq.Track.Info | undefined> {
		if (this.#closed) return undefined;
		try {
			const info = await this.#track.info();
			return this.#closed ? undefined : info;
		} catch (err) {
			// Closing settles a pending read cleanly; any other failure is the subscription's own.
			if (this.#closed) return undefined;
			throw err;
		}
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
				for (let group = this.#tryNextGroup(); group; group = this.#tryNextGroup()) {
					this.#group?.close();
					this.#group = group;
					this.#framesRead = 0;
				}
			}

			if (!this.#group) {
				// Advance to the next group with a higher sequence number (skipping late arrivals).
				let next = this.#tryNextGroup();
				if (!next) {
					this.#rejoin();
					const item = await this.#track.nextItem();
					if (this.#closed) {
						item?.group?.close();
						return undefined;
					}
					if (!item) return undefined;
					next = this.#take(item);
					if (!next) continue;
				}
				// The track hands over every group it holds, however old. An error it ends with waits for
				// the read after this group.
				while (this.#supersedes()) {
					let newer: Moq.Group.Consumer | undefined;
					try {
						newer = this.#tryNextGroup();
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
				this.#lose(group.start);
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
						this.#lose(group.start);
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

	// The next group already here, noting each one the track gave up on.
	#tryNextGroup(): Moq.Group.Consumer | undefined {
		for (;;) {
			const item = this.#track.tryNextItem();
			if (!item) return undefined;
			const group = this.#take(item);
			if (group) return group;
		}
	}

	// The group `item` holds, or `undefined` for a gap, which is lost.
	#take(item: Moq.Track.Item): Moq.Group.Consumer | undefined {
		if (item.kind === "gap") this.#lose(item.end - 1n);
		else if (this.#lost) this.#lost.waiting = false;
		return item.group;
	}

	// Note that group `start` was lost, or every group up to it.
	#lose(start: bigint): void {
		const lost = this.#lost;
		const frames = this.#yielded?.group === start ? this.#yielded.frames : 0;
		if (lost && (start < lost.group || (start === lost.group && frames <= lost.frames))) lost.waiting = true;
		else this.#lost = { group: start, frames, rejoins: 0, waiting: true };
	}

	// Join the track again when the newest group was lost and nothing newer is here: its publisher
	// may not open another for a long time. A track that ended is not joined again.
	#rejoin(): void {
		const lost = this.#lost;
		if (!lost?.waiting || this.#track.closed.peek() !== undefined) return;
		lost.waiting = false;
		if (lost.rejoins === MAX_REJOINS) return;
		lost.rejoins += 1;
		let subscriber: Moq.Track.Subscriber;
		try {
			subscriber = this.#subscribe();
		} catch {
			// A closed broadcast takes no subscription, but the track already open reads on.
			return;
		}
		// A source holding one subscription, such as a window of history, has no other to join.
		if (subscriber === this.#subscriber) return;
		// Closed only now, so the track stays wanted throughout.
		this.#track.close();
		this.#subscriber = subscriber;
		this.#track = subscriber.ordered();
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
	/** The live join window for a snapshot reader. */
	export type Delay = {
		/** Deprecated and ignored: `max` alone decides how far back the reader joins. */
		min: Duration;
		/** How long superseded groups remain deliverable, and so how far behind the live edge to join. */
		max: Duration;
	};

	/** Snapshot consumer options, including the source track. */
	export type Config<T> = Pick<CodecConfig<T>, "schema"> & {
		/**
		 * The track to read: a {@link Moq.Track.Consumer}, or a {@link Moq.Track.Producer} to read
		 * in-process. The consumer subscribes to it at `delay`, with default options
		 * otherwise, and again when its newest group is lost, unless `subscribe` returns the same
		 * subscription.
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
		/** Delivery priority of the consumer's subscription, higher first; defaults to 0. */
		priority?: number;
		/**
		 * The reader's playout delay behind the live edge: the subscription's live join's `max`;
		 * defaults to zero, which skips a snapshot the moment a newer one arrives. A reader that holds each
		 * snapshot until media reaches its timestamp sets its delay, so a superseded snapshot it may still
		 * need stays deliverable that long and `next()` yields it.
		 */
		delay?: Duration;
		/** Read each group's snapshot and nothing after it. Defaults to `false`. @internal */
		snapshotOnly?: boolean;
		/** Throws to refuse a frame before it is parsed, which rejects the read. @internal */
		check?: (frame: Uint8Array) => void;
	};
}
