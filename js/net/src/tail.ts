import { type Duration, type Instant, now, sleep } from "@moq/clock";
import { type GetPromise, type Getter, Signal } from "@moq/signals";
import { Runs } from "./drops.ts";
import { StreamCode } from "./error.ts";
import { type Run, runGaps } from "./internal.ts";
import { GRACE, Ledger, MAX_RUNS } from "./ledger.ts";
import { max, min, UNBOUNDED } from "./util/key.ts";

/** How a {@link Tail} measures its grace. */
export interface TailOptions {
	/**
	 * How long to wait for a group that cannot be accounted for, or `undefined` to wait until the
	 * wire accounts for it (lite-07, which names every start). Read each time it is needed.
	 */
	grace?: () => Duration | undefined;
	/** Lite-07: the publisher names every start, so the ledger never folds a gap (see {@link Tail.lost}). */
	proven?: boolean;
}

/**
 * What the publisher said of groups it will not deliver on a subscription. Final there, so saying
 * it again says nothing new, whatever max age an `old` names: the first one counts.
 */
export type Verdict = "skip" | "drop" | "old";

/**
 * How many runs of each {@link Verdict} a subscription remembers. Past it the one said
 * longest ago is forgotten rather than folded into another, since a fold would claim a verdict on
 * groups the publisher never named. A forgotten one is only judged again. Mirrors the Rust `tail::MAX_NAMED`.
 */
export const MAX_NAMED = 1024;

/** A group stream a {@link Tail} counts, from its header until it is read to its end. */
export interface Counted {
	/** Stop holding the end open for it: read to its end, or a drop accounted for its group. Idempotent. */
	done(): void;
	/** Stop holding the end open while it waits, unread, on a copy another stream delivers. Idempotent. */
	park(): void;
	/** Hold the end open again once it reads the group itself. Idempotent. */
	resume(): void;
	/**
	 * Settles once {@link Tail.drain} gave up on it: the subscription ended and it delivered nothing
	 * for the grace, as a stream whose reset the browser lost does. It stays counted
	 * until the reader ends it with {@link done}.
	 */
	readonly stalled: Promise<void>;
}

// Groups a verdict was given on, with when it was last added to.
interface SaidRun extends Run {
	said: number;
}

const sameSaid = (a: SaidRun, b: SaidRun) => a.said === b.said;

// A stream the end is held open for.
interface Held {
	// When it last delivered data.
	last: () => Instant;
	// When it began being held, since a resumed stream's wait on a copy is not its quiet time.
	since: Instant;
	// Given up on, so it is not watched again.
	stalled: boolean;
	stall: () => void;
}

/**
 * The group streams a subscription has received, so its end can wait for the ones still owed.
 *
 * A publisher ends a subscription before every group stream it opened has necessarily
 * arrived. This records which keys are accounted for (a stream's header arrived, or
 * the publisher dropped them) and how many streams are still being read, and {@link settle}
 * waits on them.
 *
 * A lost datagram is not owed: it leaves a hole that waits out the grace like a stream reset
 * before its header.
 *
 * @internal
 */
export class Tail {
	// The keys accounted for, whose gaps fold once the grace stops waiting for them.
	#ledger: Ledger;
	// Group streams whose header arrived, and those still being read and holding the end.
	#streams = 0;
	#active = 0;
	// The counted streams holding the end open, which a settle gives up on once they go quiet.
	#held = new Set<Held>();
	// The lowest group a stream's header named, which proves the group exists.
	#first: bigint | undefined;
	#changed = new Signal(0);
	#grace: () => Duration | undefined;
	// Verdicts for headers still in flight. Adjacent drops with the same code cost one run.
	#dropped = new Runs<Run & { code: StreamCode }>((a, b) => a.code === b.code);
	// The verdicts the publisher gave, so one repeated costs no reader anything. Kept apart by kind,
	// so one never erases that another was said.
	readonly #named = {
		skip: new Runs<SaidRun>(sameSaid),
		drop: new Runs<SaidRun>(sameSaid),
		old: new Runs<SaidRun>(sameSaid),
	};
	#nextSaid = 0;
	// Groups whose stream arrived and has not ended, read or waiting unread.
	readonly #carrying = new Set<bigint>();
	// Where a verdict may have been retired. The ledger still distinguishes spent keys from gaps.
	#retired?: Run;

	constructor(options: TailOptions = {}) {
		this.#grace = options.grace ?? (() => GRACE);
		this.#ledger = new Ledger({ proven: options.proven });
	}

	/** Release what the tail keeps beside its ledger, once its subscription ended. */
	close(): void {
		this.#dropped.set(0n, UNBOUNDED);
		this.#retired = undefined;
		this.#held.clear();
		for (const runs of Object.values(this.#named)) runs.set(0n, UNBOUNDED);
	}

	/**
	 * Record that the publisher gave `verdict` on `[start, end)`, returning the parts it had not
	 * given it on already, which are all a caller has to act on. Naming the same groups again
	 * returns nothing at the cost of one lookup, and wakes nobody. Mirrors the Rust `tail::name`.
	 */
	name(start: bigint, end: bigint, verdict: Verdict): Run[] {
		if (start >= end) return [];
		const runs = this.#named[verdict];
		// The runs walked merge into one, so each is walked once however often it is named.
		const fresh = runGaps(runs.overlapping(start, end), start, end);
		if (fresh.length === 0) return fresh;
		const touching = runs.overlapping(start - 1n, end + 1n);
		const from = min(start, touching[0]?.start ?? start);
		const to = max(end, touching[touching.length - 1]?.end ?? end);
		runs.set(from, to, { start: from, end: to, said: this.#nextSaid++ });
		this.#trim(runs);
		return fresh;
	}

	/** Forget what was said of `key`: a copy of it is arriving, so a verdict on it is news. */
	unname(key: bigint): void {
		for (const runs of Object.values(this.#named)) {
			runs.set(key, key + 1n);
			this.#trim(runs);
		}
	}

	#trim(runs: Runs<SaidRun>): void {
		while (runs.size > MAX_NAMED) {
			const oldest = runs.all.reduce((oldest, run) => (run.said < oldest.said ? run : oldest));
			runs.set(oldest.start, oldest.end);
		}
	}

	/**
	 * Whether a stream for group `key` arrived and has not ended. A publisher opens one stream per
	 * group on a subscription, so another is a duplicate whatever becomes of the first. Mirrors the
	 * Rust `Tail::carries`.
	 */
	carries(key: bigint): boolean {
		return this.#carrying.has(key);
	}

	/** Count a stream refused before it was read, as every stream the publisher opens is. */
	refuse(): void {
		this.#streams += 1;
		this.#bump();
	}

	/** Group streams whose header arrived, whether they finished or were reset. */
	get streams(): number {
		return this.#streams;
	}

	/** The lowest group whose stream's header arrived. */
	get first(): bigint | undefined {
		return this.#first;
	}

	/**
	 * Record a group stream whose header arrived, held until it is read to its end. `last` says
	 * when it last delivered data, so a settle can give up on a quiet one; without it the stream is
	 * waited for until it ends, which is what a reader that cannot tell its stream is lost wants.
	 */
	open(key: bigint, last?: () => Instant): Counted {
		this.#streams += 1;
		if (this.#first === undefined || key < this.#first) this.#first = key;
		this.#active += 1;
		const carries = !this.#carrying.has(key);
		if (carries) this.#carrying.add(key);
		this.unname(key);
		this.#account(key, key + 1n);

		let stall!: () => void;
		const stalled = new Promise<void>((resolve) => {
			stall = resolve;
		});
		const held: Held | undefined = last && { last, since: now(), stalled: false, stall };
		if (held) this.#held.add(held);

		// Parked holds nothing.
		let state: "held" | "parked" | "done" = "held";
		return {
			stalled,
			done: () => {
				if (state === "done") return;
				if (state === "held") this.#active -= 1;
				if (held) this.#held.delete(held);
				if (carries) this.#carrying.delete(key);
				state = "done";
				this.#bump();
			},
			park: () => {
				if (state !== "held") return;
				state = "parked";
				this.#active -= 1;
				if (held) this.#held.delete(held);
				this.#bump();
			},
			resume: () => {
				if (state !== "parked") return;
				state = "held";
				this.#active += 1;
				if (held && !held.stalled) {
					held.since = now();
					this.#held.add(held);
				}
				this.#bump();
			},
		};
	}

	/**
	 * Hold the end open for something being read that is not one of the counted streams,
	 * such as a joining FETCH's head, or let go of a counted stream while it waits on one.
	 * Returns the call that lets go, which is idempotent.
	 */
	hold(): () => void {
		this.#active += 1;
		let released = false;
		return () => {
			if (released) return;
			released = true;
			this.#active -= 1;
			this.#bump();
		};
	}

	/**
	 * Stop holding the end open for a counted stream while it waits on something that holds
	 * it instead. Returns the call that holds it again, which must come before the stream's
	 * own close.
	 */
	suspend(): () => void {
		this.#active -= 1;
		this.#bump();
		let resumed = false;
		return () => {
			if (resumed) return;
			resumed = true;
			this.#active += 1;
		};
	}

	/** Re-check what {@link settle} waits on, after something outside the ledger changed. */
	touch(): void {
		this.#bump();
	}

	/** Record keys `[start, end)` as accounted for without a stream: dropped, or a datagram. */
	account(start: bigint, end: bigint): void {
		this.#account(start, end);
	}

	/** Record the verdict for a stream the drop may have overtaken. */
	drop(start: bigint, end: bigint, code: StreamCode): void {
		this.#dropped.set(start, end, { start, end, code });
		this.#account(start, end);
		// Sparse hostile input can exhaust the budget even inside one live range. Preserve
		// the lowest outstanding runs, refusing spent keys beyond them via the ledger.
		const excess = this.#dropped.all[MAX_RUNS];
		if (excess) this.#retire(excess.start, this.#dropped.all[this.#dropped.size - 1].end);
	}

	/** Forget precise verdicts only below every live range, including fills and probes. */
	prune(floor: bigint): void {
		if (this.#dropped.size && this.#dropped.all[0].start < floor) this.#retire(0n, floor);
	}

	#retire(start: bigint, end: bigint): void {
		this.#dropped.set(start, end);
		this.#retired = { start: min(this.#retired?.start ?? start, start), end: max(this.#retired?.end ?? end, end) };
	}

	/** Stop an overtaken header with its verdict. A spent key can never reopen on this subscription. */
	dropped(key: bigint): StreamCode | undefined {
		const run = this.#dropped.at(key);
		if (run) return run.code;
		const retired = this.#retired;
		if (retired && retired.start <= key && key < retired.end && this.isSpent(key)) return StreamCode.Cancel;
		return undefined;
	}

	/** Whether a missing key needs a fresh subscription, as in {@link spent}. */
	isSpent(key: bigint): boolean {
		return key < (this.#ledger.forgotten ?? 0n) || this.covers(key, key + 1n);
	}

	/** Restart the age of every gap reaching into `[start, end)`, which the demand newly asks for. */
	demand(start: bigint, end: bigint): void {
		this.#ledger.demand(start, end, now());
	}

	/** The parts of `[start, end)` accounted for: a stream arrived, a drop named them, or the grace gave up. */
	accounted(start: bigint, end: bigint): Run[] {
		return runGaps(this.#ledger.gaps(start, end), start, end);
	}

	/** Whether a group stream is still being read. */
	get reading(): boolean {
		return this.#active > 0;
	}

	/** Bumped on every change {@link settle} watches. */
	get changed(): Getter<number> {
		return this.#changed;
	}

	/** Whether every key in `[start, end)` is accounted for. */
	covers(start: bigint, end: bigint): boolean {
		return this.#ledger.covers(start, end);
	}

	/**
	 * Whether a proven tail lost the proof for `owed`: a run it does not cover reaches below what
	 * its ledger forgot, so it cannot tell a group still owed from one it forgot was accounted for.
	 * What it owes above that is still waited for, since the wire can yet account for it. Mirrors the
	 * Rust `Tail::lost`.
	 */
	lost(owed: { start: bigint; end: bigint }[]): boolean {
		const below = this.#ledger.forgotten;
		return (
			below !== undefined && owed.some((run) => run.start < below && !this.covers(run.start, min(run.end, below)))
		);
	}

	/**
	 * Whether nothing still on the wire can change what `[start, end)` gets: every group at or above
	 * what the ledger forgot is accounted for. Below that, {@link lost} says whether proof was lost.
	 * Mirrors the Rust `Tail::answered`.
	 */
	answered(start: bigint, end: bigint): boolean {
		return this.covers(max(start, this.#ledger.forgotten ?? 0n), end);
	}

	/**
	 * What of `[start, end)` this tail spent on its subscription: what it accounts for, and everything
	 * below what it forgot, which it may have been told of. A fill for any of it needs a fresh
	 * subscription, since this one never reopens a group it delivered or dropped. Mirrors the Rust
	 * `Tail::spent`.
	 */
	spent(start: bigint, end: bigint): Run[] {
		const below = this.#ledger.forgotten ?? 0n;
		const forgotten = min(end, below);
		const spent: Run[] = start < forgotten ? [{ start, end: forgotten }] : [];
		return [...spent, ...this.accounted(max(start, below), end)];
	}

	/**
	 * Wait until every stream is read to its end and `complete()` holds, or the grace passes
	 * with nothing left being read, or `closed` settles.
	 *
	 * A stream still being read is waited for, until its own FIN or reset, or until a drop naming
	 * its group lets go of it (see {@link Counted.done}). The grace gives up on streams that never
	 * arrived, and `limit` caps it. With no grace nothing is timed: every start waits for the wire
	 * to account for it.
	 */
	settle(complete: () => boolean, closed: GetPromise<unknown>, limit?: Duration): Promise<void> {
		return this.#settle(complete, closed, limit, false);
	}

	/**
	 * {@link settle} (with the same `limit`) once the publisher ended the subscription, which also gives up on a stream that
	 * delivered nothing for {@link GRACE} since (see {@link Counted.stalled}): a browser can lose a
	 * stream's reset, leaving it open forever. Not with no grace, where the wire names every group.
	 */
	drain(complete: () => boolean, closed: GetPromise<unknown>, limit?: Duration): Promise<void> {
		return this.#settle(complete, closed, limit, true);
	}

	async #settle(
		complete: () => boolean,
		closed: GetPromise<unknown>,
		limit: Duration | undefined,
		drain: boolean,
	): Promise<void> {
		// A gap that aged past the grace since the last insert is no longer waited for either.
		const grace = this.#grace();
		const from = now();
		this.#ledger.expire(from, grace);

		const wait = grace === undefined ? undefined : limit === undefined ? grace : grace.min(limit);
		let expired = false;
		const timer = new AbortController();
		if (wait !== undefined) {
			void sleep(wait, { signal: timer.signal }).then(
				() => {
					expired = true;
					this.#bump();
				},
				() => {},
			);
		}
		// Wakes the loop when the quietest stream's time is up, one at a time.
		let wake: AbortController | undefined;
		try {
			while (closed.peek() === undefined) {
				if (this.#active === 0 && (expired || complete())) return;
				if (drain && grace !== undefined) {
					wake?.abort();
					const next = this.#quiet(GRACE, from);
					if (next !== undefined) {
						wake = new AbortController();
						void sleep(next, { signal: wake.signal }).then(
							() => this.#bump(),
							() => {},
						);
					}
				}
				await Signal.race(this.#changed, closed);
			}
		} finally {
			timer.abort();
			wake?.abort();
		}
	}

	// Give up on each held stream that delivered nothing for `window` since `from`, and return how
	// long until the next one would have, or undefined with none held.
	#quiet(window: Duration, from: Instant): Duration | undefined {
		const at = now();
		let next: Duration | undefined;
		for (const held of this.#held) {
			const quiet = at.since(held.last().max(held.since).max(from));
			if (quiet.ge(window)) {
				this.#held.delete(held);
				held.stalled = true;
				held.stall();
				continue;
			}
			const left = window.sub(quiet);
			next = next === undefined ? left : next.min(left);
		}
		return next;
	}

	#account(start: bigint, end: bigint): void {
		if (start >= end) return;
		const at = now();
		this.#ledger.account(start, end, at);
		this.#ledger.expire(at, this.#grace());
		this.#bump();
	}

	#bump(): void {
		this.#changed.update((revision) => revision + 1);
	}
}
