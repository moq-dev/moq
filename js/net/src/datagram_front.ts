/**
 * A front's datagram tracks, whose consumers follow the route serving the front. Mirrors
 * `model::datagram::front` in `rs/moq-net`.
 *
 * Each consumer reads one of the serving source's own track, which already gives every reader of a
 * name one buffer and one upstream subscription. A front only moves its consumers: a new source
 * first detaches every one of them from the old, ending its subscription even if none is reading,
 * and only then joins them to the new. A read therefore costs what it does without a front, and
 * touches nothing the front's consumers share.
 *
 * @module
 */
import { type GetPromise, type Getter, Signal } from "@moq/signals";
import type * as datagram from "./datagram.ts";
import { Retry, retry, StreamCode, StreamError } from "./error.ts";
import { type DatagramEntry, type DatagramRoute, hooks } from "./internal.ts";
import { closing, Incompatible, streamFailed, unroutable } from "./route_error.ts";
import type { Broadcast as BroadcastWire } from "./wire.ts";

/** What a front serves from, and how far its word on a track goes. */
export interface Source {
	readonly wire: BroadcastWire;
	/** Published on this origin: its word on a track is the verdict. */
	readonly local: boolean;
	/** Of a carried identity, so asking again gets the same track. */
	readonly carried: boolean;
	/** The table's handle on its broadcast. */
	readonly from: { readonly closed: GetPromise<null> };
	/** Whether it is a claim whose identity lost the path. */
	claimLost(): boolean;
	retain(): void;
	release(): void;
}

/** Every `datagram.Info` field, so one added later fails to compile until it is listed here. */
const INFO_FIELDS = Object.keys({
	timescale: true,
	priority: true,
} satisfies Record<keyof datagram.Info, true>) as (keyof datagram.Info)[];

/** What the end of a source's track means for its reader: over as `end`, or not yet. */
type Verdict = { end: Error | null } | "lose" | "retry";

/**
 * Judge `source`'s track ending as `end`: over, or `lose` it until another source or news of this
 * one, or `retry` this one since only the stream failed. `delivered` marks a track some source
 * accepted. `retried` is the failure this source was asked again after, which stands when it no
 * longer has the track. A source on its way out gives no verdict on the track.
 */
function judge(source: Source, end: Error | null, delivered: boolean, retried?: Error): Verdict {
	const leaving = source.from.closed.peek() !== undefined;
	if (end === null) return leaving ? "lose" : { end };
	const absent = end instanceof StreamError && end.code === StreamCode.NotFound;
	if (leaving && (retry(end) !== Retry.Never || absent)) return "lose";
	if (unroutable(end)) return !source.local && (delivered || !source.claimLost()) ? "lose" : { end };
	if (closing(end)) return "lose";
	if (retried) return { end: absent ? retried : end };
	return streamFailed(end) && source.carried && !source.local ? "retry" : { end };
}

/** What the front keeps of one name while it is read. */
interface Entry {
	/** What the first accepted source said of the track, which every later one must match. */
	info?: datagram.Info;
	readonly followers: Set<Follower>;
}

/** The datagram tracks read through one front. */
export class DatagramFront {
	/** `undefined` between routes, and once concluded. */
	#source?: Source;
	/** No source will replace the last one: consumers follow it to its end. */
	#concluded = false;
	/** Bumped as the table moves while the serving route still wins. */
	#moves = 0;
	/** Only names being read, so naming endless tracks grows nothing. */
	#tracks = new Map<string, Entry>();

	/**
	 * Serve every consumer from `source`, or park them while there is none. Every consumer leaves
	 * the source before it first, so no two feed them at once.
	 */
	serve(source?: Source): void {
		if (this.#concluded) return;
		const followers = this.#followers();
		for (const follower of followers) follower.detach();
		this.#source = source;
		if (!source) return;
		// Observers last: one joins only a track the source already has.
		followers.sort((a, b) => Number(a.priority === undefined) - Number(b.priority === undefined));
		for (const follower of followers) {
			follower.retried = undefined;
			this.ask(follower);
			if (!follower.upstream) follower.wake();
		}
	}

	/** The serving route still wins as the table moved: the news a consumer it lost waits for. */
	moved(): void {
		this.#moves++;
		const source = this.#source;
		if (!source) return;
		for (const follower of this.#followers()) {
			if (follower.lost === undefined) continue;
			// Nothing else of the identity answers for a track its claim refused.
			if (source.claimLost() && !follower.info) this.end(follower, follower.lost);
			else if (source.from.closed.peek() === undefined) {
				this.ask(follower);
				if (!follower.upstream) follower.wake();
			}
		}
	}

	/**
	 * No source will serve again: consumers follow the one they read to its end, and those with
	 * none end with why they lost it, or as unroutable.
	 */
	conclude(): void {
		if (this.#concluded) return;
		this.#concluded = true;
		this.#source = undefined;
		for (const follower of this.#followers()) {
			if (follower.upstream) continue;
			this.end(follower, follower.lost === undefined ? gone() : follower.lost);
		}
	}

	/** Read `name` from the serving source or the next one. */
	join(name: string): datagram.Consumer {
		if (this.#concluded) throw gone();
		const follower = this.register(name, 0);
		this.ask(follower);
		return hooks.routedDatagrams(name, follower);
	}

	/** Observe `name` without adding demand, if the serving source has it or it is already read. */
	observe(name: string, follow = false): datagram.Consumer | undefined {
		if (this.#concluded) return undefined;
		const follower = this.register(name, undefined);
		const shared = follow || (this.#tracks.get(name)?.followers.size ?? 0) > 1;
		this.ask(follower, shared);
		if (follower.ended === undefined && (shared || follower.upstream)) return hooks.routedDatagrams(name, follower);
		this.remove(follower);
		return undefined;
	}

	/** Bumped as the serving source gains a track. */
	get added(): Getter<number> | undefined {
		return this.#source?.wire.datagramsAdded;
	}

	register(name: string, priority: number | undefined): Follower {
		let entry = this.#tracks.get(name);
		if (!entry) {
			entry = { followers: new Set() };
			this.#tracks.set(name, entry);
		}
		const follower = new Follower(this, name, priority, entry.info);
		entry.followers.add(follower);
		return follower;
	}

	/** Join the serving source's track, if one serves, leaving whatever `follower` read before. */
	ask(follower: Follower, follow = true): void {
		const source = this.#source;
		if (!source || follower.ended !== undefined) return;
		follower.detach();
		follower.lost = undefined;
		follower.asked = this.#moves;
		const { name, priority } = follower;
		let consumer: datagram.Consumer | undefined;
		try {
			consumer = priority === undefined ? source.wire.liveDatagrams(name, follow) : source.wire.datagrams(name);
		} catch (err) {
			this.#settle(follower, source, err instanceof Error ? err : new Error(String(err)));
			return;
		}
		// The source has no track for an observer, whose read now waits for this source's.
		if (!consumer) return;
		if (priority !== undefined) consumer.setPriority(priority);
		follower.attach({ source, consumer, verified: false });
		// A source that already answered is checked now, whoever reads the consumer.
		const answer = hooks.peekDatagrams(consumer);
		if (answer !== undefined) this.answered(follower, answer);
	}

	/** The source `follower` reads said what the track is, or refused it. */
	answered(follower: Follower, answer: datagram.Info | Error | null): void {
		const { upstream, name } = follower;
		if (!upstream || upstream.verified) return;
		if (answer === null || answer instanceof Error) {
			this.#settle(follower, upstream.source, answer);
			return;
		}
		const entry = this.#tracks.get(name);
		if (!entry) return;
		const recorded = entry.info ?? answer;
		if (INFO_FIELDS.every((field) => recorded[field] === answer[field])) {
			entry.info = recorded;
			follower.info ??= recorded;
			upstream.verified = true;
			return;
		}
		// A source of the same identity claims the same track, so any difference is refused rather
		// than reinterpreted.
		for (const other of [...entry.followers]) this.end(other, new Incompatible(name));
	}

	/** The track `follower` reads ended as `end`: end it too, or wait or ask again. */
	settle(follower: Follower, end: Error | null): void {
		if (follower.upstream) this.#settle(follower, follower.upstream.source, end);
	}

	#settle(follower: Follower, source: Source, end: Error | null): void {
		const verdict = this.#concluded ? { end } : judge(source, end, follower.info !== undefined, follower.retried);
		if (typeof verdict === "object") {
			this.end(follower, verdict.end);
			return;
		}
		follower.detach();
		if (verdict === "lose") {
			follower.lost = end;
			// News that came before the loss will not come again.
			if (follower.asked === this.#moves || source.from.closed.peek() !== undefined) return;
		} else {
			follower.retried = end ?? undefined;
		}
		this.ask(follower);
	}

	end(follower: Follower, end: Error | null): void {
		this.remove(follower);
		follower.finish(end);
	}

	remove(follower: Follower): void {
		const entry = this.#tracks.get(follower.name);
		if (!entry?.followers.delete(follower)) return;
		if (entry.followers.size === 0) this.#tracks.delete(follower.name);
	}

	#followers(): Follower[] {
		return [...this.#tracks.values()].flatMap((entry) => [...entry.followers]);
	}
}

function gone(): StreamError {
	return new StreamError(StreamCode.Unroutable, { message: "broadcast is closed" });
}

/** One source's track as a consumer reads it, holding the source meanwhile. */
interface Upstream {
	readonly source: Source;
	readonly consumer: datagram.Consumer;
	/** Whether its info matched. */
	verified: boolean;
}

/** One consumer, as the front moves it between sources. */
class Follower implements DatagramRoute {
	readonly name: string;
	/** `undefined` for an observer, which adds no demand. */
	priority: number | undefined;
	info: datagram.Info | undefined;
	/** `undefined` with no source: none serves, it lost the track, or it has none for an observer. */
	upstream?: Upstream;
	/** How the last source stopped serving it, while it waits for news of another. */
	lost?: Error | null;
	ended?: Error | null;
	/** The table's moves when it last asked. */
	asked = 0;
	/** The failed stream it already asked this source again after. */
	retried?: Error;
	#front: DatagramFront;
	/** Bumped as `upstream` or `ended` changes, waking a read with nothing to read. */
	#changed = new Signal(0);

	constructor(front: DatagramFront, name: string, priority: number | undefined, info: datagram.Info | undefined) {
		this.#front = front;
		this.name = name;
		this.priority = priority;
		this.info = info;
	}

	attach(upstream: Upstream): void {
		upstream.source.retain();
		this.upstream = upstream;
		this.wake();
	}

	wake(): void {
		this.#changed.update((n) => n + 1);
	}

	detach(): void {
		const upstream = this.upstream;
		if (!upstream) return;
		this.upstream = undefined;
		// Wakes a read of it, which then looks again.
		upstream.consumer.close();
		upstream.source.release();
	}

	finish(end: Error | null): void {
		this.detach();
		this.ended = end;
		this.wake();
	}

	peek(): datagram.Info | Error | null | undefined {
		return this.info ?? this.ended;
	}

	async answer(closed: GetPromise<Error | null>): Promise<void> {
		const upstream = this.upstream;
		if (!upstream) return this.#wait(closed);
		let answer: datagram.Info | Error;
		try {
			answer = await upstream.consumer.info();
		} catch (err) {
			answer = err instanceof Error ? err : new Error(String(err));
		}
		if (this.upstream === upstream) this.#front.answered(this, answer);
	}

	async next(closed: GetPromise<Error | null>): Promise<DatagramEntry | undefined> {
		for (;;) {
			const local = closed.peek();
			if (local) throw local;
			if (local === null) return;
			if (this.ended) throw this.ended;
			if (this.ended === null) return;
			const upstream = this.upstream;
			if (!upstream?.verified) {
				await this.answer(closed);
				continue;
			}
			let end: Error | null = null;
			try {
				const entry = await hooks.recvDatagramWire(upstream.consumer);
				if (entry && this.upstream === upstream) return entry;
			} catch (err) {
				end = err instanceof Error ? err : new Error(String(err));
			}
			// Otherwise a switch closed it.
			if (this.upstream === upstream) this.#front.settle(this, end);
		}
	}

	// With no source to read, wait for one or the end.
	async #wait(closed: GetPromise<Error | null>): Promise<void> {
		// A source carrying both kinds on one subscription makes an observer's track as the
		// stream track is read.
		const added = this.priority === undefined && this.lost === undefined ? this.#front.added : undefined;
		if (!added) {
			await Signal.race(this.#changed, closed);
			return;
		}
		// A track may already have appeared before this read. Check before waiting,
		// without waking this wait on another miss.
		this.#front.ask(this);
		if (!this.upstream && this.ended === undefined) await Signal.race(this.#changed, closed, added);
	}

	setPriority(value: number): void {
		this.priority = value;
		if (this.upstream) this.upstream.consumer.setPriority(value);
		// An observer whose source has no track: ask for it now that it adds demand.
		else if (this.lost === undefined) this.#front.ask(this);
	}

	copy(passive: boolean): Follower {
		const copy = this.#front.register(this.name, passive ? undefined : this.priority);
		copy.info = this.info;
		copy.lost = this.lost;
		copy.asked = this.asked;
		copy.retried = this.retried;
		if (this.ended !== undefined) {
			this.#front.end(copy, this.ended);
		} else if (this.upstream) {
			const { source, consumer, verified } = this.upstream;
			const copied = passive ? hooks.observeDatagramConsumer(consumer) : consumer.clone();
			copy.attach({ source, consumer: copied, verified });
		} else if (this.lost === undefined) {
			this.#front.ask(copy);
		}
		return copy;
	}

	same(other: DatagramRoute): boolean {
		if (!(other instanceof Follower) || this.#front !== other.#front || this.name !== other.name) return false;
		if (this.ended !== undefined || other.ended !== undefined) return false;
		if (!this.upstream || !other.upstream) return this.upstream === other.upstream;
		return hooks.datagramSameTrack(this.upstream.consumer, other.upstream.consumer);
	}

	close(): void {
		this.#front.remove(this);
		// Nobody is left to read it, so nothing asks for it again.
		this.ended ??= null;
		this.detach();
	}
}
