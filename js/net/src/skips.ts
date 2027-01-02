/**
 * The skips a front's route copies declared, kept for its logical track. Mirrors the Rust
 * `model::skips`.
 *
 * Every route copy of a front shares one identity, so a skip ("never produced") any copy declared
 * is a fact of the logical track itself: no route will deliver that group. A reader keeps each skip
 * a copy declared here before it stops holding that copy, so neither a route switch nor a reader
 * joining later turns one into a group nobody accounts for.
 *
 * JS caches have no byte budget (see `cache.ts`), so where the Rust record pays pool debt, this one
 * forgets a run once it outlived the pool's idle window, as a track's drop set does. A run forgotten
 * is unknown again, never absent, so a reader that reaches it asks upstream.
 *
 * Package-internal: not exported from the entrypoint.
 *
 * @module
 */
import { type Duration, Instant, now } from "@moq/clock";
import { Signal } from "@moq/signals";
import { DEFAULT_EXPIRY } from "./cache.ts";
import type { Run } from "./internal.ts";
import { max, min } from "./util/key.ts";

/** A run of keys declared skipped, when it is forgotten, and the revision it changed at. */
interface Kept extends Run {
	// Nanoseconds since the clock's origin, rounded up to a quarter of the idle window.
	expires: number;
	revision: number;
}

/** The skips any route copy of one logical track declared. Shared by the route and every reader. */
export class Skips {
	// Sorted, disjoint, never adjacent.
	#runs: Kept[] = [];
	#revision = 0;
	#forgotten = 0;
	// The earliest run's deadline, so a check that nothing is due costs no walk.
	#oldest?: number;
	readonly #expiry: Duration;
	/** Bumped as runs are added, waking readers parked on them. */
	readonly changed = new Signal(0);

	constructor(expiry: Duration = DEFAULT_EXPIRY) {
		this.#expiry = expiry;
	}

	/**
	 * Keep `runs` as declared skipped. Only what is new is written, so harvesting a copy again wakes
	 * nobody. One pass over the kept and the given runs, so a harvest costs their sum.
	 */
	learn(runs: readonly Run[]): void {
		const at = nanos(now());
		this.#forget(at);
		const expires = this.#deadline(at);
		const given = runs.filter((run) => run.start < run.end).sort((x, y) => (x.start < y.start ? -1 : 1));
		const kept = this.#runs;
		const out: Kept[] = [];
		let learned = false;
		// The coalesced run being built, and the kept runs it took in.
		let start = 0n;
		let end = 0n;
		let from: Kept[] = [];
		let open = false;
		const flush = () => {
			if (!open) return;
			const [only] = from;
			// Unchanged when it is one kept run as it was; anything it merged takes a new deadline and
			// revision, so a reader folds the whole run in again.
			if (from.length === 1 && only && only.start === start && only.end === end) {
				out.push(only);
			} else {
				out.push({ start, end, expires, revision: ++this.#revision });
				learned = true;
			}
		};
		let i = 0;
		let j = 0;
		while (i < kept.length || j < given.length) {
			const old = kept[i];
			const run = given[j];
			const next = old && (!run || old.start <= run.start) ? old : (run as Run);
			if (next === old) i++;
			else j++;
			if (open && next.start <= end) {
				end = max(end, next.end);
			} else {
				flush();
				start = next.start;
				end = next.end;
				from = [];
				open = true;
			}
			if (next === old) from.push(old);
		}
		flush();
		this.#runs = out;
		if (learned) {
			this.#oldest = Math.min(this.#oldest ?? expires, expires);
			this.changed.update((n) => n + 1);
		}
	}

	// When a run learned at `at` is forgotten: rounded up to a quarter of the idle window, so runs
	// learned together expire together and a run outlives the window after it was learned. Mirrors
	// a track's drop set (`track.ts` `#setDrops`).
	#deadline(at: number): number {
		const window = this.#expiry.asNanos();
		const quarter = Math.max(1, Math.floor(window / 4));
		return (Math.floor(at / quarter) + 1) * quarter + window;
	}

	// Forget the runs past their deadline, walking them only once the earliest is due, which a quarter
	// of the window separates from the next: staggered harvests cost one walk per quarter, not one
	// per run.
	#forget(at: number): void {
		if (this.#oldest === undefined || at < this.#oldest) return;
		this.#forgotten++;
		this.#runs = this.#runs.filter((run) => at < run.expires);
		this.#oldest = undefined;
		for (const run of this.#runs) this.#oldest = Math.min(this.#oldest ?? run.expires, run.expires);
	}

	/** The exclusive end of the skipped run holding `key`, if one does. */
	holeEnd(key: bigint): bigint | undefined {
		const run = this.#runs[first(this.#runs, key)];
		return run && run.start <= key ? run.end : undefined;
	}

	/** The parts of `[start, end)` declared skipped. */
	skippedIn(start: bigint, end: bigint): Run[] {
		return clip(this.#runs, start, end);
	}

	/** How many keys just below `key` were declared skipped. */
	skippedBelow(key: bigint): bigint {
		if (key === 0n) return 0n;
		const run = this.#runs[first(this.#runs, key - 1n)];
		return run && run.end === key ? key - run.start : 0n;
	}

	/** Generation of the last expiry. Adding skips preserves every existing proof. */
	get forgotten(): number {
		return this.#forgotten;
	}

	/** The current revision, for {@link since}. */
	get revision(): number {
		return this.#revision;
	}

	/**
	 * The runs of `[start, end)` changed after revision `seen`: every one when `all`. Forgets the runs
	 * past the idle window first, since every read polls this.
	 */
	since(seen: number, all: boolean, start: bigint, end: bigint): Run[] {
		this.#forget(nanos(now()));
		if (all) return clip(this.#runs, start, end);
		if (seen >= this.#revision) return [];
		return clip(
			this.#runs.filter((run) => run.revision > seen),
			start,
			end,
		);
	}

	/** The first part of `run` still declared skipped: a run forgotten since is unknown again. */
	held(run: Run): Run | undefined {
		const kept = this.#runs[first(this.#runs, run.start)];
		if (!kept || kept.start >= run.end) return undefined;
		return { start: max(kept.start, run.start), end: min(kept.end, run.end) };
	}
}

function nanos(at: Instant): number {
	return at.since(Instant.ZERO).asNanos();
}

/** The index of the first of the sorted, disjoint `runs` ending past `key`. */
function first(runs: readonly Run[], key: bigint): number {
	let lo = 0;
	let hi = runs.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		if ((runs[mid] as Run).end <= key) lo = mid + 1;
		else hi = mid;
	}
	return lo;
}

/** The parts of `runs` within `[start, end)`. */
function clip(runs: readonly Run[], start: bigint, end: bigint): Run[] {
	const found: Run[] = [];
	for (let i = first(runs, start); i < runs.length; i++) {
		const run = runs[i] as Run;
		if (run.start >= end) break;
		found.push({ start: max(run.start, start), end: min(run.end, end) });
	}
	return found;
}
