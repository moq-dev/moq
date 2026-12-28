import type * as Moq from "@moq/net";

/**
 * How many times in a row a reader joins the track again without reading a new frame, so a group
 * that is always reset is given up until the next one. Through an origin, which itself asks twice
 * more, that survives 26 resets; a publisher short of stream credit was seen to reset one nine
 * times within an update or two.
 */
const MAX_REJOINS = 8;

/** Where a reader opens its own subscriptions: a `Track.Consumer`, or an in-process `Track.Producer`. */
export type Source = Pick<Moq.Track.Consumer, "subscribe">;

/** Resolve the info of a reader's own subscription, or `undefined` once the reader closed it first. */
export async function readInfo(
	track: Pick<Moq.Track.Subscriber, "info">,
	closed: () => boolean,
): Promise<Moq.Track.Info | undefined> {
	if (closed()) return undefined;
	try {
		const info = await track.info();
		return closed() ? undefined : info;
	} catch (err) {
		// Closing settles a pending read cleanly; any other failure is the subscription's own.
		if (closed()) return undefined;
		throw err;
	}
}

/**
 * A track read in key order, joined again when its newest group is lost: its publisher may not open
 * another for a long time. Mirrors the Rust crate's `track::Rejoining`.
 */
export class Rejoining {
	#source: Source;
	// What the reader last asked for, which every later join asks again.
	#subscription?: Moq.Track.Subscription;
	#subscriber: Moq.Track.Subscriber;
	#track: Moq.Track.Ordered;
	// The lowest group still worth reading, since a track joined again repeats older ones.
	#floor?: bigint;
	// The newest group lost, how many times the track was joined again since the last new frame, and
	// whether no group past it was taken, nor the track joined again, since it was last lost.
	#lost?: { group: bigint; rejoins: number; waiting: boolean };
	// The group the track was joined again for, below which it asks for no history.
	#resumed?: bigint;
	#closed = false;

	constructor(source: Source, subscription?: Moq.Track.Subscription) {
		this.#source = source;
		this.#subscription = subscription;
		this.#subscriber = source.subscribe(subscription);
		this.#track = this.#subscriber.ordered();
	}

	/** The ranges being read, which a source holding one subscription picks itself. */
	get ranges(): Moq.Track.Range[] {
		return this.#track.subscription.peek()?.ranges ?? [];
	}

	info(): Promise<Moq.Track.Info | undefined> {
		return readInfo(this.#track, () => this.#closed);
	}

	/** Retune the open subscription and every later join. */
	update(subscription: Moq.Track.Subscription): void {
		if (this.#closed) return;
		// History below the group last joined for was read before that join, so it isn't asked for
		// again. With nothing else left to ask, the read ends as the ranges do.
		const asked = this.#resumed === undefined ? undefined : resume(subscription, this.#resumed);
		this.#track.update(asked ?? subscription);
		this.#subscription = subscription;
	}

	/** End the subscription, settling a read of it. Idempotent. */
	close(): void {
		this.#closed = true;
		this.#track.close();
	}

	/** Read nothing below `group` from here on. */
	advance(group: bigint): void {
		if (this.#floor === undefined || group > this.#floor) this.#floor = group;
	}

	/** A frame not read before was, so the track may be joined again as often as at first. */
	progress(): void {
		if (this.#lost) this.#lost.rejoins = 0;
	}

	/** Note that `group` was lost, or every group up to it. */
	lose(group: bigint): void {
		if (this.#floor !== undefined && group < this.#floor) return;
		if (this.#lost && group <= this.#lost.group) this.#lost.waiting = true;
		else this.#lost = { group, rejoins: 0, waiting: true };
	}

	/** The next group already here, noting each one the track gave up on. */
	tryNextGroup(): Moq.Group.Consumer | undefined {
		for (;;) {
			const item = this.#track.tryNextItem();
			if (!item) return undefined;
			const group = this.#take(item);
			if (group) return group;
		}
	}

	/**
	 * The next group, joining the track again when the newest was lost and nothing newer is here, or
	 * `undefined` once the track ends or the reader closes it.
	 */
	async nextGroup(): Promise<Moq.Group.Consumer | undefined> {
		for (;;) {
			const here = this.tryNextGroup();
			if (here) return here;
			this.#rejoin();
			const item = await this.#track.nextItem();
			if (this.#closed) {
				item?.group?.close();
				return undefined;
			}
			if (!item) return undefined;
			const group = this.#take(item);
			if (group) return group;
		}
	}

	// The group `item` holds, or `undefined` for a gap, which is lost, or one already read.
	#take(item: Moq.Track.Item): Moq.Group.Consumer | undefined {
		if (item.kind === "gap") {
			this.lose(item.end - 1n);
			return undefined;
		}
		if (this.#floor !== undefined && item.group.start < this.#floor) {
			item.group.close();
			return undefined;
		}
		if (this.#lost) this.#lost.waiting = false;
		return item.group;
	}

	// Join the track again for the newest group lost, unless none is or it was given up. A track that
	// ended is not joined again.
	#rejoin(): void {
		const lost = this.#lost;
		if (!lost?.waiting || this.#track.closed.peek() !== undefined) return;
		lost.waiting = false;
		if (lost.rejoins === MAX_REJOINS) return;
		const subscription = this.#subscription && resume(this.#subscription, lost.group);
		if (this.#subscription && !subscription) return;
		lost.rejoins += 1;
		let subscriber: Moq.Track.Subscriber;
		try {
			subscriber = this.#source.subscribe(subscription);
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
		this.#resumed = lost.group;
	}
}

/**
 * `subscription` asking for no history below `group`, or `undefined` when it wants nothing from there
 * on. A live join is placed by its own max.
 */
function resume(subscription: Moq.Track.Subscription, group: bigint): Moq.Track.Subscription | undefined {
	if (!subscription.ranges) return subscription;
	const ranges = subscription.ranges
		.filter(({ end }) => end === undefined || group <= end)
		.map((range) => {
			const { start } = range;
			const older = start === undefined || (typeof start === "bigint" && start < group);
			return older ? { ...range, start: group } : range;
		});
	return ranges.length > 0 ? { ...subscription, ranges } : undefined;
}
