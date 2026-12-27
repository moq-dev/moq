import { Duration, Elapsed, timeout } from "@moq/clock";

const TRACK_ALIAS_TIMEOUT = Duration.millis(1000);

/**
 * How many cancelled aliases to remember. Objects keep arriving for about a round trip
 * after we cancel, so a handful covers the window, while the cap keeps a long session with
 * heavy subscription churn from accumulating tombstones for its whole lifetime.
 *
 * The bound is a count rather than a deadline, so eviction stays synchronous with
 * retirement instead of needing a timer. The trade is that a session cancelling more than
 * this many distinct aliases inside one round trip evicts a tombstone whose objects are
 * still arriving; those fall back to the unknown-alias wait, which is the old behavior
 * rather than a new failure.
 */
const RETIRED_ALIAS_CAPACITY = 64;

type Waiter<T> = Pick<PromiseWithResolvers<T>, "resolve" | "reject">;

/**
 * The full track name an alias is bound to.
 *
 * Kept as two components rather than one joined string: a track name may contain the same
 * separator a broadcast path uses, so `a` + `b/c` and `a/b` + `c` would otherwise compare
 * equal and turn a genuine collision into apparent sharing.
 * @internal
 */
export type TrackIdentity = { broadcast: string; name: string };

function sameTrack(a: TrackIdentity, b: TrackIdentity): boolean {
	return a.broadcast === b.broadcast && a.name === b.name;
}

/**
 * Thrown when a group arrives for a subscription we already cancelled.
 *
 * The publisher only stops once our cancellation reaches it, so objects keep arriving for
 * at least a round trip afterwards. Draft-22 section 3.1.3 asks us to keep enough state to
 * discard them quickly "rather than treating them as belonging to an unknown Track Alias".
 *
 * This makes the window quiet, not safe. Once a publisher reassigns the alias the tombstone
 * is reclaimed, and nothing on a group stream distinguishes the old subscription's objects
 * from the new one's. Cancelling promptly is what bounds the exposure to a round trip.
 * @internal
 */
export class RetiredTrackAlias extends Error {
	constructor(alias: bigint) {
		super(`track alias retired: ${alias}`);
		this.name = "RetiredTrackAlias";
	}
}

/**
 * Thrown when a publisher gives one alias to two subscriptions of the same track.
 *
 * Draft-22 section 3.1.3 permits this and expects the subscriber to demux by re-applying
 * each subscription's filter. Ours are all LargestObject, so they are indistinguishable and
 * we cannot, which costs the one subscription. It is not a protocol error, so it must not
 * take the session down with it.
 * @internal
 */
export class SharedTrackAlias extends Error {
	constructor(alias: bigint) {
		super(`track alias shared by another subscription: ${alias}`);
		this.name = "SharedTrackAlias";
	}
}

/**
 * Thrown when a publisher points one alias at two different tracks at once, which
 * draft-22 section 3.1.3 makes fatal to the session.
 * @internal
 */
export class DuplicateTrackAlias extends Error {
	constructor(alias: bigint) {
		super(`duplicate track alias: ${alias}`);
		this.name = "DuplicateTrackAlias";
	}
}

/** Resolves publisher-chosen track aliases after control/data stream reordering. @internal */
export class TrackAliases<T> {
	#active = new Map<bigint, { value: T; track: TrackIdentity }>();
	#pending = new Map<bigint, Set<Waiter<T>>>();
	#closed?: Error;

	/** No new aliases can arrive. Keep existing bindings for buffered groups. */
	close(err: Error): void {
		if (this.#closed) return;
		this.#closed = err;
		for (const waiters of this.#pending.values()) {
			for (const waiter of waiters) waiter.reject(err);
		}
		this.#pending.clear();
	}

	/**
	 * Aliases whose subscription we cancelled, with the track each served, in retirement order
	 * (a Map iterates by insertion) so the oldest is forgotten first.
	 */
	#retired = new Map<bigint, TrackIdentity>();

	/**
	 * Waits briefly for an alias to be established by SUBSCRIBE_OK or PUBLISH.
	 *
	 * Throws {@link RetiredTrackAlias} at once for an alias we cancelled, rather than
	 * waiting out the timeout for a binding that is never coming.
	 */
	async get(alias: bigint): Promise<T> {
		const bound = this.#active.get(alias);
		if (bound !== undefined) return bound.value;
		if (this.#closed) throw this.#closed;
		if (this.#retired.has(alias)) throw new RetiredTrackAlias(alias);

		const { promise, resolve, reject } = Promise.withResolvers<T>();
		const waiter = { resolve, reject };
		let resolvers = this.#pending.get(alias);
		if (!resolvers) {
			resolvers = new Set();
			this.#pending.set(alias, resolvers);
		}
		resolvers.add(waiter);

		try {
			return await timeout(TRACK_ALIAS_TIMEOUT, promise);
		} catch (err) {
			if (err instanceof Elapsed) throw new Error(`unknown track alias: ${alias}`);
			throw err;
		} finally {
			resolvers.delete(waiter);
			if (this.#pending.get(alias) === resolvers && resolvers.size === 0) this.#pending.delete(alias);
		}
	}

	/** The alias's binding right now, without waiting for one. */
	peek(alias: bigint): T | undefined {
		return this.#active.get(alias)?.value;
	}

	/**
	 * Establishes an alias and releases any data streams waiting for it.
	 *
	 * `track` is the full track name the alias was bound to, which is what decides whether a
	 * repeat is the legal sharing of an alias across subscriptions to one track
	 * ({@link SharedTrackAlias}) or the collision that must fail the session
	 * ({@link DuplicateTrackAlias}).
	 */
	set(alias: bigint, value: T, track: TrackIdentity) {
		const active = this.#active.get(alias);
		if (active !== undefined) {
			if (active.value === value) return;
			throw sameTrack(active.track, track) ? new SharedTrackAlias(alias) : new DuplicateTrackAlias(alias);
		}

		// Our subscription is gone, so the publisher is free to point the alias somewhere
		// new. Reclaiming it also drops the tombstone early.
		this.#retired.delete(alias);

		this.#active.set(alias, { value, track });
		const resolvers = this.#pending.get(alias);
		this.#pending.delete(alias);
		for (const waiter of resolvers ?? []) waiter.resolve(value);
	}

	/**
	 * Retires an alias whose subscription was cancelled, so groups still in flight for it
	 * are discarded promptly instead of reported as unknown.
	 *
	 * Only retires an alias that still belongs to the supplied value: a later subscription
	 * may already have reclaimed it, and that binding outranks a departing owner.
	 *
	 * Returns whether this caller still owned the binding, so metadata keyed by the alias is
	 * only torn down by the owner and never out from under whoever reclaimed it.
	 */
	retire(alias: bigint, value: T): boolean {
		const active = this.#active.get(alias);
		if (active?.value !== value) return false;
		this.#active.delete(alias);
		this.#tombstone(alias, active.track);
		return true;
	}

	/**
	 * Retires an alias whose SUBSCRIBE_OK we refused before binding it, so groups that overtook
	 * the answer are discarded, now and later, rather than left waiting for a binding that never
	 * comes, or handed to whichever track the publisher reuses the alias for next.
	 *
	 * A live binding outranks the refusal: the publisher may share the alias with a subscription
	 * we kept.
	 */
	refuse(alias: bigint, track: TrackIdentity) {
		if (this.#active.has(alias)) return;
		this.#tombstone(alias, track);
		const waiters = this.#pending.get(alias);
		this.#pending.delete(alias);
		for (const waiter of waiters ?? []) waiter.reject(new RetiredTrackAlias(alias));
	}

	#tombstone(alias: bigint, track: TrackIdentity) {
		this.#retired.delete(alias);
		this.#retired.set(alias, track);
		for (const oldest of this.#retired.keys()) {
			if (this.#retired.size <= RETIRED_ALIAS_CAPACITY) break;
			this.#retired.delete(oldest);
		}
	}

	/**
	 * Forgets the tombstones of a track we are subscribing to again.
	 *
	 * The publisher may answer the new SUBSCRIBE with the alias it used before (draft-22
	 * section 3.1.3), and the first group can overtake that SUBSCRIBE_OK. Without its tombstone
	 * the alias reads as unknown, so that group waits on the binding instead of being dropped as
	 * a straggler. Other tracks' tombstones stay, so their stragglers are still dropped at once.
	 */
	resubscribe(track: TrackIdentity) {
		for (const [alias, retired] of this.#retired) {
			if (sameTrack(retired, track)) this.#retired.delete(alias);
		}
	}
}
