/**
 * Serving the groups a track's readers miss: the on-demand request surface. Mirrors the Rust
 * `track::Requests` and `track::FillGroups` (`rs/moq-net/src/model/track/fill.rs`).
 *
 * A reader misses a group its ranges name that the track no longer caches, or never did, below
 * the newest group the producer wrote: nothing above it is a miss, since it arrives live. While a
 * {@link Requests} handle is open, each run of misses queues a {@link FillGroups} for it to serve, and
 * readers missing the same groups join the one fill rather than asking twice. With none open, a
 * miss is given up as it always was. A handle is also the only writer of a group below the newest
 * one, so the last one closing skips what the track's own publisher left unproduced there.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import { type GetPromise, type Getter, Signal } from "@moq/signals";
import type { Skipped, TimestampMismatch } from "./error.ts";
import type { Info as FrameInfo, Producer as FrameProducer } from "./frame.ts";
import type { Frame, Producer as GroupProducer } from "./group.ts";
import { cutRun, hooks, insertRun, runGaps, runsFrom } from "./internal.ts";
import type { Info, Order } from "./track.ts";
import { checkEnd, checkKey, max, min } from "./util/key.ts";

// A half-open run of group keys, as `internal.ts` has it, kept local so the published
// declarations never reach the package internals.
type Run = { start: bigint; end: bigint };

/**
 * What the fills need from the track they serve.
 *
 * @internal
 */
export interface FillTrack {
	/** The track's name. */
	readonly name: string;
	/** Insert group `key` into the cache, committing `info` first if the track has none. */
	accept(key: bigint, info: Info | undefined): GroupProducer;
	/**
	 * Record `[start, end)` as never to be delivered: the source does not have them. `answer` is the
	 * whole fill it answers, whose other verdicts trimming spares until its readers take them.
	 */
	drop(start: bigint, end: bigint, answer: Run): void;
	/**
	 * Whether the track still caches group `key`, not failed: `"headless"` for a copy missing
	 * its first frames, which a fill from frame 0 replaces.
	 */
	holds(key: bigint): boolean | "headless";
	/** The group the track caches at `key`, if any. */
	cached(key: bigint): GroupProducer | undefined;
	/**
	 * A flight of group `key`: a copy of its own, from frame `frame`, which the cache never serves
	 * in place of its cached copy. `info` commits the track's {@link Info} first if it has none.
	 */
	flight(key: bigint, frame: number, info: Info | undefined): GroupProducer;
	/** Whether the track closed with no history left to serve, so nothing more can be served. */
	closed(): boolean;
	/** Settles once {@link closed} holds. */
	readonly released: GetPromise<unknown>;
	/** Create a group at any key, as {@link Requests.createGroup} does. */
	createGroup(frame: Frame): GroupProducer;
	/** Create a metadata group at any key. */
	createHeader(info: FrameInfo): GroupProducer;
	/** Create a group at any key with its first frame streamed, as {@link Requests.createFrame} does. */
	createFrame(info: FrameInfo): FrameProducer;
	/** Give up `[start, end)` as not found, as {@link Requests.dropGroups} does. */
	dropGroups(start: bigint, end: bigint): void;
	/** Skip `[start, end)`, as {@link Requests.skipGroups} does. */
	skipGroups(start: bigint, end: bigint): void;
	/**
	 * Once no handler is left to create them, skip the keys below the newest group the track's own
	 * publisher never produced, except `taken`, which a fill already handed out still answers.
	 */
	skipUnclaimed(taken: readonly Run[]): void;
	/** The last handler closed: a released track's history, if it served any, ends. */
	idle(): void;
}

/**
 * A reader waiting on fills.
 *
 * @internal
 */
export interface Asker {
	/** The parts of `[start, end)` it still reads. */
	wants(start: bigint, end: bigint): Run[];
	/** Its delivery priority. */
	priority(): number;
	/** Which end it reads first. */
	order(): Order;
	/** The widest live max age covering this fill, or `undefined` for history. */
	maxAge?(): number | undefined;
	/** Stop waiting for `[start, end)`, which a fill refused with `error`, without asking again. */
	refuse(start: bigint, end: bigint, error: Error): void;
}

/**
 * A reader waiting on a flight of its group (see {@link FillState.fly}).
 *
 * @internal
 */
export interface Rider extends Asker {
	/** Board `flight`, the copy a handler accepted, synchronously, so it is wanted before it fills. */
	board(flight: GroupProducer): void;
}

/**
 * What a flight's handler answered: its copy, which the riders already boarded, or why none
 * comes. Undefined while it is out, and once it closed unanswered.
 *
 * @internal
 */
export type Flown = { kind: "flight"; group: GroupProducer } | { kind: "dropped" } | { kind: "refused"; error: Error };

/**
 * A reader's wait on a flight, from {@link FillState.fly}.
 *
 * @internal
 */
export interface Flying {
	/** The frame the flight starts at, at or below the rider's own. */
	readonly frame: number;
	/** What its handler answered, undefined until it does, or when it closed unanswered. */
	answer(): Flown | undefined;
	/** Whether it is over: answered, or closed unanswered. */
	done(): boolean;
	/** Bumped as it changes. */
	readonly changed: Getter<number>;
	/** Stop waiting on it, withdrawing it once nobody does. */
	leave(): void;
}

// The fill operations a handle runs against the state it came from; assigned in its static block.
let fillOps: {
	accept(state: FillState, pending: Pending, key: bigint, info: Info | undefined): GroupProducer | undefined;
	answerCached(state: FillState, pending: Pending, key: bigint): boolean;
	drop(state: FillState, pending: Pending, start: bigint, end: bigint, skip?: boolean): void;
	refuse(state: FillState, pending: Pending, start: bigint, end: bigint, error: Error): void;
	settle(state: FillState, pending: Pending): void;
	name(state: FillState): string;
	track(state: FillState): FillTrack;
};

// A part of a fill's run it still owes.
type Live = Run & { pending: Pending };

// One fill: a run of groups some readers miss, until each is answered or nobody wants it.
class Pending {
	readonly start: bigint;
	readonly end: bigint;
	// The oldest key the first group may start at: below `start` for a time start, whose group is
	// the newest one starting at or before it.
	readonly floor: bigint;
	// A time start's or a flight's, which no reader joins by key: it owes its key while a reader
	// waits on it, whatever the reader's window reads, as the Rust `Join` holds its key.
	readonly exclusive: boolean;
	// A flight's: the frame its copy starts at. See {@link FillState.fly}.
	readonly flight?: number;
	readonly askers = new Set<Asker>();
	// Single-group asks that joined a wider fill. A publisher may serve only these.
	readonly alone = new Map<Asker, Run[]>();
	// The groups answered: accepted, delivered live, dropped, or refused.
	readonly resolved: Run[] = [];
	// The groups no reader read any more at some point: withdrawn for good, so a handler that
	// stopped serving one is never asked for it again. A reader widening back asks a new fill.
	readonly withdrawn: Run[] = [];
	// Still in the queue, not yet handed to a handler.
	queued = true;
	// Withdrawn or settled: owes nothing more.
	done = false;
	// Bumped on every change to what the fill owes, for its handler to wake on.
	readonly revision = new Signal(0);
	// What a time start's handler answered.
	answer?: TimeStart;
	// What a flight's handler answered.
	flown?: Flown;

	constructor(start: bigint, end: bigint, floor = start, exclusive = false, flight?: number) {
		this.start = start;
		this.end = end;
		this.floor = floor;
		this.exclusive = exclusive;
		this.flight = flight;
	}

	bump(): void {
		this.revision.update((revision) => revision + 1);
	}

	// The parts of `[start, end)` within the fill still unanswered and not withdrawn.
	unresolved(start = this.start, end = this.end): Run[] {
		if (this.done) return [];
		return runGaps(this.resolved, max(start, this.start), min(end, this.end)).flatMap((gap) =>
			runGaps(this.withdrawn, gap.start, gap.end),
		);
	}

	// The parts of `[start, end)` still unanswered that a reader still reads.
	owed(start = this.start, end = this.end): Run[] {
		if (this.exclusive) return this.askers.size > 0 ? this.unresolved(start, end) : [];
		const owed: Run[] = [];
		for (const gap of this.unresolved(start, end)) {
			for (const asker of this.askers) {
				for (const run of asker.wants(gap.start, gap.end)) insertRun(owed, run.start, run.end);
			}
		}
		return owed;
	}
}

/**
 * The fills of one track: what its readers miss, queued for its {@link Requests} handles. A
 * producer owns one.
 *
 * @internal
 */
export class FillState {
	readonly #track: FillTrack;
	#handlers = 0;
	#queue: Pending[] = [];
	readonly #queued = new Signal(0);
	readonly #pending = new Set<Pending>();
	// What each fill still owes, by key: its unanswered, unwithdrawn parts, which no two fills
	// share, so a reader's ask or an arrival costs the fills it touches, never every fill out.
	#live: Live[] = [];
	// The time starts' fills out, by their key, which no live part holds: a group landing there
	// answers each, as the Rust `FillGroups::wanted` finds it cached.
	readonly #starts = new Map<bigint, Set<Pending>>();
	// Bumped as each handler opens, so readers parked on a miss nobody could take ask again, and as the
	// last one closes, so readers parked on an answer it owed stop waiting.
	readonly #servingChanged = new Signal(0);

	constructor(track: FillTrack) {
		this.#track = track;
		void track.released.then(() => this.#release());
	}

	/** Whether a handler is open to serve a miss now. */
	get serving(): boolean {
		return this.#handlers > 0 && !this.#track.closed();
	}

	/** Whether a handler is open, whether or not the track still takes fills. */
	get handled(): boolean {
		return this.#handlers > 0;
	}

	/** Whether a fill is out that a reader could join, handler or not. */
	get active(): boolean {
		return this.#pending.size > 0;
	}

	/**
	 * Ask for `[start, end)` for `asker`: join the fills already bringing part of it, and queue the
	 * rest while a handler is open, as the Rust `FillState::join` does. Returns the parts now
	 * asked, in order.
	 */
	ask(start: bigint, end: bigint, asker: Asker): Run[] {
		if (start >= end || this.#track.closed()) return [];
		const asked: Run[] = [];
		for (const live of this.#overlapping(start, end)) {
			if (end === start + 1n && live.pending.end > live.pending.start + 1n) {
				const keys = live.pending.alone.get(asker) ?? [];
				insertRun(keys, start, end);
				live.pending.alone.set(asker, keys);
			}
			if (!live.pending.askers.has(asker)) {
				live.pending.askers.add(asker);
				live.pending.bump();
			}
			insertRun(asked, max(live.start, start), min(live.end, end));
		}
		if (this.#handlers === 0) return asked;
		const missing = runGaps(asked, start, end);
		for (const gap of missing) {
			const pending = new Pending(gap.start, gap.end);
			pending.askers.add(asker);
			this.#pending.add(pending);
			this.#queue.push(pending);
			this.#live.splice(runsFrom(this.#live, gap.start), 0, { start: gap.start, end: gap.end, pending });
			insertRun(asked, gap.start, gap.end);
		}
		if (missing.length > 0) this.#queued.update((revision) => revision + 1);
		return asked;
	}

	/**
	 * Queue a fill of the group containing `time` for `asker`: the group starting at it, or else the
	 * newest one before it, starting at or after `floor`, as the Rust `FillState::time_start` does.
	 * No other reader joins it. Undefined while no handler is open to answer it.
	 */
	timeStart(time: bigint, floor: bigint, asker: Asker): Lookup | undefined {
		if (this.#handlers === 0 || this.#track.closed()) return undefined;
		const pending = new Pending(time, time + 1n, min(floor, time), true);
		pending.askers.add(asker);
		this.#pending.add(pending);
		const starts = this.#starts.get(time) ?? new Set();
		starts.add(pending);
		this.#starts.set(time, starts);
		this.#queue.push(pending);
		this.#queued.update((revision) => revision + 1);
		return {
			answer: () => pending.answer,
			done: () => pending.done,
			changed: pending.revision,
			leave: () => this.leave(asker, pending),
		};
	}

	/**
	 * Join or queue a flight of group `key` from frame `frame` for `rider`, as the Rust
	 * `FillState::fly` does: a fill answered with a copy of its own, which no reader joins by key,
	 * since a copy shed past its readers holds nothing for one asking earlier. Where Rust joins only a
	 * flight from the same frame, a rider here joins one still out from the same group starting at or
	 * below its frame, whose copy brings its frame too, and skips ahead to it. Undefined while no
	 * handler is open to answer it.
	 */
	fly(key: bigint, frame: number, rider: Rider): Flying | undefined {
		if (this.#handlers === 0 || this.#track.closed()) return undefined;
		let pending: Pending | undefined;
		for (const out of this.#pending) {
			if (out.flight === undefined || out.start !== key || out.flight > frame || out.flown) continue;
			if (!pending || out.flight > (pending.flight as number)) pending = out;
		}
		if (pending) {
			pending.askers.add(rider);
			pending.bump();
		} else {
			pending = new Pending(key, key + 1n, key, true, frame);
			pending.askers.add(rider);
			this.#pending.add(pending);
			this.#queue.push(pending);
			this.#queued.update((revision) => revision + 1);
		}
		const joined = pending;
		return {
			frame: joined.flight as number,
			answer: () => joined.flown,
			done: () => joined.done,
			changed: joined.revision,
			leave: () => this.leave(rider, joined),
		};
	}

	/**
	 * The parts of `[start, end)` a fill `asker` joined still owes it, merged and in order: only what it still
	 * reads, as the Rust `Join::held` holds, so a wider fill shared with other readers owes it
	 * nothing outside its own ranges.
	 */
	*covered(start: bigint, end: bigint, asker: Asker): Generator<Run> {
		// Walked lazily, so a caller wanting only the first run costs only the fills up to it.
		let run: Run | undefined;
		for (let i = runsFrom(this.#live, start); i < this.#live.length && this.#live[i].start < end; i++) {
			const live = this.#live[i];
			if (!live.pending.askers.has(asker)) continue;
			for (const part of asker.wants(max(live.start, start), min(live.end, end))) {
				if (run && run.end === part.start) run.end = part.end;
				else {
					if (run) yield run;
					run = { ...part };
				}
			}
		}
		if (run) yield run;
	}

	/** The parts of `[start, end)` a fill out, queued or taken, still owes, in order. */
	owing(start: bigint, end: bigint): Run[] {
		return this.#overlapping(start, end).map((live) => ({
			start: max(live.start, start),
			end: min(live.end, end),
		}));
	}

	/** `asker` left `only`, or every fill: the fills it alone waited on are withdrawn. */
	leave(asker: Asker, only?: Pending): void {
		for (const pending of only ? [only] : this.#pending) {
			if (!pending.askers.delete(asker)) continue;
			pending.alone.delete(asker);
			this.#judge(pending);
		}
	}

	/**
	 * What `asker` reads in `[start, end)` changed: a fill nobody reads any more is withdrawn. Only
	 * the fills still owing a group there are judged again, so a change costs what it touches.
	 */
	moved(asker: Asker, start = 0n, end?: bigint): void {
		const judged = new Set<Pending>();
		for (const live of end === undefined
			? this.#live.slice(runsFrom(this.#live, start))
			: this.#overlapping(start, end)) {
			if (live.pending.askers.has(asker)) judged.add(live.pending);
		}
		for (const pending of judged) {
			const keys = pending.alone.get(asker);
			if (keys) {
				const kept = keys.flatMap((run) => asker.wants(run.start, run.end));
				if (kept.length) pending.alone.set(asker, kept);
				else pending.alone.delete(asker);
			}
			this.#judge(pending);
		}
	}

	// Keep the earlier answers to the same fill when its remaining keys are skipped.
	answerSpan(start: bigint, end: bigint): Run {
		for (const { pending } of this.#overlapping(start, end)) {
			start = min(start, pending.start);
			end = max(end, pending.end);
		}
		return { start, end };
	}

	/** Group `key` landed in the cache, through a fill or live: it is answered. */
	arrived(key: bigint): void {
		const [live] = this.#overlapping(key, key + 1n);
		if (live) this.#resolve(live.pending, key, key + 1n);
		for (const pending of this.#starts.get(key) ?? []) {
			pending.answer = { kind: "group", group: key };
			this.#resolve(pending, key, key + 1n);
		}
	}

	/**
	 * `[start, end)` was given up, by a fill or otherwise: nobody waits for it from a fill. A head
	 * of a group the cache holds is left to its own fill, as the Rust `drop_groups` touches no
	 * fill: a drop of that group, such as an earlier SUBSCRIBE_DROP arriving late, says nothing of
	 * whether its source can still bring frame 0. Each reader waiting on one keeps `error` as its own
	 * answer, since the track's record of it is bounded: a reader would wait on a key it forgot.
	 */
	dropped(start: bigint, end: bigint, error: Error): void {
		const owing = new Set<Pending>();
		for (const live of this.#overlapping(start, end)) {
			// A held group is no miss, so the only fill owing it is its head's, one group wide.
			if (live.end - live.start === 1n && this.#track.holds(live.start) === "headless") continue;
			owing.add(live.pending);
		}
		for (const pending of owing) this.#refuse(pending, start, end, error);
	}

	// Answer `[start, end)` of `pending` with `error`, to each reader still waiting on it.
	#refuse(pending: Pending, start: bigint, end: bigint, error: Error): void {
		for (const gap of pending.unresolved(start, end)) {
			for (const asker of pending.askers) {
				for (const run of asker.wants(gap.start, gap.end)) asker.refuse(run.start, run.end, error);
			}
		}
		this.#resolve(pending, start, end);
	}

	/**
	 * A release cut the track at `edge`, so no group at or past it can ever be created: no fill
	 * owes one, and its handler no longer wants one, as the Rust `fill::Inner::wanted` stops at the
	 * track's limit. What lies below stays owed.
	 */
	cut(edge: bigint): void {
		for (const pending of [...this.#pending]) {
			if (pending.floor >= edge) this.#finish(pending);
			else if (!pending.exclusive) this.#resolve(pending, edge, pending.end);
		}
	}

	// The keys a fill a handler already took still answers, but `ending`'s. A time start covers no
	// key, but until answered may answer any from its floor through its time.
	#taken(ending?: Pending): Run[] {
		const taken: Run[] = [];
		for (const live of this.#live) {
			if (!live.pending.queued && live.pending !== ending) insertRun(taken, live.start, live.end);
		}
		for (const pending of this.#pending) {
			const open = !pending.queued && !pending.done && pending.answer === undefined;
			if (pending.exclusive && open && pending !== ending) insertRun(taken, pending.floor, pending.end);
		}
		return taken;
	}

	// The live parts overlapping `[start, end)`, lowest first.
	#overlapping(start: bigint, end: bigint): Live[] {
		const found: Live[] = [];
		for (let i = runsFrom(this.#live, start); i < this.#live.length && this.#live[i].start < end; i++)
			found.push(this.#live[i]);
		return found;
	}

	// Take `runs` of `pending` out of the live parts, once it no longer owes them. A time start's
	// fill was never among them.
	#settled(pending: Pending, runs: readonly Run[]): void {
		if (pending.exclusive) return;
		for (const run of runs) cutRun(this.#live, run.start, run.end);
	}

	/** Bumped as each handler opens or the last one closes: a parked reader watches it to ask again. */
	get servingChanged(): Getter<number> {
		return this.#servingChanged;
	}

	/** Open a handler, waking the readers parked on a miss to ask it. */
	addHandler(): void {
		this.#handlers++;
		this.#servingChanged.update((revision) => revision + 1);
	}

	/**
	 * Close a handler. The last one leaving was the only writer that could create a key below the
	 * newest group, so what the track's own publisher left unproduced there is skipped first, then
	 * every queued miss is named dropped, as with none open: a reader waiting on a skipped key sees
	 * the skip, not the dropped fill. A key a fill already handed out still answers stays with it.
	 */
	removeHandler(): void {
		this.#handlers--;
		if (this.#handlers > 0) return;
		this.#track.skipUnclaimed(this.#taken());
		// A time start nobody took is left unanswered, as the Rust `release_queued` ends it.
		for (const pending of this.#queue.splice(0)) {
			if (pending.exclusive) this.#finish(pending);
			else this.#settle(pending);
		}
		this.#track.idle();
		this.#servingChanged.update((revision) => revision + 1);
	}

	/**
	 * The next queued fill, or `undefined` once the track closes with none queued or `closed`, the
	 * asking handle's, is set.
	 */
	async next(closed: Signal<boolean>): Promise<Pending | undefined> {
		for (;;) {
			if (closed.peek()) return undefined;
			const pending = this.#queue.shift();
			if (pending) {
				pending.queued = false;
				return pending;
			}
			if (this.#track.closed()) return undefined;
			await Signal.race(this.#queued, this.#track.released, closed);
		}
	}

	// Withdraw what no reader reads any more for good, and `pending` once that is all of it.
	#judge(pending: Pending): void {
		if (pending.done) return;
		const owed = pending.owed();
		const withdrawn: Run[] = [];
		for (const gap of pending.unresolved()) {
			for (const run of runGaps(owed, gap.start, gap.end)) {
				insertRun(pending.withdrawn, run.start, run.end);
				withdrawn.push(run);
			}
		}
		this.#settled(pending, withdrawn);
		if (owed.length > 0) {
			pending.bump();
			return;
		}
		this.#finish(pending);
	}

	// Record `[start, end)` of `pending` answered.
	#resolve(pending: Pending, start: bigint, end: bigint): void {
		const unresolved = pending.unresolved(start, end);
		if (unresolved.length === 0) return;
		for (const run of unresolved) insertRun(pending.resolved, run.start, run.end);
		this.#settled(pending, unresolved);
		if (pending.unresolved().length === 0) this.#finish(pending);
		else pending.bump();
	}

	// Answer what `pending` still owes as dropped, then forget it. A flight's group exists, so its
	// drop says nothing of the track.
	#settle(pending: Pending): void {
		const owed = pending.owed();
		if (pending.flight !== undefined) {
			if (owed.length > 0) pending.flown ??= { kind: "dropped" };
		} else {
			if (pending.exclusive && owed.length > 0) pending.answer ??= { kind: "dropped" };
			for (const run of owed) this.#track.drop(run.start, run.end, pending);
		}
		this.#finish(pending);
	}

	// Forget `pending`: it owes nothing more.
	#finish(pending: Pending): void {
		if (pending.done) return;
		this.#settled(pending, pending.unresolved());
		pending.done = true;
		this.#pending.delete(pending);
		const starts = pending.exclusive ? this.#starts.get(pending.start) : undefined;
		if (starts?.delete(pending) && starts.size === 0) this.#starts.delete(pending.start);
		if (pending.queued) this.#queue.splice(this.#queue.indexOf(pending), 1);
		pending.bump();
	}

	#release(): void {
		this.#queue = [];
		for (const pending of this.#pending) this.#finish(pending);
		this.#live = [];
		this.#queued.update((revision) => revision + 1);
	}

	static {
		fillOps = {
			accept: (state, pending, key, info) => {
				if (pending.flight !== undefined) {
					if (key !== pending.start)
						throw new RangeError(`group ${key} is outside the flight of ${pending.start}`);
					if (pending.unresolved().length === 0) return undefined;
					const group = state.#track.flight(key, pending.flight, info);
					pending.flown = { kind: "flight", group };
					// Boarded before the handler writes a frame, so the copy is wanted from the start.
					for (const rider of pending.askers) (rider as Rider).board(group);
					state.#resolve(pending, key, key + 1n);
					return group;
				}
				if (key < pending.floor || key >= pending.end) {
					throw new RangeError(`group ${key} is outside the fill ${pending.floor}..${pending.end}`);
				}
				// A key below the start answers the start, so no other group starts from it through the
				// start.
				let answers = key;
				if (answers < pending.start) answers = pending.start;
				if (pending.resolved.some((run) => run.start <= answers && answers < run.end)) return undefined;
				// A copy missing its head is replaced from frame 0, as a bounded reader asked. Landing in
				// the cache answers it, as `arrived` records.
				const group = state.#track.holds(key) === true ? undefined : state.#track.accept(key, info);
				// A time start's fill is no live part, and a group below its key lands nowhere it owes.
				if (pending.exclusive && !pending.done) {
					// Below the time, it holds the group it names, created or cached, so its End stays known
					// once the cache lets it go.
					const answer = key < pending.start ? (group ?? state.#track.cached(key)) : undefined;
					pending.answer = { kind: "group", group: key, answer };
					state.#resolve(pending, pending.start, pending.end);
				}
				return group;
			},
			// Answer owed `key` from the cache if the track holds it whole, as an arrival would. Returns
			// whether it did.
			answerCached: (state, pending, key) => {
				// A flight is of a group the cached copy shed, so the cache never answers it.
				if (pending.flight !== undefined || state.#track.holds(key) !== true) return false;
				if (pending.exclusive) {
					pending.answer = { kind: "group", group: key };
					state.#resolve(pending, pending.start, pending.end);
				} else state.#resolve(pending, key, key + 1n);
				return true;
			},
			drop: (state, pending, start, end, skip) => {
				const owed = pending.owed(start, end);
				if (pending.flight !== undefined) {
					if (owed.length > 0) pending.flown ??= { kind: "dropped" };
					state.#resolve(pending, start, end);
					return;
				}
				if (pending.exclusive && owed.length > 0) pending.answer ??= { kind: "dropped" };
				for (const run of owed) {
					if (skip) state.#track.skipGroups(run.start, run.end);
					else state.#track.drop(run.start, run.end, pending);
				}
				state.#resolve(pending, start, end);
			},
			refuse: (state, pending, start, end, error) => {
				// A time start's refusal reaches its reader through the lookup, as the error its
				// reads fail with, not as a group given up.
				if (pending.flight !== undefined) {
					if (pending.unresolved(start, end).length > 0) pending.flown ??= { kind: "refused", error };
					state.#resolve(pending, start, end);
					return;
				}
				if (pending.exclusive) {
					if (pending.unresolved(start, end).length > 0) pending.answer ??= { kind: "refused", error };
					state.#resolve(pending, start, end);
					return;
				}
				state.#refuse(pending, start, end, error);
			},
			settle: (state, pending) => {
				// The last handler may have left while this fill was out, leaving no one to create what
				// it still owes: that is skipped with the rest left unproduced below the newest group,
				// as the handler's close would have, before the fill names what remains dropped.
				if (state.#handlers === 0) state.#track.skipUnclaimed(state.#taken(pending));
				state.#settle(pending);
			},
			name: (state) => state.#track.name,
			track: (state) => state.#track,
		};
	}
}

/** Groups within a wider run that a reader asked for individually. @internal */
export let askedAlone: (fill: FillGroups, start: bigint, end: bigint) => Run[];

/** The still-wanted runs of a fill, in ascending order. @internal */
export let wantedRuns: (fill: FillGroups) => Run[];
/** Whether the fill serves a private copy, even when it starts at frame zero. @internal */
export let isFlight: (fill: FillGroups) => boolean;
/**
 * Wait for a change to the groups or readers of a fill, which a lost {@link race} releases.
 * @internal
 */
export let fillChanged: (fill: FillGroups) => GetPromise<unknown>;
/**
 * What a time start's handler answered: the group containing the time, no group from the floor
 * through it, or a refusal saying nothing of where it falls. Mirrors the Rust `fill::TimeStart`.
 *
 * @internal
 */
export type TimeStart =
	/**
	 * The group containing the time, and the group that answered it below the time, held so where it
	 * ends is known once the cache lets it go.
	 */
	{ kind: "group"; group: bigint; answer?: GroupProducer } | { kind: "dropped" } | { kind: "refused"; error: Error };

/**
 * A reader's time start, from {@link FillState.timeStart}.
 *
 * @internal
 */
export interface Lookup {
	/** What its handler answered, undefined until it does, or when it closed unanswered. */
	answer(): TimeStart | undefined;
	/** Whether it is over: answered, or closed unanswered. */
	done(): boolean;
	/** Bumped as it changes. */
	readonly changed: Getter<number>;
	/** Stop waiting on it, withdrawing it once nobody does. */
	leave(): void;
}

// Constructs the public handles from within this module; assigned in their static blocks.
let makeGroups: (state: FillState, pending: Pending) => FillGroups;

/** Settle the owed part of an explicit skip, as Rust FillGroups::skip_groups does. @internal */
export let skipGroups: (fill: FillGroups, start: bigint, end: bigint) => void;
let makeRequests: (state: FillState, owners?: Set<Requests>) => Requests;

// The most urgent delivery priority among the readers waiting on `pending` now.
function priorityOf(pending: Pending): number {
	let priority: number | undefined;
	for (const asker of pending.askers) priority = Math.max(priority ?? asker.priority(), asker.priority());
	return priority ?? 0;
}

/**
 * A {@link Requests} handle on `state`, for a producer's `requests()`.
 *
 * @internal
 */
export function requestsOf(state: FillState, owners?: Set<Requests>): Requests {
	return makeRequests(state, owners);
}

/**
 * Serves the groups a track's readers miss: from {@link Producer.requests}. Mirrors the Rust
 * `track::Requests`.
 *
 * Most tracks never serve old content, so this lives on its own handle rather than the producer:
 * a publisher backed by storage opens one to serve groups its live cache no longer holds, or
 * never held. While at least one is open, a reader missing a run of groups queues a
 * {@link FillGroups} here; with none open, the miss is given up. {@link close} it once done, and keep
 * taking fills until then: a reader waits on its fill until it is answered or closed, so a handle
 * left open but unread stalls that reader.
 *
 * It is also the only way to create a group below the newest one, with {@link createGroup}, as a
 * store replaying history or an end-to-end copy does: the producer itself only appends.
 *
 * @public
 */
export class Requests {
	#state: FillState;
	#closed = new Signal(false);

	#owners?: Set<Requests>;

	private constructor(state: FillState, owners?: Set<Requests>) {
		this.#owners = owners;
		owners?.add(this);
		this.#state = state;
		state.addHandler();
	}

	static {
		makeRequests = (state, owners) => new Requests(state, owners);
	}

	/** The track's name, unique within its broadcast. */
	// fallow-ignore-next-line unused-class-member
	get name(): string {
		return fillOps.name(this.#state);
	}

	/**
	 * Wait until readers miss a run of groups, returning the {@link FillGroups} to serve, including
	 * the group containing a reader's time start that no cached group places (see
	 * {@link FillGroups.floor}). Resolves `undefined` once the track closes with nothing queued, or
	 * this handle closes, even while it waits. A track its broadcast keeps for its history once
	 * released counts as closed only once the last handle or the broadcast closes, so a handler
	 * keeps serving the groups below where it was cut until then.
	 */
	async requestedFill(): Promise<FillGroups | undefined> {
		const pending = await this.#state.next(this.#closed);
		if (!pending) return undefined;
		return makeGroups(this.#state, pending);
	}

	/**
	 * Create a group whose first frame is `frame`: the group starts at its timestamp, its key on the
	 * track, converted as {@link Producer.appendGroup} converts it. Unlike that, it may start below
	 * the newest group. Mirrors the Rust `Requests::create_group`.
	 *
	 * It says nothing about the keys around it. A key below it the track's own publisher never
	 * produced stays owed while a handle lives, since that handle may still create it: an ordered
	 * reader waits on it, locally or through a relay. Once the last handle closes, every such key is
	 * skipped, except those a fill already handed out still answers. A key already skipped throws
	 * {@link Skipped}, and the reserved key 2^64-1 a `RangeError`. Spans never overlap, so a
	 * timestamp that doesn't match the track, at or below a lower group's latest frame or inside its
	 * finished span, or at or past a higher group's start throws {@link TimestampMismatch}, before
	 * any group exists.
	 *
	 * A key another group holds is replaced: the new group takes the slot, and readers already
	 * draining the old one keep it. The same broadcast, track, and group key always name the same
	 * content, and nothing checks it, as with {@link Producer.appendGroup}.
	 *
	 * It throws once the track is released, even while this handle still answers fills of its history.
	 */
	createGroup(frame: Frame): GroupProducer {
		this.#open();
		return fillOps.track(this.#state).createGroup(frame);
	}

	/** Create a metadata group without skipping earlier history, as {@link createGroup} does for payload. */
	createHeader(info: FrameInfo): GroupProducer {
		this.#open();
		return fillOps.track(this.#state).createHeader(info);
	}

	/**
	 * {@link createGroup} with its first frame streamed: the group exists once this returns, and
	 * {@link FrameProducer.finish} hands it back to write the rest. Mirrors the Rust `create_frame`.
	 */
	createFrame(info: FrameInfo): FrameProducer {
		this.#open();
		return fillOps.track(this.#state).createFrame(info);
	}

	/**
	 * Record that the publisher does not have `[start, end)`, at any key: a reader waiting on one
	 * moves past it as not found, the declared end does not wait for them, and a relay serving this
	 * track forwards the drop. Unlike a skip it is not permanent: a group created there later is
	 * served, but only to a reader that has not yet moved past it. A reader the drop already
	 * settled, here or through a relay, never sees it: the same broadcast, track, and group key
	 * always name the same content, so a publisher that re-creates a group it dropped breaks that
	 * for its own broadcast alone. For a producer that knows a group existed but cannot produce it,
	 * such as a replay whose copy was pruned; one that never will produce it says so with
	 * {@link skipGroups}. Once the track declared its end, naming any key at or past it throws and
	 * records nothing. Mirrors the Rust
	 * `Requests::drop_groups`.
	 */
	dropGroups(start: bigint, end: bigint): void {
		checkKey(start);
		checkEnd(end);
		this.#open();
		fillOps.track(this.#state).dropGroups(start, end);
	}

	/**
	 * Declare that the track will never hold `[start, end)`, at any key. A fresh skip is protected
	 * through the publisher's finite Max Age, then up to 1,024 retired skip runs are retained. Once
	 * both indexes forget it, creating a group there may succeed again. A group that finished here
	 * keeps what it is, since it was produced after all; one still arriving, or aborted, ends for
	 * good, as `GroupProducer.skip` ends one. Keep a sufficiently long history handler authoritative
	 * for retired read verdicts and preserve skipped keys across replay. Mirrors the Rust
	 * `Requests::skip_groups`.
	 */
	skipGroups(start: bigint, end: bigint): void {
		checkKey(start);
		checkEnd(end);
		this.#open();
		fillOps.track(this.#state).skipGroups(start, end);
	}

	// Refuse a write through a closed handle: the close already skipped what it left unproduced.
	#open(): void {
		if (this.#closed.peek()) throw new Error("requests handle is closed");
	}

	/**
	 * Stop serving. The last handle closing skips every key below the newest group the track's own
	 * publisher never produced, since no handle is left to create it, except those a fill already
	 * handed out still answers; then it names every miss still queued dropped, so its readers stop
	 * waiting. A fill already handed out keeps its own handle, except on a released track, whose
	 * history ends with the last handle, every fill handed out with it. Idempotent.
	 */
	close(): void {
		if (this.#closed.peek()) return;
		this.#closed.set(true);
		this.#owners?.delete(this);
		this.#state.removeHandler();
	}

	/** Close the handler, as {@link close} does, at the end of a `using` block. */
	[Symbol.dispose](): void {
		this.close();
	}
}

/**
 * A run of groups readers miss, from {@link Requests.requestedFill}: `start` up to the exclusive
 * `end`. Mirrors the Rust `track::FillGroups`. A reader's time start that no cached group places
 * asks for the group containing that time as a fill one key wide, from the time, whose first group
 * may start below it: see {@link floor}.
 *
 * Its {@link priority} and {@link order} follow its readers as they change, so
 * read them as each group is served. Call {@link accept} for each group the source has, writing
 * its frames into the returned producer, and {@link dropGroups} for those it does not. Readers
 * that leave, or narrow their ranges past a group, stop wanting it: serve {@link wanted} until it
 * is `undefined`, which {@link wantedChanged} waits on. {@link close} the fill once done; closing
 * names whatever is still wanted dropped rather than leaving its readers waiting.
 *
 * Groups keep their key, so an accepted group should hold the frames, payloads, and
 * boundaries it had when it was first published: a fill replays the track, never a new version.
 *
 * @public
 */
export class FillGroups {
	/** The first group to fill. */
	readonly start: bigint;
	/** The exclusive end group. */
	readonly end: bigint;
	/**
	 * The oldest group the first group may start at: {@link start}, unless that is a reader's time
	 * start no cached group places. Then the first group is the one containing that time: the group
	 * starting at it, or else the newest one starting before it, at or after the floor; once that
	 * group ends whole at or before the time, the reader starts past it, at its End. A handler
	 * knowing its groups only by key serves that key as any other; one that can tell which group
	 * holds the time, as from an index, may {@link accept} that group instead, or
	 * {@link dropGroups} the key when none does. The reader starts where the answer says, never
	 * where the cached groups happen to say: a drop, or the fill closed unanswered, says no group
	 * starts from the floor through the time, so it starts at the group just below the floor (at its
	 * End once the time is past that group's span), or past the time when the floor is 0. A
	 * {@link refuseGroups refusal} fails the reader with its error until its ranges change.
	 */
	readonly floor: bigint;

	#state: FillState;
	#pending: Pending;
	// The value `wantedChanged` last returned, or unset before it returned any.
	#prev?: { wanted: bigint | undefined };

	private constructor(state: FillState, pending: Pending) {
		this.#state = state;
		this.#pending = pending;
		this.start = pending.start;
		this.end = pending.end;
		this.floor = pending.floor;
	}

	static {
		makeGroups = (state, pending) => new FillGroups(state, pending);
		skipGroups = (fill, start, end) => fillOps.drop(fill.#state, fill.#pending, start, end, true);
		wantedRuns = (fill) => fill.#pending.owed();
		askedAlone = (fill, start, end) => {
			const alone: Run[] = [];
			if (end > start + 1n) {
				for (const keys of fill.#pending.alone.values()) {
					for (const run of keys) insertRun(alone, max(start, run.start), min(end, run.end));
				}
			}
			return alone;
		};
		isFlight = (fill) => fill.#pending.flight !== undefined;
		fillChanged = (fill) => Signal.race(fill.#pending.revision);
	}

	/** The most urgent delivery priority among the readers waiting on it now. */
	get priority(): number {
		return priorityOf(this.#pending);
	}

	/** Which end to fill first now: `"descending"`, newest first, if any reader asks it. */
	get order(): Order {
		for (const asker of this.#pending.askers) if (asker.order() === "descending") return "descending";
		return this.#pending.askers.size > 0 ? "ascending" : "descending";
	}

	/**
	 * The widest live max delay among the subscriptions waiting on this fill, or `null` for
	 * history or unlimited live readers.
	 *
	 * - `null` means a waiting subscription includes a history or unlimited live range (including
	 *   a multi-range subscription carrying a history range elsewhere, since the value is
	 *   aggregated per subscription), or no reader remains.
	 * - The value can widen while the fill is open as new readers join or update their ranges, so
	 *   handlers should re-read it while serving groups.
	 * - Handlers rejecting stale groups must call {@link refuseGroups}, never {@link dropGroups}
	 *   (which marks the groups lost on the track and would hide them from later history readers).
	 */
	get maxDelay(): Duration | null {
		let widest: number | undefined;
		for (const asker of this.#pending.askers) {
			const maxAge = asker.maxAge?.();
			if (maxAge === undefined) return null;
			widest = Math.max(widest ?? 0, maxAge);
		}
		return widest === undefined ? null : Duration.millis(widest);
	}

	/** Whether a reader still waits for group `key` from this fill. Once false, it stays false. */
	isWanted(key: bigint): boolean {
		checkKey(key);
		return this.#pending.owed(key, key + 1n).length > 0;
	}

	/**
	 * The next group still owed in the fill's {@link order}: a reader still reads it, it was
	 * neither answered nor delivered live since it was asked, and the track does not hold it whole.
	 * `undefined` once none is, so stop serving the fill.
	 */
	wanted(): bigint | undefined {
		for (;;) {
			const owed = this.#pending.owed();
			if (owed.length === 0) return undefined;
			const key = this.order === "ascending" ? owed[0].start : (owed.at(-1) as Run).end - 1n;
			// A time start asked once its group already landed, which no arrival answers, is answered by
			// the cache, not the source, as the Rust `FillGroups::wanted` does.
			if (!fillOps.answerCached(this.#state, this.#pending, key)) return key;
		}
	}

	/**
	 * {@link wanted} once it differs from what this handle last returned: at once on the first
	 * call, then on each change. So `for (let at = await fill.wantedChanged(); at !== undefined;
	 * at = await fill.wantedChanged())` serves each group as it becomes owed, and ends once the
	 * fill is answered or withdrawn.
	 */
	async wantedChanged(): Promise<bigint | undefined> {
		for (;;) {
			const wanted = this.wanted();
			if (!this.#prev || this.#prev.wanted !== wanted) {
				this.#prev = { wanted };
				return wanted;
			}
			await this.#pending.revision.changed();
		}
	}

	/** Resolves once no reader waits for group `key` from this fill, so stop serving it. */
	async unwanted(key: bigint): Promise<void> {
		checkKey(key);
		while (this.isWanted(key)) await this.#pending.revision.changed();
	}

	/** The first frame to write for `key`, zero unless a reader resumes within the start group. */
	frameStart(key: bigint): number {
		return key === this.start ? (this.#pending.flight ?? 0) : 0;
	}

	/**
	 * Return a producer for `key`. Write from {@link frameStart} for `key`, skipping earlier frames.
	 * `info` commits the track's {@link Info} if it has none yet.
	 *
	 * Normally the group enters the cache and reaches live subscriptions covering it. A key from
	 * {@link floor} through the start answers the start. A request for a whole group replaces a
	 * cached copy missing its first frames.
	 *
	 * A reader that fell behind the cached copy gets a private copy instead. It ends once its last
	 * reader leaves, which a write then reports by throwing.
	 *
	 * Returns `undefined` if the group was already answered or cached whole. Throws a `RangeError`
	 * outside the fill, and an error if the track is closed.
	 *
	 * A group is named by its frame 0's timestamp, so on a timed track writing frame 0 at any other
	 * time throws `TimestampMismatch`.
	 */
	accept(start: bigint, info?: Info): GroupProducer | undefined {
		checkKey(start);
		const group = fillOps.accept(this.#state, this.#pending, start, info);
		if (group) hooks.keyGroup(group);
		return group;
	}

	/**
	 * Name `[start, end)` as never to be delivered: the source does not have them. Readers stop
	 * waiting for them, and the track records them so nobody asks again. Only the groups a reader
	 * still reads count; the rest of the fill was never owed.
	 */
	dropGroups(start: bigint, end: bigint): void {
		checkKey(start);
		checkEnd(end);
		fillOps.drop(this.#state, this.#pending, start, end);
	}

	/**
	 * Refuse `[start, end)` with `error` without saying the source lost them, as when serving them
	 * failed for now. The readers waiting now stop waiting and get `error`; a later reader asks
	 * again.
	 */
	refuseGroups(start: bigint, end: bigint, error: Error): void {
		checkKey(start);
		checkEnd(end);
		fillOps.refuse(this.#state, this.#pending, start, end, error);
	}

	/** Done serving: whatever a reader still wants is named dropped. Idempotent. */
	close(): void {
		fillOps.settle(this.#state, this.#pending);
	}

	/** Closes the fill; see {@link close}. */
	[Symbol.dispose](): void {
		this.close();
	}
}
