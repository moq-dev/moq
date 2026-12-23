import { Duration } from "@moq/clock";
import type * as Moq from "@moq/net";
import type { Timed } from "@moq/net";

import { Decoder } from "./decoder.ts";
import type { Config as CodecConfig } from "./encoder.ts";

/**
 * Consumes a JSON value from a track, reconstructing it from snapshots and deltas.
 *
 * A {@link Decoder} that owns its track: it reads groups, routes each frame by its position, and
 * yields each reconstructed value with the timestamp of the frame that produced it. Two reads:
 * {@link next} yields each state in order, skipping every group a newer one supersedes,
 * and {@link latest} skips to the newest state, for a caller that only wants the current value.
 * What {@link latest} skips is gone, so a later {@link next} resumes after it. Overlapping reads
 * take turns in call order.
 * A frame that fails to decode (malformed JSON, a repeated key, a delta that cannot apply) costs
 * only its group: the consumer logs a warning, drops the rest of that group, and resyncs from the
 * next group's snapshot.
 * A value that fails the `schema` rejects the read like any other failure: the publisher broke the
 * contract, so the caller ends the subscription instead of reading on.
 * When something else already owns the track, use the {@link Decoder} directly.
 *
 * A snapshot is superseded the moment a newer one exists, so by default the consumer subscribes
 * itself as a live join at a zero lag and max, and keeps that subscription to itself: a group is skipped once a
 * newer one arrives, and a lower group the subscription still owes never holds up a newer one.
 * The `delay` option keeps superseded groups for a reader that applies each snapshot at
 * its timestamp.
 * {@link close} ends the subscription.
 */
export class Consumer<T> {
	#track: Moq.Track.Ordered;
	#decoder: Decoder<T>;
	#priority: number;
	#snapshotOnly: boolean;
	#check?: (frame: Uint8Array) => void;

	#group?: Moq.Group.Consumer;
	#framesRead = 0;
	#closed = false;
	// The read in flight: reads share the group and decoder, so each starts once the last settles.
	#reading: Promise<unknown> = Promise.resolve();

	constructor(config: Consumer.Config<T>) {
		this.#priority = config.priority ?? 0;
		this.#snapshotOnly = config.snapshotOnly ?? false;
		this.#check = config.check;
		this.#track = config.track
			.subscribe({
				ranges: [
					{
						start: { live: { min: config.delay ?? Duration.ZERO, max: config.delay ?? Duration.ZERO } },
						priority: this.#priority,
					},
				],
			})
			.ordered();
		this.#decoder = new Decoder(config);
	}

	/** Update the live join window used to retain superseded snapshots. */
	setDelay(delay: Consumer.Delay): void {
		if (this.#closed) return;
		this.#track.update({
			ranges: [{ start: { live: delay }, priority: this.#priority }],
		});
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
	 * supersedes. Use {@link latest} to skip straight to the head. A group lost to a gap resyncs
	 * from the next one.
	 */
	next(): Promise<Timed<T> | undefined> {
		return this.#queue(false);
	}

	/**
	 * Get the newest state, or `undefined` once the track ends.
	 *
	 * Skips to the newest group and applies every frame already buffered in it, yielding only the
	 * last: a late joiner (or any consumer that has fallen behind) catches up to the head in one
	 * step instead of replaying every superseded state. Frames are still decoded in order (the
	 * merge patches are sequential); only the per-frame yield is skipped. Blocks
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
				// Advance to the next group with a higher sequence number (skipping late arrivals).
				const next = await this.#track.nextGroup();
				if (this.#closed) {
					next?.close();
					return undefined;
				}
				if (!next) return undefined;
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
				// A failed group is that group's gap. Resync from the next group, which begins with
				// a fresh snapshot (frame 0), so no partial state is presented; only the track's own
				// error, from the next group read, ends the consumer.
				group.close();
				this.#group = undefined;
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
	/** The live join window for a snapshot reader. */
	export type Delay = {
		/** How far behind the live edge to join. */
		min: Duration;
		/** How long superseded groups remain deliverable. */
		max: Duration;
	};

	/** Snapshot consumer options, including the source track. */
	export type Config<T> = Pick<CodecConfig<T>, "schema"> & {
		/**
		 * The track to read: a {@link Moq.Track.Consumer}, or a {@link Moq.Track.Producer} to read
		 * in-process. The consumer subscribes to it at `delay`, with default options
		 * otherwise.
		 */
		track: Pick<Moq.Track.Consumer, "subscribe">;
		/** Delivery priority of the consumer's subscription, higher first; defaults to 0. */
		priority?: number;
		/**
		 * The reader's playout delay behind the live edge: the subscription's live join, as both its
		 * `min` and its `max`; defaults to zero, which skips a snapshot the moment a newer one arrives. A
		 * reader that holds each snapshot until media reaches its timestamp sets its delay, so a
		 * superseded snapshot it may still need stays deliverable that long and `next()`
		 * yields it.
		 */
		delay?: Duration;
		/** Read each group's snapshot and nothing after it. Defaults to `false`. @internal */
		snapshotOnly?: boolean;
		/** Throws to refuse a frame before it is parsed, which rejects the read. @internal */
		check?: (frame: Uint8Array) => void;
	};
}
