/**
 * Rate estimation split among the tracks sharing one connection.
 *
 * One estimate covers a whole connection, so senders sharing it divide it with
 * an {@link Allocator} rather than each targeting the whole thing. How a sender
 * then follows its share is policy and lives with the sender.
 *
 * The receive direction mirrors it: {@link Viewers} divides the receive estimate
 * among the broadcasts watched over one connection, and their ceilings summed are
 * the PROBE target the connection asks its peer to probe up to.
 *
 * @module
 */
import { Derived, Effect, type Getter, Signal } from "@moq/signals";
import type { Newest } from "./egress.ts";
import { hooks } from "./internal.ts";
import type { Demand } from "./track.ts";

/**
 * One demanded track's claim, snapshotted for {@link allocate}.
 *
 * `id` is the allocator's, not the track's key: two reservations of the
 * same track are still two claims.
 */
export interface Want {
	/** Allocator-assigned identity of this claim. */
	id: number;
	/** Publisher priority; higher is served first. */
	priority: number;
	/** Ceiling in bits per second, not a measurement of current output. */
	max: number;
}

/** A want in the order it is served, with what was left of the estimate before it. */
interface Served {
	id: number;
	priority: number;
	max: number;
	budget: number;
}

/**
 * One division of `estimate` among the demanded `wants`, computed once and read by every
 * reservation instead of each re-dividing the whole table.
 *
 * Strict priority: a tier is filled to its reservations before the next one
 * sees a bit. Within a tier the split is max-min fair, so a share asking for
 * less than an even split takes all of it and leaves the rest to the others.
 *
 * Surplus above the total reserved is left unclaimed rather than spread around.
 * A reservation is what a sender can use, so handing it more is not a reason to
 * send more than it was configured for.
 *
 * Rates are bits per second.
 */
export class Plan {
	/**
	 * The wants in the order they are served: higher priority first, then ascending by
	 * reservation, then by registration.
	 */
	readonly #order: Served[];
	readonly #grants = new Map<number, number>();
	/** What is left once every want is served. */
	readonly #leftover: number;

	constructor(estimate: number, wants: readonly Want[]) {
		// Read each want once. Registration order breaks ties, as in the Rust allocator.
		const order = wants.map((want) => ({ id: want.id, priority: want.priority, max: want.max, budget: 0 }));
		order.sort((a, b) => b.priority - a.priority || a.max - b.max || a.id - b.id);

		// Integer bits per second: the same truncation the Rust allocator uses.
		let budget = estimate;
		for (let start = 0; start < order.length; ) {
			let end = start;
			while (end < order.length && order[end].priority === order[start].priority) end++;
			// Ascending by reservation: each share takes an even cut of what's left, or
			// all it asked for if that's less, which frees the difference for the rest.
			for (let at = start; at < end; at++) {
				const served = order[at];
				served.budget = budget;
				const grant = Math.min(served.max, Math.floor(budget / (end - at)));
				this.#grants.set(served.id, grant);
				budget -= grant;
			}
			start = end;
		}
		this.#order = order;
		this.#leftover = budget;
	}

	/**
	 * The slice for `id`, or `undefined` when `id` isn't among the wants, which is how a
	 * released or closed reservation reports "hold your rate" instead of a grant of zero.
	 */
	grant(id: number): number | undefined {
		return this.#grants.get(id);
	}

	/**
	 * What a want missing from this division would get were it demanded again.
	 *
	 * Tiers above its own are served first either way, so only its own tier is walked
	 * again, with one more want sharing it, as far as where it would be served: after
	 * every want of its tier reserving less than it, or as much but registered earlier.
	 */
	rejoin(want: Want): number {
		const { id, priority, max } = want;
		const order = this.#order;
		let start = 0;
		while (start < order.length && order[start].priority > priority) start++;
		let at = start;
		while (
			at < order.length &&
			order[at].priority === priority &&
			(order[at].max < max || (order[at].max === max && order[at].id < id))
		)
			at++;
		let end = at;
		while (end < order.length && order[end].priority === priority) end++;

		let budget = start < order.length ? order[start].budget : this.#leftover;
		let remaining = end - start + 1;
		for (let index = start; index < at; index++) {
			budget -= Math.min(order[index].max, Math.floor(budget / remaining));
			remaining -= 1;
		}
		return Math.min(max, Math.floor(budget / remaining));
	}
}

/**
 * Divide `estimate` among `wants`, returning the slice for `id`.
 *
 * `undefined` when `id` isn't among the wants. See {@link Plan}, which computes every
 * slice at once.
 */
export function allocate(estimate: number, wants: readonly Want[], id: number): number | undefined {
	return new Plan(estimate, wants).grant(id);
}

/**
 * One connection's readers of a track, told apart from every other connection's.
 *
 * A session subscribing in an audience counts toward that audience's allocator alone, so an
 * allocator a session adopted claims for a track only while that connection reads it. Mirrors
 * the Rust `track::Audience`.
 *
 * @internal
 */
export type Audience = { readonly [audienceBrand]: true };
declare const audienceBrand: unique symbol;

interface Entry {
	id: number;
	/** The track whose demand gates the claim, or undefined for a claim that is always active. */
	demand?: Demand;
	priority: number;
	max: number;
	rate: Signal<number | undefined>;
	/** Whether this connection reads the track, which {@link Allocator.lowest} follows. */
	read: Signal<boolean>;
	/** See {@link Reservation.cuts}. */
	cuts: Signal<number>;
}

/** One connection's slice of a claim, and whether that connection reads the track. */
interface Slice {
	rate: number;
	read: boolean;
}

/** A {@link Slice} whose rate is `undefined` while the connection has no estimate. */
interface Reading {
	rate: number | undefined;
	read: boolean;
}

interface Registry {
	peek(id: number): number | undefined;
	update(id: number, max: number): void;
	release(id: number): void;
}

/** One claim on a {@link Divider}, as {@link Allocator.lowest} combines them. */
interface Claim {
	divider: Divider;
	id: number;
	rate: Signal<number | undefined>;
	read: Signal<boolean>;
	cuts: Signal<number>;
}

/**
 * Whether `entry` claims its slice: always without a demand, else while its track is read, through
 * `audience` when the divider has one.
 */
function demanded(entry: Entry, audience: Audience | undefined): boolean {
	if (!entry.demand) return true;
	if (hooks.demandReleased(entry.demand).peek() !== undefined || !entry.demand.wanted.peek()) return false;
	return audience === undefined || (hooks.demandSeated(entry.demand).peek().get(audience) ?? 0) > 0;
}

/** A division and what it divided, so a read that finds them unchanged reuses it. */
interface Division {
	plan: Plan;
	estimate: number;
	/** The allocator's entry version it was divided at. */
	version: number;
	/** Which entries were {@link demanded}, in order. */
	demanded: boolean[];
}

/**
 * `entry`'s slice of `plan`, the division among the demanded entries.
 *
 * An idle entry claims nothing from the others but still reads the slice it would
 * get back: a rendition stopped for lack of bandwidth, whose viewers then left,
 * needs that to know when to resume.
 */
function shareOf(plan: Plan, entry: Entry, audience: Audience | undefined): Slice | undefined {
	if (entry.demand?.closed.peek() !== undefined) return undefined;
	if (!demanded(entry, audience)) return { rate: plan.rejoin(entry), read: false };
	const rate = plan.grant(entry.id);
	return rate === undefined ? undefined : { rate, read: true };
}

/** Whether `entry`'s track is read through this connection, as {@link shareOf} would say. */
function reading(entry: Entry, audience: Audience | undefined): boolean {
	return entry.demand?.closed.peek() === undefined && demanded(entry, audience);
}

function ceiling(max: number): number {
	if (!Number.isFinite(max) || max < 0) {
		throw new Error(`reservation ceiling must be a finite non-negative number, got ${max}`);
	}
	return max;
}

/** What a connection's tracks owe once its estimate was cut for bytes already queued. */
interface Backlog {
	/** The most bytes a group may owe and still fit the link; see `Budget.limit`. */
	limit: number;
	tracks: ReadonlyMap<Demand, Newest>;
}

/**
 * Whether giving up a track's newest group for a fresh keyframe helps, which it does only where:
 *
 * - The group itself owes more than the limit, rather than another track's, or an older group sent ahead of it.
 * - The peer has a whole keyframe later than the last group given up. Giving up its replacement first would
 *   send keyframe after keyframe with none arriving.
 * - Its keyframe is across, or more than the limit waits behind it. A large keyframe crossing alone would
 *   only start over.
 */
function replaceable({ outstanding, headAcked, afterHead, waiting, progress }: Newest, limit: number): boolean {
	const { acked, replaced } = progress;
	if (waiting || outstanding <= limit) return false;
	if (replaced !== undefined && (acked === undefined || acked <= replaced)) return false;
	return headAcked || afterHead > limit;
}

/** The ceilings summed in order, the way {@link Viewers.target} sums them. */
function total(entries: readonly { max: number }[]): number {
	let sum = 0;
	for (const entry of entries) sum += entry.max;
	return sum;
}

/**
 * The registry behind {@link Allocator} and {@link Viewers}: divides one estimate
 * among its claims, publishing each claim's slice.
 */
class Divider {
	#estimate: Getter<number | undefined> | undefined;
	/** The most the ceilings may sum to, or `undefined` for no limit. */
	#limit: number | undefined;
	readonly entries = new Signal<Entry[]>([]);
	/** Whether a live claim reads the estimate; see {@link reserved}. */
	readonly reserved = new Signal(false);
	/** True while this connection serves any reserved track, even without an estimate. */
	readonly serving = new Signal(false);
	#alive = new Signal(true);
	#nextId = 0;
	#signals = new Effect();
	#registry: Registry;
	/** Bumped whenever an entry is added, moved or removed. */
	#version = 0;
	#division: Division | undefined;
	/** Whose subscriptions count as this connection's readers, once a session adopted it. */
	#audience = new Signal<Audience | undefined>(undefined);

	constructor(estimate?: Getter<number | undefined>, limit?: number) {
		this.#estimate = estimate;
		this.#limit = limit;

		this.#registry = {
			peek: (id) => this.slice(id)?.rate,
			update: (id, max) => this.update(id, max),
			release: (id) => this.release(id),
		};

		this.#signals.run((effect) => {
			if (!effect.get(this.#alive)) return;
			const audience = effect.get(this.#audience);
			const entries = effect.get(this.entries);
			let reserved = false;
			for (const entry of entries) {
				// A claim without a demand always reads its slice.
				if (!entry.demand) {
					reserved = true;
					continue;
				}
				effect.get(entry.demand.wanted);
				effect.get(hooks.demandReleased(entry.demand));
				if (audience) effect.get(hooks.demandSeated(entry.demand));
				// The same test shareOf applies: a closed demand reads no slice.
				if (effect.get(entry.demand.closed) === undefined) reserved = true;
			}
			this.reserved.set(reserved);
			// Observe the estimate only while something claims it: reading a session's
			// receive estimate is what requests PROBE, so an empty registry asks for nothing.
			if (entries.length === 0) return;
			if (this.#estimate) effect.get(this.#estimate);
			this.#publish();
		});
	}

	/** Claim up to `max`, active whenever `demand` is, or always without one. */
	claim(demand: Demand | undefined, priority: number, max: number): Reservation {
		const { id, rate, cuts } = this.enter(demand, priority, max);
		return makeReservation(this.#registry, id, rate, cuts);
	}

	/** {@link claim} without the reservation around it, for {@link Allocator.lowest} to combine. */
	enter(demand: Demand | undefined, priority: number, max: number): Claim {
		max = ceiling(max);
		this.#prune();

		if (this.#limit !== undefined && this.#alive.peek()) this.#fits([...this.entries.peek(), { max }]);

		const id = this.#nextId++;
		const rate = new Signal<number | undefined>(undefined);
		const read = new Signal(false);
		const cuts = new Signal(0);
		// A closed registry hands back an inert reservation, so its target stays zero.
		if (this.#alive.peek()) {
			this.#mutate((entries) => {
				entries.push({ id, demand, priority, max, rate, read, cuts });
			});
		}

		this.#publish();
		return { divider: this, id, rate, read, cuts };
	}

	/** Tell each claim whose own track is behind to replace what it queued. */
	cut({ limit, tracks }: Backlog): void {
		const audience = this.#audience.peek();
		for (const [track, newest] of tracks) {
			if (!replaceable(newest, limit)) continue;
			// A connection reading only the past says nothing of the group being written, which is the one
			// given up.
			const largest = hooks.demandLargest(track).peek();
			if (largest && largest.group > newest.group) continue;
			for (const entry of this.entries.peek()) {
				if (entry.demand !== track || !demanded(entry, audience)) continue;
				entry.cuts.update((cuts) => cuts + 1);
				newest.progress.replaced = newest.group;
			}
		}
	}

	/**
	 * The audience a session's subscriptions count in, so this divider claims only for the tracks
	 * that connection reads. Adopted on first ask; until then any subscription counts.
	 */
	audience(): Audience {
		let audience = this.#audience.peek();
		if (!audience) {
			// Only its identity matters, which the brand keeps any other object from passing for.
			audience = {} as Audience;
			this.#audience.set(audience);
		}
		return audience;
	}

	close(): void {
		if (!this.#alive.peek()) return;
		this.#alive.set(false);
		this.reserved.set(false);
		this.serving.set(false);
		for (const entry of this.entries.peek()) {
			entry.rate.set(undefined);
			entry.read.set(false);
		}
		this.entries.set([]);
		this.#division = undefined;
		this.#signals.close();
	}

	#prune(): void {
		const entries = this.entries.peek();
		const live = entries.filter(
			(entry) => !entry.demand || hooks.demandReleased(entry.demand).peek() === undefined,
		);
		if (live.length !== entries.length) {
			this.#version++;
			this.entries.set(live);
		}
	}

	#mutate(fn: (entries: Entry[]) => void): void {
		this.#version++;
		this.entries.mutate(fn);
	}

	/** The division of `estimate` among `entries`, divided again only when either moved. */
	#plan(estimate: number, entries: readonly Entry[]): Plan {
		const audience = this.#audience.peek();
		const last = this.#division;
		if (
			last?.estimate === estimate &&
			last.version === this.#version &&
			entries.every((entry, index) => demanded(entry, audience) === last.demanded[index])
		) {
			return last.plan;
		}
		const flags = entries.map((entry) => demanded(entry, audience));
		const plan = new Plan(
			estimate,
			entries.filter((_, index) => flags[index]),
		);
		this.#division = { plan, estimate, version: this.#version, demanded: flags };
		return plan;
	}

	#publish(): void {
		if (!this.#alive.peek()) return;
		const estimate = this.#estimate?.peek();
		const entries = this.entries.peek();
		const plan = estimate == null ? undefined : this.#plan(estimate, entries);
		const audience = this.#audience.peek();
		let serving = false;
		for (const entry of entries) {
			const slice = plan && shareOf(plan, entry, audience);
			entry.rate.set(slice?.rate);
			// Read without an estimate too, which a combined reservation tells from idle.
			const read = plan ? (slice?.read ?? false) : reading(entry, audience);
			entry.read.set(read);
			serving ||= read;
		}
		this.serving.set(serving);
	}

	/** Like serving, but synchronous even before the next publication. */
	servingNow(): boolean {
		const audience = this.#audience.peek();
		return this.entries.peek().some((entry) => reading(entry, audience));
	}

	/**
	 * Claim `id`'s slice right now, its rate `undefined` without an estimate, stateless unlike its
	 * published signals.
	 */
	slice(id: number): Reading | undefined {
		if (!this.#alive.peek()) return undefined;
		const entries = this.entries.peek();
		const entry = entries.find((candidate) => candidate.id === id);
		if (!entry) return undefined;
		const audience = this.#audience.peek();
		const estimate = this.#estimate?.peek();
		if (estimate == null) return { rate: undefined, read: reading(entry, audience) };
		return shareOf(this.#plan(estimate, entries), entry, audience);
	}

	/** Throw when `entries`' ceilings sum above the limit. */
	#fits(entries: readonly { max: number }[]): void {
		const sum = total(entries);
		if (sum > (this.#limit ?? Number.POSITIVE_INFINITY)) {
			throw new RangeError(`ceilings sum to ${sum}, above the limit of ${this.#limit}`);
		}
	}

	update(id: number, max: number): void {
		if (!this.#alive.peek()) return;
		max = ceiling(max);
		if (this.#limit !== undefined) {
			this.#fits(this.entries.peek().map((entry) => (entry.id === id ? { max } : entry)));
		}
		this.#mutate((entries) => {
			const entry = entries.find((candidate) => candidate.id === id);
			if (entry) entry.max = max;
		});
		this.#publish();
	}

	release(id: number): void {
		if (!this.#alive.peek()) return;
		this.#mutate((entries) => {
			const index = entries.findIndex((entry) => entry.id === id);
			if (index >= 0) entries.splice(index, 1);
		});
		this.#publish();
	}
}

/**
 * A non-owning handle on an allocator: reserve a slice, without its lifecycle.
 *
 * What a shared connection lends out. {@link Allocator} implements it, so code
 * that is handed an allocator rather than owning one should accept this type:
 * closing the registry stays the owner's alone, and a borrower cannot express it.
 *
 * @public
 */
export interface Handle {
	/** Reserve up to `max` for `track`; see {@link Allocator.reserve}. */
	reserve(track: Demand, max: number): Reservation;
}

// Assigned by Allocator's static block, which runs before any instance exists.
let reservedOf: (allocator: Allocator) => Getter<boolean>;
let audienceOf: (allocator: Allocator) => Audience;
let cutOf: (allocator: Allocator, backlog: Backlog) => void;

/** The dividers each handle this module made claims on, which {@link Allocator.lowest} follows. */
const dividersOf = new WeakMap<Handle, readonly Divider[]>();

/**
 * The audience the session `allocator` is handed to counts its subscriptions in, adopting one on
 * first ask: from then on `allocator` claims only for the tracks that session's connection reads.
 *
 * @internal
 */
export function audience(allocator: Allocator): Audience {
	return audienceOf(allocator);
}

/**
 * Whether `allocator` holds a reservation that reads the estimate.
 *
 * The estimate's source can stop sampling while this is false: nothing reads it.
 *
 * @internal
 */
export function reserved(allocator: Allocator): Getter<boolean> {
	return reservedOf(allocator);
}

/**
 * After a cut of the estimate for bytes already queued, count one in {@link Reservation.cuts} of each track
 * whose newest group is worth replacing.
 *
 * @internal
 */
export function cut(allocator: Allocator, backlog: Backlog): void {
	cutOf(allocator, backlog);
}

/**
 * Divides one connection's bandwidth estimate among the tracks sharing it.
 *
 * Every sender on a connection reads the same estimate, so N senders each
 * targeting all of it oversubscribe the uplink N times over. Register a track
 * here and it gets a {@link Reservation} reporting only its own slice, so the
 * slices sum to the estimate instead of each matching it.
 *
 * Advisory, not enforced. A track that ignores its slice, or can't follow it at
 * all (PCM audio has a fixed bitrate), still sends what it sends; the transport
 * sheds the excess by dropping groups.
 *
 * Hand the same identity to every sender on the connection.
 */
export class Allocator implements Handle {
	#divider: Divider;

	/**
	 * Divide `estimate`, normally a connection's sampled send rate.
	 *
	 * Omit it (or call {@link unlimited}) for nothing to divide: every reservation
	 * reports `undefined`, which already means "no opinion, hold your rate".
	 */
	constructor(estimate?: Getter<number | undefined>) {
		this.#divider = new Divider(estimate);
		dividersOf.set(this, [this.#divider]);
	}

	static {
		reservedOf = (allocator) => allocator.#divider.reserved;
		audienceOf = (allocator) => allocator.#divider.audience();
		cutOf = (allocator, backlog) => allocator.#divider.cut(backlog);
	}

	/**
	 * Follow every connection in `allocators` at once, as a track published over each does.
	 *
	 * {@link Handle.reserve} claims on every one of them, and the reservation reports the lowest
	 * slice among the connections that read the track, so a sender never outruns any connection
	 * carrying it. When nobody reads the track, the reservation reports the lowest slice it
	 * would get on a connection serving another reserved track. This keeps an idle backup's
	 * estimate from capping a rendition waiting to resume. When all connections are idle,
	 * it reports the lowest slice it would get on any of them.
	 *
	 * A connection's readers are the subscriptions its own sessions serve, so take each allocator
	 * from its connection's `allocator`, and combine again when one changes: a closed one drops
	 * out. The reservation reports `undefined` while none of the connections it follows has an
	 * estimate, including when every one reading the track lacks one.
	 *
	 * It returns a borrowing {@link Handle}, not an {@link Allocator}: an `Allocator` owns its
	 * estimate and must be closed, but this combination owns none of its connections, so it has
	 * nothing to close. Rust's `Allocator::lowest` returns an `Allocator` because Rust's allocator
	 * is a shared handle released on drop, with no owning/borrowing split.
	 *
	 * @throws {TypeError} for a handle neither an {@link Allocator} nor another `lowest`.
	 */
	static lowest(allocators: Iterable<Handle>): Handle {
		const dividers: Divider[] = [];
		for (const allocator of allocators) {
			const of = dividersOf.get(allocator);
			if (!of) throw new TypeError("Allocator.lowest follows only allocators and other lowest handles");
			// A connection passed twice claims once, or its track would compete with itself.
			for (const divider of of) if (!dividers.includes(divider)) dividers.push(divider);
		}
		const lowest = new Lowest(dividers);
		dividersOf.set(lowest, dividers);
		return lowest;
	}

	/**
	 * An allocator with nothing to divide, so every reservation reports `undefined`.
	 *
	 * `undefined` already means "no opinion, hold your rate" to a sender, so this is
	 * what a transport with no congestion estimate, a local file, or a test harness
	 * wants.
	 */
	static unlimited(): Allocator {
		return new Allocator();
	}

	/**
	 * Reserve up to `max` for `track`, returning the reservation.
	 *
	 * `max` is a ceiling, not a measurement: reserve the most the track can ever
	 * send, not what it happens to be sending. A VBR encoder sitting on a black
	 * screen at 1 Mbps can jump to 6 Mbps between one frame and the next, and a
	 * reservation that had followed it down would have already handed that room
	 * to somebody else.
	 *
	 * Priority comes from the track's `Info.priority` (higher served first). A tier is filled to
	 * its reservations before the next one sees a bit; within a tier the split is
	 * max-min fair.
	 *
	 * The reservation lasts until {@link Reservation.close}: hold it for as long
	 * as the sender is publishing, change the ceiling with
	 * {@link Reservation.update}, and close it to hand the room back.
	 *
	 * {@link Reservation.peek} / {@link Reservation.rate} report `undefined`
	 * while the connection has no estimate, telling a sender to hold its current
	 * rate rather than encode at zero. While nothing is subscribed to the track (on a
	 * connection's allocator, nothing through that connection) they report the slice
	 * the track would get back, without claiming it from the others.
	 */
	reserve(track: Demand, max: number): Reservation {
		return this.#divider.claim(track, hooks.demandPriority(track), max);
	}

	/**
	 * Stop dividing. Existing reservations report `undefined` and further
	 * {@link reserve} calls still return a handle that never claims.
	 */
	close(): void {
		this.#divider.close();
	}
}

/**
 * Divides one connection's receive estimate among the broadcasts watched over it.
 *
 * The receive-side mirror of {@link Allocator}. Every player on a connection reads the
 * same receive estimate, so N players each selecting against all of it oversubscribe
 * the downlink N times over. {@link watch} a broadcast here and its {@link Viewer}
 * reports only its own slice, split max-min fair by each viewer's ceiling, so the
 * slices sum to the estimate instead of each matching it. Viewers carry no priority:
 * a viewer asking for less than an even cut takes all it asked for and leaves the
 * rest to the others.
 *
 * The viewers' ceilings summed are also the PROBE target the connection sends its
 * peer, which probes up to it when it advertised `Increase`, so the estimate can rise
 * to fund a larger rendition. The target never leaves this hop.
 *
 * The estimate is observed only while a viewer is live, since observing a
 * connection's receive estimate is what requests PROBE.
 */
export class Viewers {
	/**
	 * The largest PROBE target: the most the viewers' ceilings, summed, or an override may be.
	 *
	 * `Number.MAX_SAFE_INTEGER` bits per second, the largest integer the PROBE stream encodes.
	 */
	static readonly MAX_TARGET = Number.MAX_SAFE_INTEGER;

	#divider: Divider;
	#override = new Signal<number | undefined>(undefined);
	#closed = false;

	/**
	 * The PROBE target: the live viewers' ceilings summed, or the {@link setTarget} override.
	 * Zero sends no target.
	 */
	readonly target: Getter<number>;

	/** Divide `estimate`, normally a connection's receive estimate from PROBE. */
	constructor(estimate?: Getter<number | undefined>) {
		this.#divider = new Divider(estimate, Viewers.MAX_TARGET);
		this.target = new Derived([this.#divider.entries, this.#override], (entries, override) =>
			override !== undefined ? override : total(entries),
		);
	}

	/**
	 * Watch a broadcast receiving at most `max` bits per second, returning its viewer.
	 *
	 * `max` is a ceiling: what the largest rendition the player would switch to needs,
	 * not what it happens to be receiving. The claim lasts until {@link Viewer.close}:
	 * change the ceiling with {@link Viewer.update}, and close it once the broadcast
	 * stops being watched.
	 *
	 * @throws {RangeError} watching nothing, when the ceilings would sum above {@link Viewers.MAX_TARGET}.
	 */
	watch(max: number): Viewer {
		return makeViewer(this.#divider.claim(undefined, 0, max));
	}

	/**
	 * Send `target` as the PROBE target instead of the viewers' sum, or `undefined` to follow them again.
	 *
	 * `0` sends no target, so the peer stops probing for these viewers.
	 *
	 * @throws {RangeError} keeping the previous override, for a target above {@link Viewers.MAX_TARGET}.
	 */
	setTarget(target: number | undefined): void {
		if (this.#closed) return;
		if (target !== undefined && ceiling(target) > Viewers.MAX_TARGET) {
			throw new RangeError(`PROBE target ${target} is above the limit of ${Viewers.MAX_TARGET}`);
		}
		this.#override.set(target);
	}

	/**
	 * Stop dividing. Existing viewers report `undefined` and release their claims, and the
	 * target drops to zero for good, override included.
	 */
	close(): void {
		this.#closed = true;
		this.#override.set(undefined);
		this.#divider.close();
	}
}

/** Claims on every divider and follows readers, then other serving connections, then all. */
class Lowest implements Handle {
	readonly #dividers: readonly Divider[];

	constructor(dividers: readonly Divider[]) {
		this.#dividers = dividers;
	}

	reserve(track: Demand, max: number): Reservation {
		const priority = hooks.demandPriority(track);
		const claims: Claim[] = [];
		try {
			for (const divider of this.#dividers) claims.push(divider.enter(track, priority, max));
		} catch (err) {
			for (const claim of claims) claim.divider.release(claim.id);
			throw err;
		}

		// Seed from the synchronous division, before the first effect runs.
		const peek = () => lowestOf(claims);
		const rate = new Signal(peek());
		const signals = new Effect();
		signals.run((effect) => {
			rate.set(lowestOf(claims, effect));
		});
		const registry: Registry = {
			peek,
			update: (_, max) => {
				for (const claim of claims) claim.divider.update(claim.id, max);
			},
			release: () => {
				signals.close();
				for (const claim of claims) claim.divider.release(claim.id);
			},
		};
		const cuts = new Derived(
			claims.map((claim) => claim.cuts),
			(...cuts: number[]) => cuts.reduce((sum, count) => sum + count, 0),
		);
		return makeReservation(registry, 0, rate, cuts);
	}
}

/** The order in which a connection's demand counts toward the minimum. */
const Activity = { Idle: 0, Serving: 1, Reading: 2 };

/** Follow the most active connections even if none has an estimate yet. Mirrors Rust's Lowest. */
function lowestOf(claims: readonly Claim[], effect?: Effect): number | undefined {
	let followed = Activity.Idle;
	let lowest: number | undefined;
	for (const { divider, id, rate, read } of claims) {
		const slice = effect ? { rate: effect.get(rate), read: effect.get(read) } : divider.slice(id);
		if (!slice) continue;
		const serving = effect ? effect.get(divider.serving) : divider.servingNow();
		const activity = slice.read ? Activity.Reading : serving ? Activity.Serving : Activity.Idle;
		if (activity < followed) continue;
		if (activity > followed) {
			followed = activity;
			lowest = undefined;
		}
		if (slice.rate !== undefined) lowest = lowest === undefined ? slice.rate : Math.min(lowest, slice.rate);
	}
	return lowest;
}

let makeViewer: (reservation: Reservation) => Viewer;

/**
 * One watched broadcast's standing claim on {@link Viewers}, held for as long as it is watched.
 *
 * Close it to release the claim and lower the PROBE target.
 */
export class Viewer implements Disposable {
	readonly #reservation: Reservation;

	private constructor(reservation: Reservation) {
		this.#reservation = reservation;
	}

	static {
		makeViewer = (reservation) => new Viewer(reservation);
	}

	/** This viewer's slice of the receive estimate right now; see {@link Reservation.peek}. */
	peek(): number | undefined {
		return this.#reservation.peek();
	}

	/**
	 * This viewer's current slice of the receive estimate.
	 *
	 * `undefined` while the connection has no receive estimate or this viewer has been
	 * closed, telling a player to hold its current selection.
	 */
	get rate(): Getter<number | undefined> {
		return this.#reservation.rate;
	}

	/**
	 * Change the ceiling, keeping the same claim, as when a catalog enables or disables a rendition.
	 *
	 * @throws {RangeError} keeping the previous ceiling, when the ceilings would sum above {@link Viewers.MAX_TARGET}.
	 */
	update(max: number): void {
		this.#reservation.update(max);
	}

	/** Release the claim so other viewers take the room. Idempotent. */
	close(): void {
		this.#reservation.close();
	}

	/** Calls {@link close}, so `using` releases the claim. */
	[Symbol.dispose](): void {
		this.close();
	}
}

let makeReservation: (
	registry: Registry,
	id: number,
	rate: Signal<number | undefined>,
	cuts: Getter<number>,
) => Reservation;

/**
 * One track's standing claim on an {@link Allocator}, held for as long as the
 * sender that took it is publishing.
 *
 * Close it to release the claim; a forgotten reservation keeps claiming until
 * {@link close} (or {@link Symbol.dispose}) runs, and its siblings never get
 * the room.
 */
export class Reservation implements Disposable {
	readonly #registry: Registry;
	readonly #id: number;
	readonly #rate: Signal<number | undefined>;
	/**
	 * How many times the track's newest group was judged too far behind a connection reading it to be worth
	 * finishing, so a sender should give it up and restart on a keyframe. A share lowered by a sibling, a longer
	 * round trip, or another track's backlog is no cut.
	 * @internal
	 */
	readonly cuts: Getter<number>;
	#closed = false;

	private constructor(registry: Registry, id: number, rate: Signal<number | undefined>, cuts: Getter<number>) {
		this.cuts = cuts;
		this.#registry = registry;
		this.#id = id;
		this.#rate = rate;
	}

	static {
		makeReservation = (registry, id, rate, cuts) => new Reservation(registry, id, rate, cuts);
	}

	/**
	 * This reservation's slice right now.
	 *
	 * Stateless, unlike {@link rate}, which is a signal of what was last
	 * published and so can lag a synchronous {@link update} by a microtask if
	 * something else writes the registry first. Call this after {@link update}.
	 */
	peek(): number | undefined {
		if (this.#closed) return undefined;
		return this.#registry.peek(this.#id);
	}

	/**
	 * This reservation's current slice of the estimate.
	 *
	 * `undefined` while the connection has no estimate or this reservation has
	 * been closed: hold the current rate rather than encode at zero. While nothing
	 * is subscribed (on a connection's allocator, nothing through that connection)
	 * it is the slice the track would get back.
	 */
	get rate(): Getter<number | undefined> {
		return this.#rate;
	}

	/**
	 * Change the ceiling, keeping the same claim.
	 *
	 * For a sender whose ceiling genuinely moved: an encoder reopening at a
	 * resolution it negotiated with the device, not an encoder observing its own
	 * output.
	 */
	update(max: number): void {
		if (this.#closed) return;
		this.#registry.update(this.#id, max);
	}

	/** Release the claim so siblings take the room. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#rate.set(undefined);
		this.#registry.release(this.#id);
	}

	/** Calls {@link close}, so `using` releases the claim. */
	[Symbol.dispose](): void {
		this.close();
	}
}
