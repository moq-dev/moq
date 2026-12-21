/**
 * A broadcast's track listing: the tracks it lists, reported to each reader in order.
 *
 * A track is listed while its producer holds it: created by its producer (a track of groups until
 * it is released, aborted, or removed, a datagram track until it ends), or answered by a
 * {@link Lister}, as a session lists its peer's tracks. A track served only on request is never
 * listed, and listing never requests one.
 *
 * Datagram tracks are a namespace apart from tracks of groups, so a name is listed at most once
 * per kind.
 *
 * Each {@link Tracks} reader keeps its own queue, keyed by kind and name in insertion order, so a
 * stalled reader holds at most one pending change per listed track: an add and a removal it has
 * not reached cancel, and a removal and re-add of a track it saw collapse in place. Its state is
 * bounded by the tracks it saw plus the live set, however long it stalls.
 *
 * @module
 */
import { type GetPromise, type Getter, Signal } from "@moq/signals";
import type * as datagram from "./datagram.ts";
import { StreamCode, StreamError } from "./error.ts";
import { hooks } from "./internal.ts";
import type * as track from "./track.ts";

/**
 * Which of a broadcast's two namespaces a listed track is in: a track of groups, or a datagram
 * track. A name is unique within its kind.
 *
 * @public
 */
export type Kind = "track" | "datagrams";

/**
 * A listed track's {@link Kind} and fixed properties: a track of groups with its
 * {@link track.Info}, or a datagram track with its {@link datagram.Info}.
 *
 * @public
 */
export type Listed =
	| {
			/** A track of groups. */
			type: "track";
			/** The track's fixed properties. */
			info: track.Info;
	  }
	| {
			/** A datagram track. */
			type: "datagrams";
			/** The datagram track's fixed properties. */
			info: datagram.Info;
	  };

/**
 * What a {@link Tracks} listing reports, in order.
 *
 * `added`: a track the broadcast lists, with its kind and fixed properties. `synced`: every
 * track listed once the listing was complete (at once for a local broadcast, on its moq-lite
 * upstream's SYNCED for a session's copy), and still listed, was reported. {@link Tracks.next}
 * sends it once. Internal consumers can request updates after each `incomplete`.
 * A session over moq-transport fails the listing instead, since that upstream
 * never signals a complete list. `removed`: a track an earlier `added` reported is no longer listed,
 * unfinished: its producer aborted, or the answer that listed it withdrew it; a handler may still
 * serve its name on request. `finished`: a track an earlier `added` reported is no longer listed
 * because it finished. A removal carries the `type` its `added` did.
 *
 * @public
 */
export type TracksEvent =
	| ({
			/** A track is now listed. */
			kind: "added";
			/** The track's name, unique within its kind. */
			name: string;
	  } & Listed)
	| {
			/** Every track listed once the listing was complete has been reported. */
			kind: "synced";
	  }
	| {
			/** A track is no longer listed, unfinished. */
			kind: "removed";
			/** The track's name, as its `added` reported it. */
			name: string;
			/** The track's kind, as its `added` reported it. */
			type: Kind;
	  }
	| {
			/** A track is no longer listed because it finished. */
			kind: "finished";
			/** The track's name, as its `added` reported it. */
			name: string;
			/** The track's kind, as its `added` reported it. */
			type: Kind;
	  };

/** A listing change, including loss of completeness until the next `synced`. */
export type TracksUpdate =
	| TracksEvent
	| {
			/** The listing is no longer known to be complete; a `synced` follows once it is again. */
			kind: "incomplete";
	  };

/** Options for creating a track-listing cursor. */
export type TracksOptions = {
	/** Report completeness loss and recovery. */
	resync: true;
};

/** A producer whose track the listing lists. */
type Own = { type: "track"; producer: track.Producer } | { type: "datagrams"; producer: datagram.Producer };

/**
 * Whether `own` leaves the listing as finished: it closed cleanly, or a track of groups declared
 * its end and is still open, as the Rust listing counts a producer that finished but still holds
 * its track.
 */
function finished(own: Own): boolean {
	if (own.type === "datagrams") return own.producer.closed.peek() === null;
	const released = hooks.trackReleased(own.producer).peek();
	return released === null || (released === undefined && hooks.trackFinished(own.producer));
}

/**
 * The key a listed track is held under: its kind, then its name, so the kinds never collide.
 *
 * @internal
 */
export function keyOf(name: string, type: Kind): string {
	return (type === "datagrams" ? "d" : "t") + name;
}

/** The event for the track under `key` leaving the listing. */
function removal(key: string, finished: boolean): TracksEvent {
	const kind = finished ? "finished" : "removed";
	const name = key.slice(1);
	return { kind, name, type: key[0] === "d" ? "datagrams" : "track" };
}

/** One listed track and who lists it. */
interface Entry {
	listed: Listed;
	/** The producer whose track lists it, so a stale unlist never removes a later track of the name. */
	own?: Own;
	/** Whether the lister's answer lists it. */
	answered: boolean;
}

/**
 * A change a reader has yet to read. `readd` is a removal of a track it saw, then a track of the
 * same kind and name listed again. A removal carries whether the track finished.
 */
type Pending =
	| { kind: "add"; listed: Listed }
	| { kind: "remove"; finished: boolean }
	| { kind: "readd"; finished: boolean; listed: Listed };

/**
 * An incomplete event precedes queued changes, even when recovery is already owed. The keys of the
 * changes queued at sync lead the queue, so SYNCED goes out once they were read, and
 * a change queued later never postpones it.
 */
type Sync = "waiting" | "sent" | { kind: "owed"; keys: Set<string> } | { kind: "incomplete"; keys?: Set<string> };

/** One reader's pending changes, keyed by kind and name in the order they happened. */
class Queue {
	pending = new Map<string, Pending>();
	sync: Sync = "waiting";
	/** `null` once the listing ended, or the error that ended it. */
	end?: Error | null;
	/** The reader left the listing, or a newer reader of its owner replaced it. */
	detached = false;
	changed = new Signal(0);

	wake() {
		this.changed.update((n) => n + 1);
	}

	add(key: string, listed: Listed) {
		// A track is listed once at a time, so only its removal can be pending.
		const pending = this.pending.get(key);
		if (pending?.kind === "remove") this.pending.set(key, { kind: "readd", finished: pending.finished, listed });
		else this.pending.set(key, { kind: "add", listed });
		this.wake();
	}

	remove(key: string, finished: boolean) {
		// Never read: the two cancel. Otherwise the removal replaces a pending re-add in place.
		if (this.pending.get(key)?.kind === "add") this.dequeue(key);
		else this.pending.set(key, { kind: "remove", finished });
		this.wake();
	}

	/** Drop the change queued under `key`, so SYNCED no longer waits on it. */
	dequeue(key: string) {
		this.pending.delete(key);
		if (typeof this.sync === "object") this.sync.keys?.delete(key);
	}

	/** The listing synced: SYNCED goes out once what is queued now was read. */
	synced() {
		if (this.sync === "waiting") this.sync = { kind: "owed", keys: new Set(this.pending.keys()) };
		else if (typeof this.sync === "object" && this.sync.kind === "incomplete")
			this.sync.keys ??= new Set(this.pending.keys());
		else return;
		this.wake();
	}

	/** Cancel a pending sync, or report one loss if the reader already saw it. */
	unsync() {
		if (this.sync === "sent" || (typeof this.sync === "object" && this.sync.kind === "incomplete")) {
			this.sync = { kind: "incomplete" };
			this.wake();
		} else this.sync = "waiting";
	}

	finish(end: Error | null) {
		this.end ??= end;
		this.detached = true;
		this.wake();
	}

	ready(): boolean {
		return this.end !== undefined || this.pending.size > 0 || typeof this.sync === "object";
	}

	next(): TracksUpdate | undefined {
		if (this.end) throw this.end;
		if (this.end === null) {
			// A clean end still reports each track that left before it, and how; an add the
			// reader never read is dropped.
			for (const [key, pending] of this.pending) {
				this.pending.delete(key);
				if (pending.kind !== "add") return removal(key, pending.finished);
			}
			return undefined;
		}
		if (typeof this.sync === "object") {
			if (this.sync.kind === "incomplete") {
				this.sync = this.sync.keys ? { kind: "owed", keys: this.sync.keys } : "waiting";
				return { kind: "incomplete" };
			}
			if (this.sync.keys.size === 0) {
				this.sync = "sent";
				return { kind: "synced" };
			}
		}
		const first = this.pending.entries().next();
		if (first.done) throw new Error("a ready queue has a pending change");
		const [key, pending] = first.value;
		switch (pending.kind) {
			case "add":
				this.dequeue(key);
				return { kind: "added", name: key.slice(1), ...pending.listed };
			case "remove":
				this.dequeue(key);
				return removal(key, pending.finished);
			case "readd":
				// Setting an existing key keeps its place, so the add is read next, and SYNCED
				// still waits on it if it did.
				this.pending.set(key, { kind: "add", listed: pending.listed });
				return removal(key, pending.finished);
		}
	}
}

/**
 * The listing half of a broadcast's state.
 *
 * @internal
 */
export class Listing {
	/** Every listed track, in the order it was listed. */
	#live = new Map<string, Entry>();
	/** The queue of every reader of the current answer. */
	#readers = new Set<Queue>();
	/** Each owner's reader. */
	#owners = new Map<object, Queue>();
	/** Whether a {@link Lister} exists. While one does, readers wait for its answer to sync. */
	#lister = false;
	/** Whether the lister's answer has synced. */
	#answered = false;
	#wanted = new Signal(false);
	#closed: GetPromise<null>;

	constructor(closed: GetPromise<null>) {
		this.#closed = closed;
	}

	/** Whether anyone lists the broadcast. */
	get wanted(): Getter<boolean> {
		return this.#wanted;
	}

	/** Settles once the broadcast ended. */
	get closed(): GetPromise<null> {
		return this.#closed;
	}

	#synced(): boolean {
		return !this.#lister || this.#answered;
	}

	#counted() {
		this.#wanted.set(this.#readers.size > 0);
	}

	/** Re-evaluate whether the listing has synced, telling readers when it changed. */
	#resync(was: boolean) {
		const now = this.#synced();
		if (!was && now) for (const queue of this.#readers) queue.synced();
		if (was && !now) for (const queue of this.#readers) queue.unsync();
	}

	#insert(key: string, entry: Entry) {
		this.#live.set(key, entry);
		for (const queue of this.#readers) queue.add(key, entry.listed);
	}

	/** Unlist the track under `key`, telling readers whether it `finished`. */
	#remove(key: string, finished: boolean) {
		if (!this.#live.delete(key)) return;
		for (const queue of this.#readers) queue.remove(key, finished);
	}

	/**
	 * A reader with every listed track queued, ending `owner`'s older one with CANCELLED so an
	 * owner's listings cost one queue per broadcast however many requests reach it.
	 */
	read(owner?: object): Queue {
		if (this.#closed.peek() !== undefined) {
			throw new StreamError(StreamCode.Unroutable, { message: "broadcast is closed" });
		}
		const queue = new Queue();
		for (const [key, entry] of this.#live) queue.pending.set(key, { kind: "add", listed: entry.listed });
		if (this.#synced()) queue.synced();
		this.#readers.add(queue);
		if (owner) {
			const older = this.#owners.get(owner);
			this.#owners.set(owner, queue);
			if (older) {
				this.#readers.delete(older);
				older.finish(new StreamError(StreamCode.Cancel, { message: "replaced by a newer listing" }));
			}
		}
		this.#counted();
		return queue;
	}

	/** A reader left, so it reads nothing more. A replaced or ended one already did. */
	release(queue: Queue, owner?: object) {
		queue.pending.clear();
		if (queue.detached) return;
		queue.finish(null);
		this.#readers.delete(queue);
		if (owner && this.#owners.get(owner) === queue) this.#owners.delete(owner);
		this.#counted();
	}

	/** List the track of groups `producer` created. */
	listTrack(producer: track.Producer, info: track.Info) {
		this.#listOwn(producer.name, { type: "track", producer }, { type: "track", info });
	}

	/** List the datagram track `producer` created. */
	listDatagrams(producer: datagram.Producer, info: datagram.Info) {
		this.#listOwn(producer.name, { type: "datagrams", producer }, { type: "datagrams", info });
	}

	#listOwn(name: string, own: Own, listed: Listed) {
		const key = keyOf(name, listed.type);
		const entry = this.#live.get(key);
		if (!entry) {
			this.#insert(key, { listed, own, answered: false });
		} else if (entry.own && !entry.answered) {
			// The earlier track of the name has not unlisted yet, but it left the table for this
			// one: readers see it go, as it ended, and the new one arrive.
			this.#remove(key, finished(entry.own));
			this.#insert(key, { listed, own, answered: false });
		} else {
			// Listed already by the answer, and it never stopped being listed: only the owner moves.
			entry.own = own;
		}
	}

	/**
	 * Unlist the track `producer` created, as one that `finished` or left unfinished (by default,
	 * as it ended), unless a later one took its name.
	 */
	unlistOwn(producer: track.Producer | datagram.Producer, type: Kind = "track", done?: boolean) {
		const entry = this.#live.get(keyOf(producer.name, type));
		if (!entry?.own || entry.own.producer !== producer) return;
		const own = entry.own;
		entry.own = undefined;
		if (!entry.answered) this.#remove(keyOf(producer.name, type), done ?? finished(own));
	}

	/** Lister support; see {@link Lister}. */
	attach() {
		if (this.#lister) throw new Error("the broadcast already has a lister");
		const was = this.#synced();
		this.#lister = true;
		this.#resync(was);
	}

	detachLister() {
		const was = this.#synced();
		this.#lister = false;
		this.#answered = false;
		// Synced from here on, with only the producer's tracks.
		this.#unanswer();
		this.#resync(was);
	}

	answerAdd(name: string, listed: Listed) {
		const key = keyOf(name, listed.type);
		const entry = this.#live.get(key);
		if (entry?.answered) throw new Error(`duplicate listed track: ${name}`);
		if (entry) entry.answered = true;
		// Copied, so an event forwarded as the answer lends it nothing else.
		else
			this.#insert(key, {
				listed:
					listed.type === "datagrams"
						? { type: "datagrams", info: listed.info }
						: { type: "track", info: listed.info },
				answered: true,
			});
	}

	answerRemove(name: string, finished: boolean, type: Kind = "track") {
		this.#answerRemove(keyOf(name, type), finished);
	}

	#answerRemove(key: string, finished: boolean) {
		const entry = this.#live.get(key);
		if (!entry?.answered) throw new Error(`track not listed: ${key.slice(1)}`);
		entry.answered = false;
		if (!entry.own) this.#remove(key, finished);
	}

	answerSynced(synced: boolean) {
		const was = this.#synced();
		this.#answered = synced;
		this.#resync(was);
	}

	/** Drop the answer: every track it listed, and its sync. */
	answerClear() {
		this.answerSynced(false);
		this.#unanswer();
	}

	#unanswer() {
		for (const [key, entry] of [...this.#live]) {
			if (entry.answered) this.#answerRemove(key, false);
		}
	}

	/**
	 * The broadcast ended: so does every listing of it, first unlisting each of its producer's tracks
	 * that finished. A handler's answer of the same name does not keep it live, since the producer's
	 * track is what served it.
	 */
	close() {
		for (const [key, entry] of [...this.#live]) {
			if (entry.own && finished(entry.own)) this.#remove(key, true);
		}
		this.detach(null);
	}

	/** End every reader with `end` and detach them. */
	detach(end: Error | null) {
		for (const queue of this.#readers) queue.finish(end);
		this.#readers.clear();
		this.#owners.clear();
		this.#counted();
	}
}

/**
 * List a broadcast's tracks, ending `owner`'s older listing of it with CANCELLED.
 *
 * @internal
 */
export let listTracks: (listing: Listing, owner?: object) => Tracks;
/** @internal */
export let listUpdates: (tracks: Tracks) => TracksUpdateCursor;

/**
 * The tracks a broadcast lists, from its consumer's `tracks()`.
 *
 * Reports every track listed once the listing is complete, then `synced`, then each change as it
 * happens, until the broadcast ends: a clean end comes after each track that left before it, and
 * a track still listed then ends unfinished. Listing a broadcast never requests a track: subscribe to
 * each listed one through the consumer's `track(name)`.
 *
 * @public
 */
export class Tracks {
	#listing: Listing;
	#queue: Queue;
	#owner?: object;
	#syncedOnce = false;

	private constructor(listing: Listing, owner?: object) {
		this.#listing = listing;
		this.#queue = listing.read(owner);
		this.#owner = owner;
	}

	static {
		listTracks = (listing, owner) => new Tracks(listing, owner);
		hooks.nextTracksUpdate = (tracks) => tracks.#nextUpdate();
	}

	/**
	 * The next event, or undefined once the broadcast ended or this listing closed. Throws the
	 * error that ended the listing, such as the peer refusing it.
	 */
	async next(): Promise<TracksEvent | undefined> {
		for (;;) {
			while (!this.#queue.ready()) await Signal.race(this.#queue.changed);
			const event = this.#queue.next();
			if (event?.kind === "incomplete" || (event?.kind === "synced" && this.#syncedOnce)) continue;
			if (event?.kind === "synced") this.#syncedOnce = true;
			return event;
		}
	}

	/**
	 * Like {@link next}, including loss and recovery of completeness. Use this for every read
	 * when relying on a complete inventory. Keep the listed names on `incomplete` and apply
	 * changes until the next `synced`. Only hops negotiating track resync can report upstream loss.
	 */
	async #nextUpdate(): Promise<TracksUpdate | undefined> {
		while (!this.#queue.ready()) await Signal.race(this.#queue.changed);
		const event = this.#queue.next();
		if (event?.kind === "synced") this.#syncedOnce = true;
		return event;
	}

	/** The events as they arrive; leaving the loop early closes the listing. */
	async *[Symbol.asyncIterator](): AsyncGenerator<TracksEvent, void, undefined> {
		try {
			for (;;) {
				const event = await this.next();
				if (!event) return;
				yield event;
			}
		} finally {
			this.close();
		}
	}

	/** Stop listing. Idempotent. */
	close(): void {
		this.#listing.release(this.#queue, this.#owner);
	}
}

/** A track listing cursor that reports completeness loss and recovery. */
export class TracksUpdateCursor {
	readonly #tracks: Tracks;

	private constructor(tracks: Tracks) {
		this.#tracks = tracks;
	}

	static {
		listUpdates = (tracks) => new TracksUpdateCursor(tracks);
	}

	/** Keep the listed names on `incomplete` and apply changes until the next `synced`. */
	next(): Promise<TracksUpdate | undefined> {
		return hooks.nextTracksUpdate(this.#tracks);
	}

	/** Iterate listing events until the broadcast ends. */
	async *[Symbol.asyncIterator](): AsyncGenerator<TracksUpdate, void, undefined> {
		try {
			for (;;) {
				const event = await this.next();
				if (!event) return;
				yield event;
			}
		} finally {
			this.close();
		}
	}

	/** Stop listing. */
	close(): void {
		this.#tracks.close();
	}
}

/** Make the lister attached to a broadcast's listing state. @internal */
export let makeLister: (listing: Listing) => Lister;

/**
 * Answers a broadcast's listings for a handler that knows the tracks it would serve, as a
 * session lists its peer's. A broadcast has at most one.
 *
 * While it exists, readers wait for it to {@link synced} before reporting `synced`. Answer
 * while {@link wanted}: list what the publisher behind it holds and keep it current, then
 * {@link clear} once unwanted. {@link close} withdraws what it listed; a closed lister answers
 * nothing more.
 */
export class Lister {
	readonly #listing: Listing;
	// The listing this lister answers into, until it closes.
	#answering?: Listing;

	private constructor(listing: Listing) {
		listing.attach();
		this.#listing = listing;
		this.#answering = listing;
	}

	static {
		makeLister = (listing) => new Lister(listing);
	}

	/** Whether anyone lists the broadcast. */
	get wanted(): Getter<boolean> {
		return this.#listing.wanted;
	}

	/** Settles once the broadcast ended, as every listing of it does. */
	get closed(): GetPromise<null> {
		return this.#listing.closed;
	}

	/** List a track of the kind `listed` says. Throws if this answer already lists that kind and name. */
	add(name: string, listed: Listed): void {
		this.#answering?.answerAdd(name, listed);
	}

	/**
	 * Stop listing a track of `type` that left unfinished, reported as `removed`. Throws if this
	 * answer does not list that kind and name.
	 */
	remove(name: string, type: Kind = "track"): void {
		this.#answering?.answerRemove(name, false, type);
	}

	/**
	 * Stop listing a track of `type` that finished, reported as `finished`. Throws if this answer
	 * does not list that kind and name.
	 */
	finish(name: string, type: Kind = "track"): void {
		this.#answering?.answerRemove(name, true, type);
	}

	/** The answer holds everything this hop knows now; later changes are live. */
	synced(): void {
		this.#answering?.answerSynced(true);
	}

	/** Keep the inventory while a replacement answer is pending. */
	unsync(): void {
		this.#answering?.answerSynced(false);
	}

	/** Withdraw the answer: every track it listed, and its sync. */
	clear(): void {
		this.#answering?.answerClear();
	}

	/** End every current reader as if the broadcast ended, and withdraw the answer. A later reader asks again. */
	end(): void {
		const listing = this.#answering;
		listing?.detach(null);
		listing?.answerClear();
	}

	/** Fail every current reader with `err`, and withdraw the answer. A later reader asks again. */
	abort(err: Error): void {
		const listing = this.#answering;
		listing?.detach(err);
		listing?.answerClear();
	}

	/** Stop answering: the broadcast lists only its producer's tracks from here on. Idempotent. */
	close(): void {
		this.#answering?.detachLister();
		this.#answering = undefined;
	}
}
