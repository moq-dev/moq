/**
 * A track's drop set: the keys its publisher gave up, with why, as runs. Mirrors the Rust
 * `TrackState::drops` with its change index.
 *
 * Package-internal: not exported from the entrypoint.
 *
 * @module
 */
import { Signal } from "@moq/signals";
import { type DropRun, type Run, runGaps, sameHole } from "./internal.ts";

/**
 * Sorted, disjoint runs, each replacing whatever it overlaps, with neighbours that say the same
 * thing merged. Every change costs the runs it touches and a binary search, never the set.
 */
export class Runs<R extends Run> {
	#runs: R[] = [];
	#same: (a: R, b: R) => boolean;

	constructor(same: (a: R, b: R) => boolean) {
		this.#same = same;
	}

	/** Every run, lowest first. */
	get all(): readonly R[] {
		return this.#runs;
	}

	/** How many runs are held. */
	get size(): number {
		return this.#runs.length;
	}

	/** The run holding `key`, if any. */
	at(key: bigint): R | undefined {
		const run = this.#runs[this.#above(key)];
		return run && run.start <= key ? run : undefined;
	}

	/** The runs overlapping `[start, end)`, lowest first, found as they are read. */
	*walk(start: bigint, end: bigint): Generator<R> {
		for (let i = this.#above(start); i < this.#runs.length && this.#runs[i].start < end; i++) yield this.#runs[i];
	}

	/** The runs overlapping `[start, end)`, lowest first. */
	overlapping(start: bigint, end: bigint): R[] {
		const found: R[] = [];
		for (let i = this.#above(start); i < this.#runs.length && this.#runs[i].start < end; i++)
			found.push(this.#runs[i]);
		return found;
	}

	/**
	 * Set `[start, end)` to `run`, or clear it when `run` is undefined. Returns the runs taken out
	 * and the ones put in their place, the neighbours a merge or split touched included.
	 */
	set(start: bigint, end: bigint, run?: R): { removed: R[]; added: R[] } {
		if (start >= end) return { removed: [], added: [] };
		const runs = this.#runs;
		// Touching neighbours are taken out too, so an alike one merges.
		let first = this.#above(start);
		if (first > 0 && runs[first - 1].end === start) first--;
		let last = first;
		while (last < runs.length && runs[last].start <= end) last++;
		const removed = runs.slice(first, last);
		const pieces: R[] = [];
		const lowest = removed[0];
		if (lowest && lowest.start < start) pieces.push({ ...lowest, end: start < lowest.end ? start : lowest.end });
		if (run) pieces.push({ ...run, start, end });
		const highest = removed[removed.length - 1];
		if (highest && highest.end > end) pieces.push({ ...highest, start: end > highest.start ? end : highest.start });
		const added: R[] = [];
		for (const piece of pieces) {
			const before = added[added.length - 1];
			if (before && before.end === piece.start && this.#same(before, piece)) before.end = piece.end;
			else added.push(piece);
		}
		runs.splice(first, last - first, ...added);
		return { removed, added };
	}

	/**
	 * Clear each of `ranges`, sorted and disjoint, in one pass over the set rather than one
	 * {@link set} each. Returns what {@link set} would.
	 */
	clear(ranges: readonly Run[]): { removed: R[]; added: R[] } {
		const removed: R[] = [];
		const added: R[] = [];
		const kept: R[] = [];
		let next = 0;
		for (const run of this.#runs) {
			while (next < ranges.length && ranges[next].end <= run.start) next++;
			if (next === ranges.length || ranges[next].start >= run.end) {
				kept.push(run);
				continue;
			}
			removed.push(run);
			// What the ranges leave of it. A removal never meets an alike neighbour, so nothing merges.
			const pieces: R[] = [];
			let from = run.start;
			for (let i = next; i < ranges.length && ranges[i].start < run.end; i++) {
				if (ranges[i].start > from) pieces.push({ ...run, start: from, end: ranges[i].start });
				if (ranges[i].end > from) from = ranges[i].end;
			}
			if (from < run.end) pieces.push({ ...run, start: from, end: run.end });
			// One by one: a run split by many ranges would overflow a spread's arguments.
			for (const piece of pieces) {
				kept.push(piece);
				added.push(piece);
			}
		}
		this.#runs = kept;
		return { removed, added };
	}

	// The index of the first run ending past `key`.
	#above(key: bigint): number {
		let lo = 0;
		let hi = this.#runs.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (this.#runs[mid].end <= key) lo = mid + 1;
			else hi = mid;
		}
		return lo;
	}
}

// Dead entries the change log tolerates beyond twice the live runs before it is rebuilt.
const LOG_SLACK = 64;

// When a group was skipped, as far as the drop set can say: the latest revision it may have been skipped
// at, 0 for none, and whether it was for certain, which is final. Otherwise only a skip since forgotten may
// have named it. Mirrors the Rust `Skipped`.
type Skipped = { at: number; certain: boolean };

/**
 * The keys a track's publisher gave up, with why, shared by the track and every reader of
 * it, plus an index of each run's last change, so a reader folds in only what changed since it
 * last looked.
 */
export class DropSet {
	readonly #runs = new Runs<DropRun>(sameHole);
	// The keys in `#runs`, whatever the reason, as coalesced runs, so whether drops cover a span is
	// one lookup rather than a walk of every run in it. Mirrors the Rust `TrackState::dropped`.
	readonly #keys = new Runs<Run>(() => true);
	// The keys in `#runs` no budget takes back, skips and final drops, as coalesced runs: a stale
	// drop says nothing of a reader wider than the budget it was judged under. Mirrors the Rust
	// `TrackState::gone`.
	readonly #gone = new Runs<Run>(() => true);
	// Each run's last change, oldest first. An entry whose run was since replaced is dead, and
	// the log is rebuilt once dead entries clearly outnumber live ones.
	#log: { revision: number; run: DropRun }[] = [];
	// Each live run, by its own last change.
	#live = new Map<DropRun, number>();
	// The extent of each run replaced or forgotten, oldest first, kept for {@link removedSince}
	// back to `#removedFrom`: cleared once it clearly outnumbers the live runs.
	#removed: { revision: number; start: bigint; end: bigint }[] = [];
	#removedFrom = 0;
	#revision = 0;
	// Of the skips forgotten, the end of the highest and the latest revision any was recorded at: all
	// {@link skippedSince} keeps of them. Mirrors the Rust `Drops::forgotten_skips`.
	readonly #forgottenSkips = { end: 0n, revision: 0 };
	// The groups the session's answers name, whose skips {@link skippedSince} knows exactly from then on,
	// even once forgotten. Mirrors the Rust `Drops::watched`.
	#watched = new Map<bigint, Skipped>();

	/** Bumped on every change, for a reader to wake on. */
	readonly version = new Signal(0);

	/** Every run, lowest first. */
	get all(): readonly DropRun[] {
		return this.#runs.all;
	}

	/** How many runs are held. */
	get size(): number {
		return this.#runs.size;
	}

	/** The revision of the latest change, for {@link since}. */
	get revision(): number {
		return this.#revision;
	}

	/** The run holding `key`, if any. */
	at(key: bigint): DropRun | undefined {
		return this.#runs.at(key);
	}

	/**
	 * Whether `key` may have been skipped after `revision`. Exact for one {@link watchSkips watched} since
	 * `revision`: only its first skip counts, since a skip is final. Otherwise a run says only when it last
	 * changed, so one that grew since counts whole, and once any skip recorded since is forgotten, so does
	 * every key below the highest one forgotten. Mirrors the Rust `TrackState::skipped_since`.
	 */
	skippedSince(key: bigint, revision: number): boolean {
		return (this.#watched.get(key) ?? this.#skipped(key)).at > revision;
	}

	/**
	 * Watch exactly `keys` from here on, keeping what is known of those already watched. Mirrors the Rust
	 * `Drops::watch_skips`.
	 */
	watchSkips(keys: Iterable<bigint>): void {
		const watched = new Map<bigint, Skipped>();
		for (const key of keys) watched.set(key, this.#watched.get(key) ?? this.#skipped(key));
		this.#watched = watched;
	}

	// What the runs left say of `key`: one says only when it last changed.
	#skipped(key: bigint): Skipped {
		const run = this.#runs.at(key);
		if (run?.reason === "skip") return { at: this.#live.get(run) ?? 0, certain: true };
		return { at: key < this.#forgottenSkips.end ? this.#forgottenSkips.revision : 0, certain: false };
	}

	// Note the skips in `[start, end)` as forgotten.
	#forgetSkips(start: bigint, end: bigint): void {
		for (const run of this.#runs.walk(start, end)) {
			if (run.reason !== "skip") continue;
			const forgotten = this.#forgottenSkips;
			const last = run.end < end ? run.end : end;
			if (last > forgotten.end) forgotten.end = last;
			forgotten.revision = Math.max(forgotten.revision, this.#live.get(run) ?? 0);
		}
	}

	/** The runs overlapping `[start, end)`, lowest first. */
	overlapping(start: bigint, end: bigint): DropRun[] {
		return this.#runs.overlapping(start, end);
	}

	/** The runs overlapping `[start, end)`, lowest first, found as they are read. */
	walk(start: bigint, end: bigint): Generator<DropRun> {
		return this.#runs.walk(start, end);
	}

	/** The run of keys skipped or dropped for good holding `key`, which no budget takes back. */
	goneAt(key: bigint): Run | undefined {
		return this.#gone.at(key);
	}

	/** The run of keys given up holding `key`, whatever the reason, coalesced across reasons. */
	keysAt(key: bigint): Run | undefined {
		return this.#keys.at(key);
	}

	/** Where the keys given up from `from` on, whatever the reason, stop: `from` when it isn't given up. */
	coveredFrom(from: bigint): bigint {
		return this.#keys.at(from)?.end ?? from;
	}

	/** Whether every key in `[start, end)` is given up, whatever the reason. An empty run is. */
	covers(start: bigint, end: bigint): boolean {
		return start >= end || this.coveredFrom(start) >= end;
	}

	/** Where contiguous publisher skips from `start` stop, looking only up to `end`. */
	skippedFrom(start: bigint, end: bigint): bigint {
		let covered = start;
		for (const run of this.#runs.walk(start, end)) {
			if (run.start > covered || run.reason !== "skip") break;
			covered = run.end;
			if (covered >= end) break;
		}
		return covered;
	}

	/** Whether publisher skips cover every key in `[start, end)`. */
	skipsCover(start: bigint, end: bigint): boolean {
		return start >= end || this.skippedFrom(start, end) >= end;
	}

	/**
	 * Whether every key in `[start, end)` is given up for a reader within `budget` milliseconds:
	 * skipped, dropped for good, or judged stale under at least that budget. An empty run is.
	 * Walks the runs only when a stale one lies in it. Mirrors the Rust `TrackState::given_up_for`.
	 */
	givenUp(start: bigint, end: bigint, budget: number): boolean {
		if (start >= end || (this.#gone.at(start)?.end ?? start) >= end) return true;
		if (!this.covers(start, end)) return false;
		return this.#runs.overlapping(start, end).every((run) => run.maxAge === undefined || budget <= run.maxAge);
	}

	/** The parts of the feed the publisher has not permanently given up. */
	fedIn(start: bigint, end: bigint): Run[] {
		return runGaps(this.#gone.all, start, end);
	}

	/** Give up `[start, end)` as `run` says, or forget it when `run` is undefined. */
	set(start: bigint, end: bigint, run?: Omit<DropRun, "start" | "end">): void {
		if (!run) this.#forgetSkips(start, end);
		this.#keys.set(start, end, run && { start, end });
		this.#gone.set(start, end, run && run.maxAge === undefined ? { start, end } : undefined);
		this.#apply(this.#runs.set(start, end, run && { ...run, start, end }));
		if (run?.reason !== "skip") return;
		for (const [key, { certain }] of this.#watched) {
			if (!certain && key >= start && key < end) this.#watched.set(key, { at: this.#revision, certain: true });
		}
	}

	/** Forget each of `ranges`, sorted and disjoint, in one pass. */
	clear(ranges: readonly Run[]): void {
		for (const { start, end } of ranges) this.#forgetSkips(start, end);
		this.#keys.clear(ranges);
		this.#gone.clear(ranges);
		this.#apply(this.#runs.clear(ranges));
	}

	#apply({ removed, added }: { removed: DropRun[]; added: DropRun[] }): void {
		if (removed.length === 0 && added.length === 0) return;
		for (const old of removed) this.#live.delete(old);
		for (const fresh of added) {
			this.#live.set(fresh, ++this.#revision);
			this.#log.push({ revision: this.#revision, run: fresh });
		}
		if (added.length === 0) this.#revision++;
		for (const old of removed) this.#removed.push({ revision: this.#revision, start: old.start, end: old.end });
		if (this.#log.length > 2 * this.#live.size + LOG_SLACK) {
			this.#log = this.#log.filter((entry) => this.#live.has(entry.run));
		}
		if (this.#removed.length > 2 * this.#live.size + LOG_SLACK) {
			this.#removed = [];
			this.#removedFrom = this.#revision;
		}
		this.version.update((version) => version + 1);
	}

	/**
	 * The runs changed since `revision`, as their current extent. A run forgotten outright leaves
	 * no entry, so a reader checks what it folded in against {@link at} before reporting it.
	 */
	since(revision: number): Run[] {
		let lo = 0;
		let hi = this.#log.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (this.#log[mid].revision <= revision) lo = mid + 1;
			else hi = mid;
		}
		const changed: Run[] = [];
		for (let i = lo; i < this.#log.length; i++) {
			const { run } = this.#log[i];
			if (this.#live.has(run)) changed.push({ start: run.start, end: run.end });
		}
		return changed;
	}

	/**
	 * The extents of the runs replaced or forgotten since `revision`, oldest first, or undefined
	 * once that is further back than the set remembers.
	 */
	removedSince(revision: number): Run[] | undefined {
		if (revision < this.#removedFrom) return undefined;
		let lo = 0;
		let hi = this.#removed.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (this.#removed[mid].revision <= revision) lo = mid + 1;
			else hi = mid;
		}
		return this.#removed.slice(lo);
	}
}
