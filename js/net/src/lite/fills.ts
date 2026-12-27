// Fills a copy asks of its upstream through a subscription: lite-07's own, or before it, one of its
// own per run. Mirrors the Rust `lite/subscriber/fills.rs`.

import { type Instant, now, sleepUntil } from "@moq/clock";
import { type GetPromise, type Getter, race, Signal } from "@moq/signals";
import { NotFound } from "../error.ts";
import { fillChanged, wantedRuns } from "../fill.ts";
import {
	cutRun,
	hooks,
	insertRun,
	mergeRuns,
	type Run,
	removeRun,
	runGaps,
	runsFrom,
	subtractRuns,
} from "../internal.ts";
import { GRACE } from "../ledger.ts";
import type { Tail } from "../tail.ts";
import type * as track from "../track.ts";
import { max, min } from "../util/key.ts";
import { hasRanges, type Version } from "./version.ts";

/** The lowest priority, which any fill's outranks. */
const NO_PRIORITY = -128;

/**
 * The most recoveries out at once for groups a publisher gave up, whose number it chooses. More
 * than one, so a slow recovery does not hold up the groups dropped after it.
 */
export const MAX_DROPPED = 4;

/**
 * Why the subscription that asked for groups will not deliver them, and the error a reader asking
 * for them gets. Mirrors the Rust `Refusal`.
 *
 * - `lost`: the source can never have them, past the track's end, which the track records so no
 *   reader asks again.
 * - `stale`: judged stale under a budget (a SUBSCRIBE_OLD, or any drop before lite-07).
 * - `scoped`: a lite-07 SUBSCRIBE_DROP, the subscription's alone.
 * - `passing`: not delivered on this subscription, which says nothing of the source.
 *
 * A fill that asked for `stale` or `scoped` groups is recovered once, since another request may
 * still get them. Anything but `lost` answers only the fills owing them now. A SUBSCRIBE_SKIP's
 * groups are `passing`: the skip the track records answers the fills owing them first.
 */
export interface Refusal {
	kind: "lost" | "stale" | "scoped" | "passing";
	error: Error;
}

/** Groups a subscription refused, and why. */
export interface Refused extends Run {
	refusal: Refusal;
}

/** The source does not have the groups, as past the track's end: lost, so the track records it. */
export function dropped(error: Error): Refusal {
	return { kind: "lost", error };
}

/** Not delivered on this subscription, which says nothing of the source. */
export function passing(error: Error): Refusal {
	return { kind: "passing", error };
}

/** Judged stale, so an asked fill is recovered once. */
export function stale(error: Error): Refusal {
	return { kind: "stale", error };
}

/** Dropped by a lite-07 subscription alone, so an asked fill is recovered once. */
export function scoped(error: Error): Refusal {
	return { kind: "scoped", error };
}

/** `runs` with `[start, end)` refused by `refusal` instead, so a repeated refusal costs nothing. */
export function refuseRun(runs: readonly Refused[], start: bigint, end: bigint, refusal: Refusal): Refused[] {
	if (start >= end) return [...runs];
	const refused = [...runs];
	cutRun(refused, start, end);
	refused.splice(runsFrom(refused, start), 0, { start, end, refusal });
	return refused;
}

/** Groups left for a recovery's fallback verdict. */
export function recoveryGaps(tail: Tail, refused: readonly Refused[], start: bigint, end: bigint): Run[] {
	// A proven tail can forget a run whose refusal a fill has already taken.
	return subtractRuns(runGaps(tail.accounted(start, end), start, end), refused);
}

/**
 * A subscription asking again, for groups another one dropped as stale or
 * already delivered, which a fill still owes: what the subscriber opens for a {@link RangeFills}.
 */
export interface RecoveryHandle {
	/** The groups it still asks for: before lite-07, only up to the group it starts at. */
	groups(): Run;
	/** Resolves once it is over, with the groups it refused. */
	done: Promise<Refused[]>;
	/**
	 * The groups it refused since the last call, each handed over once, which answer the fills
	 * owing them before it is over. Its {@link done} resolves with only those never taken.
	 */
	takeRefused(): Refused[];
	/** Bumped each time it refuses more. */
	readonly changed: Getter<number>;
	/** Bumped as its streams arrive and finish, which {@link reading} reports. */
	readonly readingChanged: Getter<unknown>;
	/** Whether a stream of it is still being read, which cancelling would cut. */
	reading(): boolean;
	/** Stop asking: what is left is refused. */
	cancel(): void;
}

class Recovery {
	readonly handle: RecoveryHandle;
	/** Whether it counts against {@link MAX_DROPPED}. */
	readonly capped: boolean;
	/** Budget of a retry, undefined on the first attempt. */
	readonly retriedAt: number | null | undefined;
	refused?: Refused[];
	// The groups it refused and handed over, which it no longer covers, so a later request for
	// them asks again rather than waiting on its other streams.
	readonly released: Run[] = [];

	// `ended` is called once it is over, so a wait need not hold a reaction on `done`.
	constructor(handle: RecoveryHandle, capped: boolean, retriedAt: number | null | undefined, ended: () => void) {
		this.handle = handle;
		this.capped = capped;
		this.retriedAt = retriedAt;
		void handle.done.then((refused) => {
			this.refused = refused;
			ended();
		});
	}

	get groups(): Run {
		return this.handle.groups();
	}
}

/** What a lite-07 copy's held fills ask of its upstream subscription, beside the demand. */
export interface FillAsk {
	/** The groups to ask for, empty when no fill is held. */
	groups: Run[];
	/** The most urgent priority a held fill asks with, which the subscription takes if higher. */
	priority: number;
	/** Oldest first, unless a held fill reads newest first. */
	order: track.Order;
	/** The widest finite max delay, or null when any held fill is history or unlimited. */
	maxDelay?: number | null;
}

function widest(a: FillAsk["maxDelay"], b: FillAsk["maxDelay"]): FillAsk["maxDelay"] {
	if (a === undefined) return b;
	if (b === undefined) return a;
	return a === null || b === null ? null : Math.max(a, b);
}

/**
 * Fills a lite-07 upstream serves through the copy's subscription: each held fill's next owed run
 * joins the subscription's ranges until its groups arrive or the publisher names them given up,
 * and the fill answers itself from the cache.
 *
 * A fill is judged against the subscription that asked for it alone. The track's arrivals still
 * account for a group an earlier subscription cut, which this one may still deliver, so only what
 * this subscription says it will not deliver (a SUBSCRIBE_DROP, or a range start past the range)
 * refuses a fill. A range start speaks only for its range: once the range retires, a later one
 * asking for the same groups may start lower. A group it drops as stale is officially dropped,
 * and one it already accounted for (delivered before and since evicted) it never sends again, so
 * a recovery asks for either on its own subscription. A finite recovery uses the widest budget of
 * the fills it covers, recomputed once for unresolved keys. At most {@link MAX_DROPPED}
 * for groups the publisher gave up are out at once, and the rest wait off the subscription. Any
 * other goes out at once.
 *
 * A group stays asked until its stream finishes, since narrowing the subscription under a stream
 * still arriving would reset it.
 *
 * Before lite-07 a subscription carries one range, so each run goes out on a recovery of its own
 * instead. Its publisher names no keys between two group starts (no GROUP_END or SUBSCRIBE_SKIP),
 * and the keys of a timed track are its media time, so asking a run key by key would cost a
 * round trip per microsecond. A SUBSCRIBE from the run's first key answers in one round trip
 * instead: its start is the first group at or past that key, and nothing below it is delivered.
 */
export class RangeFills {
	readonly #copy: track.Producer;
	// Each run goes on its own subscription before lite-07 or after the original feed ends.
	#perRun: boolean;
	readonly #recover: (groups: Run, priority: number, maxAge: number | null) => RecoveryHandle;
	#held: track.FillGroups[] = [];
	/** What the subscription asks for the fills now. */
	ask: FillAsk = { groups: [], priority: NO_PRIORITY, order: "ascending" };
	// Bumped on every input `poll` reads that no other signal reports.
	readonly #bumped = new Signal(0);
	// Asked groups no fill owes any more whose stream is still arriving, and how each ends.
	#reading = new Map<bigint, GetPromise<Error | null>>();
	// Asked groups no fill owes any more, already searched for streams still arriving.
	#draining: Run[] = [];
	// Groups the subscription said it will not deliver, and why.
	#refused: Refused[] = [];
	// Groups below where a fill's range starts, with the asked run that range carries, which stand
	// only while that range is live.
	#skipped: (Run & { asked: Run })[] = [];
	// Groups the subscription dropped, which a recovery has yet to ask for.
	#toRecover: Run[] = [];
	// Joined prefixes to check against fresh demand after readers see the verdict.
	#recheck: Run[] = [];
	// Those still owed, which a recovery has yet to ask for. Retried keys retain their bound.
	#retries: Run[] = [];
	// The declared skips found between runs the held fills owe.
	#parting: Run[] = [];
	// Groups a recovery asks for now, or is waited on to, which the subscription leaves out meanwhile.
	#recovering: Run[] = [];
	// Groups recovered once already, which a second stale drop refuses.
	#recovered: Run[] = [];
	#recoveries = new Set<Recovery>();
	#closed = false;

	/** The fills of `copy`, whose upstream speaks `version`, each recovery opened by `recover`. */
	constructor(
		copy: track.Producer,
		version: Version,
		recover: (groups: Run, priority: number, maxAge: number | null) => RecoveryHandle,
	) {
		this.#copy = copy;
		this.#perRun = !hasRanges(version);
		this.#recover = recover;
	}

	/** Whether no fill is held, asked for, or recovering. */
	isEmpty(): boolean {
		return this.#held.length === 0 && this.ask.groups.length === 0 && this.#recoveries.size === 0;
	}

	/** How many runs a {@link poll} covers, about. */
	get size(): number {
		return this.#held.length + this.ask.groups.length + this.#recovering.length + this.#refused.length;
	}

	/** Whether a recovery is still out. */
	get recovering(): boolean {
		return this.#recoveries.size > 0;
	}

	/** Close the feed's fill ranges, keeping held fills and their separate recoveries. */
	finishFeed(): void {
		if (this.#perRun) return;
		this.#perRun = true;
		this.ask = { groups: [], priority: NO_PRIORITY, order: "ascending" };
		this.#reading.clear();
		this.#draining = [];
		this.#skipped = [];
		this.#bump();
	}

	push(fill: track.FillGroups): void {
		this.#held.push(fill);
		this.#bump();
	}

	/**
	 * The subscription will not deliver `[start, end)`: a fill owing one is answered with `refusal`,
	 * or recovered once first when the refusal says another request may still get it.
	 */
	refuse(start: bigint, end: bigint, refusal: Refusal): void {
		// Only what a fill asked for: a fill asks for nothing the subscription dropped before it.
		for (const run of clip(this.ask.groups, start, end)) {
			if (refusal.kind === "stale" || refusal.kind === "scoped") {
				const done = clip(this.#recovered, run.start, run.end);
				for (const fresh of runGaps(done, run.start, run.end))
					insertRun(this.#toRecover, fresh.start, fresh.end);
				// Recovered once already: this drop stands for the fills owing it now, except where a
				// recovery still out asks for it, whose answer it waits on.
				for (const again of done)
					for (const stands of runGaps(this.#recovering, again.start, again.end))
						this.#setRefused(stands.start, stands.end, refusal);
				continue;
			}
			this.#setRefused(run.start, run.end, refusal);
		}
		this.#bump();
	}

	/**
	 * The subscription's range for the asked run `asked` starts past `[start, end)`, which it will
	 * not deliver while that range is live.
	 */
	skip(asked: Run, start: bigint, end: bigint): void {
		if (start >= end) return;
		this.#skipped = [...removeRun(this.#skipped, start, end), { start, end, asked: { ...asked } }].sort(byStart);
		this.#bump();
	}

	/**
	 * Settle each held fill against what the subscription refused, open a recovery for each run it
	 * will not deliver, and recompute what to ask. `tail` is the subscription's, and `read` whether
	 * anyone still reads the track. Returns whether the ask changed, or whether it {@link isEmpty}:
	 * a subscription holding its FIN for the fills waits on either.
	 *
	 * Each pass over the runs is linear in them, as a publisher chooses how many it makes.
	 */
	poll(tail: Tail, read: boolean): boolean {
		const empty = this.isEmpty();
		const asked: Run[] = [];
		const wants: Run[][] = [];
		for (const fill of this.#held) {
			const runs = wantedRuns(fill);
			wants.push(runs);
			const run = nextRun(fill, runs);
			if (run) insertRun(asked, run.start, run.end);
		}
		// Only the track can settle OLD against each reader's budget and end. A finite
		// start can also omit a prefix without a verdict. Retry once at the remaining readers’ bound for
		// outstanding keys, even when the original subscription is still draining.
		for (const gap of this.#recheck.splice(0))
			for (const run of clip(asked, gap.start, gap.end)) insertRun(this.#retries, run.start, run.end);
		// One that ended gives its place to what waits, so before any opens.
		for (const recovery of this.#recoveries) {
			if (recovery.refused) this.#recoveries.delete(recovery);
			for (const { start, end, refusal } of recovery.refused ?? recovery.handle.takeRefused()) {
				if (refusal.kind === "stale") {
					for (const gap of runGaps(recovery.released, start, end)) {
						const previous = recovery.retriedAt;
						const current = this.#maxAge(gap);
						if (previous === undefined || (previous !== null && (current === null || current > previous))) {
							insertRun(this.#recheck, gap.start, gap.end);
						} else {
							// The verdict only settles current readers. A later reader may be wider.
							for (const fill of this.#held) answer(refusal, fill, gap.start, gap.end);
						}
					}
				} else this.#setRefused(start, end, refusal);
				insertRun(recovery.released, start, end);
			}
		}
		this.#cover();
		// The groups the subscription already spent (accounted for, or forgot whether it did), which
		// it never sends again, are recovered on their own, as often as the cache evicts them before a
		// reader takes them: a key a reader is owed is never lost to the cache. Mirrors the Rust
		// `RangeFills::poll`.
		const evicted: Run[] = [];
		for (const run of this.#unrefused(subtractRuns(asked, this.#recovering))) {
			// One whose verdict the track forgot waits its turn among them, as the drops between it and the
			// next are asked with it: a long history forgets many at once.
			const given = mergeRuns(
				tail.droppedIn(run.start, run.end),
				hooks.unprovenOn(this.#copy, run.start, run.end).flatMap(({ start, end }) => tail.spent(start, end)),
			);
			for (const gone of given) insertRun(this.#toRecover, gone.start, gone.end);
			evicted.push(...subtractRuns(tail.spent(run.start, run.end), given));
		}
		// Answered while they waited, or their readers left.
		const wanted = mergeRuns(...wants);
		this.#toRecover = this.#acrossSkips(this.#toRecover.flatMap(({ start, end }) => clip(wanted, start, end)));
		this.#retries = this.#acrossSkips(this.#retries.flatMap(({ start, end }) => clip(wanted, start, end)));
		for (const run of this.#acrossSkips(evicted)) this.#recoverRun(run, false);
		for (const run of this.#admit(this.#retries)) this.#open(run, true, true);
		for (const run of this.#admit(this.#toRecover)) this.#recoverRun(run, true);
		// Rebuilt from those still out, so one ending leaves a later one's coverage of the same
		// groups intact.
		this.#cover();
		// A run's own subscription answers only below its start, so what lies past it is asked
		// again rather than counted recovered.
		if (this.#perRun) this.#recovered = [...this.#recovering];

		const ask: FillAsk = { groups: [], priority: NO_PRIORITY, order: "ascending" };
		// Every run a held fill still owes, recovered or not.
		const owes: Run[][] = [];
		const held: track.FillGroups[] = [];
		// Not asked of the subscription: a run being recovered waits on its own, and a group already
		// refused is answered once its fill reaches it.
		const waiting = this.avoid();
		for (const fill of this.#held) {
			for (;;) {
				const runs = wantedRuns(fill);
				const run = nextRun(fill, runs);
				if (!run) {
					fill.close();
					break;
				}
				// The run extends from the group owed first, which the subscription may have refused
				// already. Refusing the run answers it, so the loop moves on.
				const first = fill.order === "ascending" ? run.start : run.end - 1n;
				const refused = this.#refusal(first);
				if (refused) {
					answer(refused.refusal, fill, max(run.start, refused.start), min(run.end, refused.end));
					continue;
				}
				owes.push(runs);
				let wanted = false;
				for (const gap of runGaps(waiting, run.start, run.end)) {
					wanted = true;
					insertRun(ask.groups, gap.start, gap.end);
				}
				if (wanted) {
					ask.priority = Math.max(ask.priority, fill.priority);
					if (fill.order === "descending") ask.order = "descending";
					ask.maxDelay = widest(ask.maxDelay, fill.maxDelay?.asMillis() ?? null);
				}
				held.push(fill);
				break;
			}
		}
		this.#held = held;
		ask.groups = this.#acrossSkips(ask.groups);
		const owed = mergeRuns(...owes);

		// A refusal answers only the fills owing it now: trimmed to the groups a held fill still
		// covers, so a later request for the rest asks again, and a loss it named stays recorded on
		// the track alone.
		const covered: Run[] = [];
		for (const fill of held) if (fill.start < fill.end) insertRun(covered, fill.start, fill.end);
		const spanned = { start: covered.at(0)?.start ?? 0n, end: covered.at(-1)?.end ?? 0n };
		this.#parting = clip(this.#parting, spanned.start, spanned.end);
		this.#refused = this.#refused.flatMap((run) =>
			clip(covered, run.start, run.end).map((part) => ({ ...part, refusal: run.refusal })),
		);

		// Each run goes out on its own subscription, asked again by the next pass, which polls it.
		if (this.#perRun && ask.groups.length > 0) {
			for (const run of ask.groups) this.#recoverRun(run, false);
			return this.poll(tail, read) || this.isEmpty() !== empty;
		}

		// A recovery no held fill owes any group of is cancelled, once none of its streams is still
		// being read or nobody reads the track, and a group is recovered once for the fills owing it
		// now: a later request for it may recover it again.
		for (const recovery of this.#recoveries) {
			const { start, end } = recovery.groups;
			if (clip(owed, start, end).length > 0 || (read && recovery.handle.reading())) continue;
			recovery.handle.cancel();
			this.#recoveries.delete(recovery);
		}
		this.#cover();
		this.#recovered = this.#recovered.flatMap(({ start, end }) => clip(owed, start, end));

		// A run stays asked whole while a fill still owes any of it, so the subscription changes once
		// as a run is asked and once as it is done, and the streams of its answered groups keep
		// arriving. One no fill owes stays while any of its streams is still arriving and someone
		// reads the track, each group searched for once.
		for (const [key, closed] of this.#reading) if (closed.peek() !== undefined) this.#reading.delete(key);
		const groups = ask.groups.map((run) => ({ ...run }));
		const draining: Run[] = [];
		for (const run of this.ask.groups) {
			const wanted = clip(ask.groups, run.start, run.end).length > 0;
			// Adjacent asks merge. Track the answered part even while the rest stays wanted.
			const parts = read ? runGaps(ask.groups, run.start, run.end) : [];
			for (const part of parts) {
				for (const gap of runGaps(this.#draining, part.start, part.end)) {
					for (const key of hooks.arrivingIn(this.#copy, gap.start, gap.end)) {
						// Only watched until it ends, never taken over, so it is not held.
						const arriving = hooks.arrivingGroup(this.#copy, key);
						arriving?.release();
						if (arriving !== undefined) this.#reading.set(key, arriving.settled);
					}
				}
			}
			if (wanted || (read && [...this.#reading.keys()].some((key) => run.start <= key && key < run.end))) {
				insertRun(groups, run.start, run.end);
				for (const part of parts) draining.push(part);
			}
		}
		for (const key of this.#reading.keys()) if (!contains(draining, key)) this.#reading.delete(key);
		this.#draining = draining;
		// A run being recovered leaves the subscription, even out of a run kept whole: the subscription
		// dropped it for good, so asking it there again would never be answered.
		const remaining = subtractRuns(groups, this.#recovering);
		// A new live fill must not expire a history stream still arriving.
		if ([...this.#reading.keys()].some((key) => contains(remaining, key))) {
			ask.priority = Math.max(ask.priority, this.ask.priority);
			if (this.ask.order === "descending") ask.order = "descending";
			ask.maxDelay = widest(ask.maxDelay, this.ask.maxDelay);
		}
		ask.groups = remaining;
		if (
			ask.priority === this.ask.priority &&
			ask.order === this.ask.order &&
			ask.maxDelay === this.ask.maxDelay &&
			sameRuns(ask.groups, this.ask.groups)
		)
			return this.isEmpty() !== empty;
		this.ask = ask;
		return true;
	}

	/** Resolves once any input {@link poll} reads may have changed, whether `demand` reads among them. */
	changed(tail: Tail, demand: track.Demand): Promise<unknown> {
		if (this.#recheck.length > 0) return Promise.resolve();
		const wakes: unknown[] = [
			Signal.race(
				this.#bumped,
				tail.changed,
				demand.wanted,
				hooks.demandReleased(demand),
				...[...this.#recoveries].flatMap((recovery) => [
					recovery.handle.changed,
					recovery.handle.readingChanged,
				]),
			),
		];
		for (const fill of this.#held) wakes.push(fillChanged(fill));
		for (const closed of this.#reading.values()) wakes.push(closed);
		return race(wakes);
	}

	/** The copy closed: every held fill names what is left dropped, and every recovery stops. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		for (const fill of this.#held.splice(0)) fill.close();
		for (const recovery of this.#recoveries) recovery.handle.cancel();
		this.#recoveries.clear();
		this.#toRecover = [];
		this.#recheck = [];
		this.#retries = [];
		this.ask = { groups: [], priority: NO_PRIORITY, order: "ascending" };
		this.#bump();
	}

	/** Whether {@link close} was called. */
	get closed(): boolean {
		return this.#closed;
	}

	// Sorted `runs` with those only declared skips part joined into one, which one request answers:
	// history the publisher expired is as many runs as it had groups, too many to ask a few at a time.
	// The skips stay known while a held fill spans them, and a verdict the track's bounded record
	// already forgot parts nothing either: the answers to a long history push the first ones out.
	// Mirrors the Rust `RangeFills::across_skips`.
	#acrossSkips(runs: readonly Run[]): Run[] {
		const joined: Run[] = [];
		for (const run of runs) {
			const last = joined.at(-1);
			if (last && this.#skips(last.end, run.start)) last.end = run.end;
			else joined.push({ ...run });
		}
		return joined;
	}

	// Whether every key of `[start, end)` was declared skipped, or accounted for by a verdict the
	// track forgot, remembered if so.
	#skips(start: bigint, end: bigint): boolean {
		if (runGaps(this.#parting, start, end).length === 0) return true;
		const given = mergeRuns(
			hooks.skippedOn(this.#copy, start, end),
			hooks.unprovenOn(this.#copy, start, end),
			clip(this.#parting, start, end),
		);
		if (runGaps(given, start, end).length > 0) return false;
		insertRun(this.#parting, start, end);
		return true;
	}

	// Take from `waiting` the runs there are places for, the first a reader reaches first.
	#admit(waiting: Run[]): Run[] {
		let places = MAX_DROPPED;
		for (const recovery of this.#recoveries) if (recovery.capped) places--;
		if (places <= 0) return [];
		let order = this.ask.order;
		for (const fill of this.#held) if (fill.order === "descending") order = "descending";
		return order === "ascending" ? waiting.splice(0, places) : waiting.splice(-places).reverse();
	}

	// Ask for `run` again, counted recovered. Only the fills covering it contribute to its budget,
	// and history needs all of it.
	#recoverRun(run: Run, capped: boolean): void {
		insertRun(this.#recovered, run.start, run.end);
		this.#open(run, capped, false);
	}

	// The widest live bound covering `run`, or unlimited when any fill is history or unlimited.
	#maxAge(run: Run): number | null {
		let maxAge: number | undefined;
		for (const fill of this.#held) {
			if (fill.start >= run.end || fill.end <= run.start) continue;
			const age = fill.maxDelay?.asMillis();
			if (age === undefined) {
				return null;
			}
			maxAge = Math.max(maxAge ?? 0, age);
		}
		return maxAge ?? null;
	}

	#open(run: Run, capped: boolean, retry: boolean): void {
		let priority = this.ask.priority;
		for (const fill of this.#held) priority = Math.max(priority, fill.priority);
		const maxAge = this.#maxAge(run);
		this.#recoveries.add(
			new Recovery(this.#recover(run, priority, maxAge), capped, retry ? maxAge : undefined, () => this.#bump()),
		);
	}

	// The keys of `runs` neither the subscription nor a recovery said it will not deliver,
	// nor the subscriber's own range starts past: a refusal answers only its own keys, so a group
	// past a skipped run is still owed.
	#unrefused(runs: readonly Run[]): Run[] {
		return subtractRuns(subtractRuns(runs, this.#refused), this.#skipped);
	}

	// Why the subscription or a recovery will not deliver the run of groups from `first`, if it
	// said so.
	#refusal(first: bigint): Refused | undefined {
		const refused = this.#refused.find((run) => run.start <= first && first < run.end);
		if (refused) return refused;
		// The subscriber's own range starting past them says nothing of the source.
		const skipped = this.#skipped.find((run) => run.start <= first && first < run.end);
		if (!skipped) return undefined;
		return { start: skipped.start, end: skipped.end, refusal: passing(new NotFound(`group ${skipped.start}`)) };
	}

	// What the recoveries still out cover, each its groups less what it refused and handed over, and
	// what waits for one.
	#cover(): void {
		const covered = [...this.#recoveries].map(({ groups, released }) =>
			runGaps(released, groups.start, groups.end),
		);
		this.#recovering = mergeRuns(this.#recheck, this.#toRecover, this.#retries, ...covered);
	}

	#setRefused(start: bigint, end: bigint, refusal: Refusal): void {
		this.#refused = refuseRun(this.#refused, start, end, refusal);
	}

	/** The groups the ask leaves out on purpose: refused, or recovered on their own. */
	avoid(): Run[] {
		return mergeRuns(this.#recovering, this.#refused);
	}

	/**
	 * Asking for `asked` from now on, the runs the subscription carries, retires the range of each
	 * run not asked whole any more, and what its start skipped with it.
	 */
	retireSkipped(asked: readonly Run[]): void {
		this.#skipped = this.#skipped.filter((skipped) =>
			asked.some((run) => run.start === skipped.asked.start && run.end === skipped.asked.end),
		);
	}

	#bump(): void {
		this.#bumped.update((revision) => revision + 1);
	}
}

// The run of those `fill` owes that it owes first in its order, extending from the group it owes first.
function nextRun(fill: track.FillGroups, owed: readonly Run[]): Run | undefined {
	return fill.order === "ascending" ? owed[0] : owed.at(-1);
}

/**
 * TEMPORARY MIGRATION, delete at the next version cut, once no relay of the previous release is left:
 * how long a capped recovery may go without progress before what it still owes is refused. Mirrors
 * the Rust `Stall`.
 *
 * A relay of the previous release never answers the keys below the first group. A current one
 * answers them once its own upstream does, which may take longer than the grace behind a slow or
 * deep chain, so the grace restarts on every response and data stream instead of running from the
 * cap.
 */
export class Stall {
	#timer = new AbortController();
	#deadline!: Instant;
	// The tail's streams received and whether one is being read, when last seen.
	#seen: [number, boolean];
	/** Settles once the grace may have passed, to wake whoever polls it. */
	wake!: Promise<void>;

	/** Start the grace for a recovery reading `tail`. */
	constructor(tail: Tail) {
		this.#seen = [tail.streams, tail.reading];
		this.restart();
	}

	/** Restart the grace, as the publisher made progress. */
	restart(): void {
		this.#timer.abort();
		this.#timer = new AbortController();
		this.#deadline = now().saturatingAdd(GRACE);
		// Only a wake: whether the grace passed is read from the clock, so a timer that fired just
		// before a restart counts for nothing.
		this.wake = sleepUntil(this.#deadline, { signal: this.#timer.signal }).catch(() => undefined);
	}

	/** Whether the grace passed with no stream arriving, being read, or finishing. */
	poll(tail: Tail): boolean {
		const reading = tail.reading;
		if (reading || tail.streams !== this.#seen[0] || reading !== this.#seen[1]) {
			this.#seen = [tail.streams, reading];
			this.restart();
		}
		return now().ge(this.#deadline);
	}

	/** Stop the timer. */
	close(): void {
		this.#timer.abort();
	}
}

// Answer `[start, end)` of `fill`: a lost group is named dropped, and anything else is refused for
// now, recorded nowhere.
function answer(refusal: Refusal, fill: track.FillGroups, start: bigint, end: bigint): void {
	if (refusal.kind === "lost") fill.dropGroups(start, end);
	else fill.refuseGroups(start, end, refusal.error);
}

function contains(runs: readonly Run[], key: bigint): boolean {
	const run = runs[runsFrom(runs, key)];
	return run !== undefined && run.start <= key;
}

// The parts of sorted, disjoint `runs` inside `[start, end)`.
function clip(runs: readonly Run[], start: bigint, end: bigint): Run[] {
	const parts: Run[] = [];
	for (let i = runsFrom(runs, start); i < runs.length && runs[i].start < end; i++)
		parts.push({ start: max(runs[i].start, start), end: min(runs[i].end, end) });
	return parts;
}

function sameRuns(a: readonly Run[], b: readonly Run[]): boolean {
	return a.length === b.length && a.every((run, i) => run.start === b[i].start && run.end === b[i].end);
}

function byStart(a: Run, b: Run): number {
	return a.start < b.start ? -1 : a.start > b.start ? 1 : 0;
}
