import { Duration, type Instant } from "@moq/clock";
import { NO_MAX_DELAY } from "./internal.ts";
import { max, min } from "./util/key.ts";
import { Sorted } from "./util/sorted.ts";

const compare = (a: bigint, b: bigint): number => (a < b ? -1 : a > b ? 1 : 0);

/**
 * How long a subscriber waits for a group stream it cannot account for once the publisher
 * has ended the subscription.
 *
 * A group reset before its header arrived leaves no trace, and QUIC does not order streams,
 * so a stream opened before the end can still be in flight after it. This bounds the wait on
 * IETF, and on moq-lite when the subscription has no budget to bound it with.
 */
export const GRACE = Duration.millis(1000);

/**
 * The grace for a staleness budget of `maxDelay`: how long it was willing to wait for a late group
 * anyway, or {@link GRACE} for zero or no limit, so a wire that never names a start still gives
 * every gap up in finite time. Mirrors the Rust `ledger::grace`.
 */
export function grace(maxDelay: Duration): Duration {
	return maxDelay.isZero() || maxDelay.ge(UNLIMITED) ? GRACE : maxDelay;
}

// A budget of `NO_MAX_DELAY` milliseconds, which is no limit.
const UNLIMITED = Duration.millis(NO_MAX_DELAY);

/**
 * Maximum number of disjoint runs retained in a single {@link Ledger}, bounding memory even
 * when no grace expires gaps. Past it, a ledger folds its oldest gap, and a proven one forgets
 * its lowest run (see {@link Ledger.forgotten}).
 */
export const MAX_RUNS = 4096;

// A run of accounted keys `[start, end)`, and when the gap below it opened, which is
// when its missing groups became late.
type Run = { start: bigint; end: bigint; since: Instant };

/**
 * The keys a feed has accounted for, and how long each gap between them is waited for.
 *
 * A subscription's `Tail` and a track's record of live arrivals both keep one, so they
 * give up on a missing group by the same rule. Mirrors the Rust `Ledger`.
 *
 * @internal
 */
export class Ledger {
	// Disjoint, sorted, non-adjacent runs of accounted keys. A gap older than the grace
	// can no longer be waited for, so it folds into the runs around it, which bounds this by
	// the gaps opened within the grace rather than every gap ever seen. A fold is final: a
	// later, longer grace or a lowered floor cannot reopen it.
	#runs = new Sorted<bigint, Run>((run) => run.start, compare);
	// Demand can restart a gap below an older one. Index ages separately so expiring
	// one gap never scans all the younger ones. Both indexes own exactly the same runs.
	#ages = new Sorted<Run, Run>(
		(run) => run,
		(a, b) => a.since.cmp(b.since) || compare(a.start, b.start),
	);
	#last?: Run;
	// Exclude the leading gap, which has no lower run to fold into.
	#next?: Run;
	#maxRuns: number;
	// Lite-07: the publisher names every start, so a gap is never given up on. Folding one would
	// claim groups were accounted for that never were.
	#proven: boolean;
	// Below this, a proven ledger forgot runs to stay within its cap.
	#forgotten: bigint | undefined;
	// The lowest key ever accounted for, which a forgotten run never raises: where a feed that
	// declared no start began.
	#lowest: bigint | undefined;

	constructor(options: { maxRuns?: number; proven?: boolean } = {}) {
		this.#maxRuns = options.maxRuns ?? MAX_RUNS;
		this.#proven = options.proven ?? false;
	}

	/**
	 * The exclusive end of the runs a proven ledger forgot, undefined while it forgot none: a key
	 * below it that the ledger does not cover may have been accounted for. Mirrors the Rust
	 * `Ledger::forgotten`.
	 */
	get forgotten(): bigint | undefined {
		return this.#forgotten;
	}

	/** Make this a proven ledger from now on, keeping what it accounted for. Mirrors the Rust `Ledger::prove`. */
	prove(): void {
		this.#proven = true;
	}

	/** The lowest key ever accounted for, even one since forgotten. Mirrors the Rust `Ledger::lowest`. */
	lowest(): bigint | undefined {
		return this.#lowest;
	}

	/** How many disjoint runs the ledger holds. */
	get size(): number {
		return this.#runs.size;
	}

	#insert(run: Run): void {
		this.#runs.insert(run);
		this.#ages.insert(run);
	}

	#remove(run: Run): void {
		this.#runs.delete(run.start);
		this.#ages.delete(run);
	}

	#nextExpiry(): void {
		const oldest = this.#ages.first();
		this.#next = oldest && oldest === this.#runs.first() ? this.#ages.higher(oldest) : oldest;
	}

	/** Record keys `[start, end)` as accounted for. Gaps fold only on {@link expire}. */
	account(start: bigint, end: bigint, at: Instant): void {
		if (start >= end) return;
		this.#lowest = this.#lowest === undefined ? start : min(this.#lowest, start);

		// An in-order feed extends the last run in place, the usual case for every arrival.
		const last = this.#last;
		if (last && last.start <= start && start <= last.end) {
			last.end = max(last.end, end);
			return;
		}

		const lower = this.#runs.floor(start);
		const below = lower && lower.end >= start ? lower : undefined;
		if (below && end <= below.end) return;

		// Splitting a gap inherits its age; only an arrival past all runs opens a new one.
		const run = below ?? { start, end, since: this.#runs.ceil(start)?.since ?? at };
		run.end = max(run.end, end);
		let next = this.#runs.ceil(start);
		if (next === below) next = this.#runs.higher(start);
		while (next && next.start <= run.end) {
			run.end = max(run.end, next.end);
			this.#remove(next);
			next = this.#runs.higher(next.start);
		}
		if (!below) this.#insert(run);
		if (!next) this.#last = run;
		this.#nextExpiry();
		while (this.#runs.size > this.#maxRuns && this.#giveUpOldest()) {}
	}

	/**
	 * {@link account} keys `[start, end)`, of which only those from `began` on may mark where the
	 * feed began ({@link lowest}): those under it are keys under the feed's start that its publisher
	 * accounted for. Mirrors the Rust `Ledger::account_under`.
	 */
	accountUnder(start: bigint, end: bigint, began: bigint, at: Instant): void {
		const lowest = this.#lowest;
		this.account(start, end, at);
		const from = max(began, start);
		this.#lowest = from < end ? (lowest === undefined ? from : min(lowest, from)) : lowest;
	}

	// Shed one run to bound the ledger, returning whether it did: fold the oldest gap, or on a
	// proven ledger, which never gives up on a gap, forget the lowest run, claiming less than it
	// was told rather than more.
	#giveUpOldest(): boolean {
		if (!this.#proven) return this.foldOldest() !== undefined;
		if (this.#runs.size < 2) return false;
		const lowest = this.#runs.first();
		if (!lowest) return false;
		this.#remove(lowest);
		if (this.#last === lowest) this.#last = undefined;
		this.#forgotten = this.#forgotten === undefined ? lowest.end : max(this.#forgotten, lowest.end);
		this.#nextExpiry();
		return true;
	}

	/**
	 * Fold the oldest gap into the runs around it however young, returning the keys it held;
	 * undefined with no gap to fold, or on a proven ledger.
	 */
	foldOldest(): { start: bigint; end: bigint } | undefined {
		if (this.#proven) return undefined;
		const run = this.#next;
		if (!run) return undefined;
		const below = this.#runs.lower(run.start);
		if (!below) throw new Error("an expiring gap must have a lower run");
		const gap = { start: below.end, end: run.start };
		below.end = run.end;
		this.#remove(run);
		if (this.#last === run) this.#last = below;
		this.#nextExpiry();
		return gap;
	}

	/** Fold every gap at least `grace` old into the runs around it. */
	expire(at: Instant, grace: Duration | undefined): void {
		// No grace, or a proven ledger: a gap is waited for until something accounts for it.
		if (grace === undefined || this.#proven) return;
		while (this.#next && at.since(this.#next.since).ge(grace)) {
			this.foldOldest();
		}
	}

	/** Whether a gap separates two runs, so {@link expire} has anything to fold. */
	hasGaps(): boolean {
		return this.#runs.size > 1;
	}

	/** The lowest key accounted for. */
	first(): bigint | undefined {
		return this.#runs.first()?.start;
	}

	/** The exclusive end of the highest run starting at or below `key`. */
	endBelow(key: bigint): bigint | undefined {
		return this.#runs.floor(key)?.end;
	}

	/** Whether every key in `[start, end)` is accounted for. */
	covers(start: bigint, end: bigint): boolean {
		if (start >= end) return true;
		// Runs merge on insert, so one run covers the span or none does.
		const run = this.#runs.floor(start);
		return run !== undefined && end <= run.end;
	}

	/**
	 * The gaps within `[start, end)`, each with when a later arrival opened it: none for the one
	 * past the last run, which nothing has opened yet.
	 */
	gaps(start: bigint, end: bigint): { start: bigint; end: bigint; since?: Instant }[] {
		const gaps: { start: bigint; end: bigint; since?: Instant }[] = [];
		let below = start;
		const lower = this.#runs.floor(start);
		for (const run of this.#runs.from(lower?.start ?? start)) {
			if (below >= end) return gaps;
			if (run.end <= below) continue;
			if (below < run.start) gaps.push({ start: below, end: min(run.start, end), since: run.since });
			below = run.end;
		}
		if (below < end) gaps.push({ start: below, end });
		return gaps;
	}

	/** The runs of `[start, end)` accounted for. */
	accounted(start: bigint, end: bigint): { start: bigint; end: bigint }[] {
		if (start >= end) return [];
		const runs: { start: bigint; end: bigint }[] = [];
		const lower = this.#runs.floor(start);
		for (const run of this.#runs.from(lower?.start ?? start)) {
			if (run.start >= end) break;
			if (run.end > start) runs.push({ start: max(run.start, start), end: min(run.end, end) });
		}
		return runs;
	}

	/** Restart the age of every gap reaching into `[start, end)`, which the demand newly asks for. */
	demand(start: bigint, end: bigint, at: Instant): void {
		if (start >= end) return;
		const lower = this.#runs.floor(start);
		let below = lower?.end ?? 0n;
		for (const run of this.#runs.from(start)) {
			if (below >= end) break;
			if (start < run.start) {
				this.#ages.delete(run);
				run.since = at;
				this.#ages.insert(run);
			}
			below = run.end;
		}
		this.#nextExpiry();
	}
}
