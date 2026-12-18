import type { Duration } from "@moq/clock";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { PRIORITY } from "../catalog/priority.ts";
import { EscapingBroadcast } from "../catalog/root.ts";
import { MAX_AGE } from "../container/track.ts";
import { type Compose, decode, encode, TRACK, Untimed } from "./schema.ts";

/**
 * Track properties for creating the {@link TRACK}: timed in microseconds, the unit of every
 * composition time, fresh for the media's `MAX_AGE` so a viewer playing behind the live edge still
 * receives each update it holds until its timestamp, at catalog priority, and compressed. Mirrors
 * the Rust `Compose::default_track_info`.
 */
export function trackInfo(): Moq.Track.InfoInit {
	return {
		timescale: Moq.Time.Timescale.MICRO,
		maxAge: MAX_AGE,
		priority: PRIORITY.catalog,
		compression: "deflate",
	};
}

/** Refuse a state whose source `broadcast` walks above the root from `base`. */
export function checkResolvable(compose: Compose, base: Moq.Path.Valid): Compose {
	for (const { broadcast } of Object.values(compose.sources)) {
		if (Moq.Path.tryResolve(base, broadcast) === undefined) throw new EscapingBroadcast(broadcast);
	}
	return compose;
}

/** Options for {@link Consumer}. */
export type ConsumerConfig = {
	/** The viewer's playout delay behind the live edge, as the Rust `Consumer::new` requires. */
	delay: Duration;
};

/**
 * Reads a broadcast's {@link TRACK}: each state with the time it takes effect, subscribing at
 * catalog priority. The TypeScript twin of the Rust `hang::compose::Consumer`.
 *
 * A state applies once the composition clock reaches `at`; one read late applies at once. Reads
 * every state in order that the viewer may still need: one stays deliverable until it falls `delay`
 * behind the live edge. {@link close} ends the subscription, settling a pending read.
 */
export class Consumer {
	#inner: Json.Snapshot.Consumer<unknown>;
	#base: Moq.Path.Valid;
	// Whether the track's info proved it timed, which is checked before any frame is read.
	#timed = false;

	constructor(broadcast: Moq.Broadcast.Consumer, config: ConsumerConfig) {
		this.#base = broadcast.path;
		this.#inner = new Json.Snapshot.Consumer<unknown>({
			track: broadcast.track(TRACK),
			priority: PRIORITY.catalog,
			delay: config.delay,
		});
	}

	/**
	 * The next state, or `undefined` once the track ends or the consumer closes.
	 *
	 * Rejects with {@link Untimed} on a track without a timescale, before reading any frame,
	 * `UnsupportedVersion` for another version, and `EscapingBroadcast` if a source's `broadcast`
	 * walks above the broadcast's `path`.
	 */
	async next(): Promise<Moq.Timed<Compose> | undefined> {
		if (!this.#timed) {
			const info = await this.#inner.info();
			if (!info) return undefined;
			if (info.timescale == null) throw new Untimed();
			this.#timed = true;
		}
		const next = await this.#inner.next();
		if (!next) return undefined;
		return { value: checkResolvable(decode(next.value), this.#base), at: next.at };
	}

	/** End the subscription; a pending or later read returns `undefined`. Idempotent. */
	close(): void {
		this.#inner.close();
	}

	/** Each state in order, as {@link next} returns them, ending once the track ends or the consumer closes. */
	async *[Symbol.asyncIterator](): AsyncIterator<Moq.Timed<Compose>> {
		for (let next = await this.next(); next; next = await this.next()) yield next;
	}
}

/** Writes composition states to a {@link TRACK}: a snapshot opening each group, then merge patches. */
export class Producer {
	#inner: Json.Snapshot.Producer<unknown>;

	/** Publish to `track`, created with {@link trackInfo} or another timed info; throws {@link Untimed} otherwise. */
	constructor(track: Moq.Track.Producer) {
		if (track.timescale == null) throw new Untimed();
		this.#inner = new Json.Snapshot.Producer<unknown>({ track });
	}

	/**
	 * Publish `compose` taking effect at `at` on the composition clock; an unchanged state writes
	 * nothing. Throws, writing nothing, for a state readers would refuse.
	 */
	update(compose: Compose, at: Moq.Time.Timestamp): void {
		this.#inner.update(encode(compose), at);
	}

	/** End the track cleanly, keeping the last state for a late viewer. Idempotent. */
	finish(): void {
		this.#inner.finish();
	}

	/** End the track unfinished, as when publishing fails. Idempotent. */
	close(): void {
		this.#inner.close();
	}
}
