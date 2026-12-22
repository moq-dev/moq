/**
 * Metadata subscriptions: a track's group and frame progress without its payload, mirroring the
 * Rust `meta` module.
 *
 * A metadata subscription is a subscription of its own beside any payload subscription to the
 * same track, with its mode fixed for its life. `Broadcast.Consumer.meta` reads each frame's
 * timestamp and exact plain length, and `Broadcast.Consumer.timestamps` its timestamp alone.
 * Lite-07 carries both and lite-08 only timestamps. Where the upstream cannot supply the
 * requested metadata, the reader shares the payload copy and drops its bytes.
 *
 * A reader that wants the payload after all opens a payload subscription from the group it reached
 * and reads on from its first missing frame (`Group.Consumer.readFrameIndex` with `from`): nothing
 * changes mode in place.
 *
 * @module
 */

import type { Instant } from "@moq/clock";
import { StreamCode, StreamError } from "./error.ts";
import type * as frame from "./frame.ts";
import type { Consumer as GroupConsumer } from "./group.ts";
import { hooks } from "./internal.ts";
import { readSize } from "./payload.ts";
import type * as track from "./track.ts";

let makeConsumer: (track: track.Consumer, sized: boolean) => Consumer;
let makeSubscriber: (inner: track.Subscriber, sized: boolean) => Subscriber;
let makeOrdered: (inner: track.Ordered, sized: boolean) => Ordered;
let makeGroup: (inner: GroupConsumer, sized: boolean) => Group;

/** A metadata handle to `track`, which must resolve the copy a reader of sizes (or not) takes. @internal */
export function consumerOf(track: track.Consumer, sized: boolean): Consumer {
	return makeConsumer(track, sized);
}

/**
 * A lazy handle to a track's metadata, from `Broadcast.Consumer.meta` or
 * `Broadcast.Consumer.timestamps`. Like `Track.Consumer`, holding it requests nothing: only a
 * {@link subscribe} made from it is demand.
 *
 * @public
 */
export class Consumer {
	/** The track name. */
	readonly name: string;

	#track: track.Consumer;
	#sized: boolean;

	private constructor(track: track.Consumer, sized: boolean) {
		this.name = track.name;
		this.#track = track;
		this.#sized = sized;
	}

	static {
		makeConsumer = (track, sized) => new Consumer(track, sized);
	}

	/**
	 * Open a live metadata subscription, delivering the groups `options` covers as
	 * `Track.Consumer.subscribe` does, each frame as its header alone.
	 */
	subscribe(options?: track.Subscription): Subscriber {
		return makeSubscriber(this.#track.subscribe(options), this.#sized);
	}
}

/**
 * A live metadata subscription: a `Track.Subscriber` whose groups hold headers alone.
 *
 * @public
 */
export class Subscriber {
	#inner: track.Subscriber;
	#sized: boolean;

	private constructor(inner: track.Subscriber, sized: boolean) {
		this.#inner = inner;
		this.#sized = sized;
	}

	static {
		makeSubscriber = (inner, sized) => new Subscriber(inner, sized);
	}

	/** The track's publisher properties, once the subscription is established. */
	info(): Promise<track.Info> {
		return this.#inner.info();
	}

	/** Resolve with the track's exclusive end once it is known, as `Track.Subscriber.finished` does. */
	finished(): Promise<track.Position> {
		return this.#inner.finished();
	}

	/** Receive the next group, as `Track.Subscriber.recvGroup` does. */
	async recvGroup(): Promise<Group | undefined> {
		const group = await this.#inner.recvGroup();
		return group ? makeGroup(group, this.#sized) : undefined;
	}

	/** Replace this subscription's options; see `Track.Subscriber.update`. */
	update(options: track.Subscription): void {
		this.#inner.update(options);
	}

	/**
	 * Read this track's groups in key order instead of arrival order, as `Track.Subscriber.ordered`
	 * does, handing the subscription to the returned {@link Ordered}.
	 */
	ordered(): Ordered {
		return makeOrdered(this.#inner.ordered(), this.#sized);
	}

	/** Close the subscription (optionally with an error). Idempotent. */
	close(abort?: Error): void {
		this.#inner.close(abort);
	}
}

/** What {@link Ordered.nextItem} returns next, as `Track.Item` does. Mirrors the Rust `meta::Item`. */
export type Item =
	/** A group, with a higher key than any group or gap returned before. */
	| {
			/** A group to read. */
			kind: "group";
			/** The group, with a higher key than any group or gap returned before. */
			group: Group;
	  }
	/** Groups `[start, end)` this reader gave up on; see `Track.Item`. */
	| {
			/** Groups this reader gave up on. */
			kind: "gap";
			/** The first skipped group key. */
			start: bigint;
			/** The group key after the last skipped one. */
			end: bigint;
			/** What a read of the skipped groups would have ended with. */
			error: Error;
			/** When the latest skipped group landed here; undefined when none did or the cache evicted it. */
			landed?: Instant;
			/** Always absent, so `item?.group` reads a group or nothing. */
			group?: never;
	  };

/**
 * A metadata subscription read in key order: a `Track.Ordered` whose groups hold headers alone.
 *
 * @public
 */
export class Ordered {
	#inner: track.Ordered;
	#sized: boolean;

	private constructor(inner: track.Ordered, sized: boolean) {
		this.#inner = inner;
		this.#sized = sized;
	}

	static {
		makeOrdered = (inner, sized) => new Ordered(inner, sized);
	}

	/** The next group in key order, passing over gaps as `Track.Ordered.nextGroup` does. */
	async nextGroup(): Promise<Group | undefined> {
		const group = await this.#inner.nextGroup();
		return group && makeGroup(group, this.#sized);
	}

	/** Whether the publisher declared the entire range [start, end) skipped. */
	isSkipped(start: bigint, end: bigint): boolean {
		return this.#inner.isSkipped(start, end);
	}

	/** The next declared skip, independent of group and gap reads. */
	nextSkip(): Promise<track.Skip | undefined> {
		return this.#inner.nextSkip();
	}

	/** The next group in key order, or a gap this reader gave up on, as `Track.Ordered.nextItem` does. */
	async nextItem(): Promise<Item | undefined> {
		const item = await this.#inner.nextItem();
		if (item?.kind !== "group") return item;
		return { kind: "group", group: makeGroup(item.group, this.#sized) };
	}

	/** Close the subscription (optionally with an error). Idempotent. */
	close(abort?: Error): void {
		this.#inner.close(abort);
	}
}

/** A frame timestamp and its exact plain byte length when known. @public */
export interface Frame {
	/** The frame timestamp in the track timescale. */
	timestamp: frame.Info["timestamp"];
	/** An empty payload has size zero. An absent length means only timing is known. */
	size: number | undefined;
}

/**
 * One group of a metadata subscription, read header by header.
 *
 * @public
 */
export class Group {
	/** Where this group starts, in its track's timescale: its key on the track. */
	readonly start: bigint;

	#inner: GroupConsumer;
	#sized: boolean;
	// Starts at the copy's first frame, which a group joined mid-way places past 0.
	#index: number;

	private constructor(inner: GroupConsumer, sized: boolean) {
		this.start = inner.start;
		this.#inner = inner;
		this.#sized = sized;
		this.#index = hooks.groupIndex(inner);
	}

	static {
		makeGroup = (inner, sized) => new Group(inner, sized);
	}

	/** The index of the next frame this reader returns. */
	get index(): number {
		return this.#index;
	}

	/** The group's declared end in its track's timescale, or undefined until it finishes with one. */
	get end(): bigint | undefined {
		return this.#inner.end;
	}

	/** This reader's next frame index once the group ends, without consuming any headers. */
	async finished(): Promise<number> {
		await hooks.finishGroupRead(this.#inner);
		return this.#index;
	}

	/**
	 * The next frame's header: its timestamp and declared plain size, without its payload, or
	 * undefined once the group ends. A real empty frame reads as size 0. A group from
	 * `Broadcast.Consumer.timestamps` rejects with `NotSupported`, as its publisher may not know
	 * sizes: read it with {@link nextFrame}.
	 */
	async nextHeader(): Promise<frame.Info | undefined> {
		// Refused whatever this copy holds, so a reader never works on one peer's version alone.
		if (!this.#sized) throw new StreamError(StreamCode.NotSupported);
		const frame = await this.nextFrame();
		if (!frame) return undefined;
		if (frame.size === undefined) throw new StreamError(StreamCode.NotSupported);
		return { size: frame.size, timestamp: frame.timestamp };
	}

	/** Read the next timestamp and plain size when known, or undefined at group end. */
	async nextFrame(): Promise<Frame | undefined> {
		// A stored read carries each frame's plain size beside it, so it never inflates a frame.
		const read = await hooks.readGroupFrame(this.#inner, true, 0, true);
		if (!read) return undefined;
		this.#index = read.index + 1;
		return {
			size: read.timestampsOnly ? undefined : (read.inflated ?? readSize(read)),
			timestamp: read.frame.timestamp,
		};
	}

	/** Release this reader, like dropping a Rust consumer. Idempotent. */
	close(): void {
		this.#inner.close();
	}
}
