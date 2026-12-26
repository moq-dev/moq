/**
 * The group keys a reader handed out, so it never hands one out twice. Mirrors
 * `model::delivered` in `rs/moq-net`.
 *
 * @module
 */

import { MAX_RUNS } from "./ledger.ts";
import { max, min } from "./util/key.ts";
import type { Run } from "./window.ts";

/** The groups a reader's ranges hold, as a fold judges a gap by. */
export interface Judged {
	/** The runs the placed ranges name from `from` up to the exclusive `end`, lowest first. */
	placed(from: bigint, end: bigint): Run[];
}

/**
 * The group keys a reader handed out, as runs of consecutive keys.
 *
 * A reader stops expecting a group once it is past its budget, and counts everything below it
 * as handed out (see {@link forgetBelow}). The run starting at 0 is that floor, so only the
 * gaps above it cost memory.
 */
export class Delivered {
	// First and last key of each run, inclusive, sorted and never adjacent to each other.
	#runs: [bigint, bigint][] = [];
	// The keys a fold counted as handed out that no range held then, so no budget judged them: a
	// range added later owes each it holds (see {@link reopen}). Always within `#runs`, and bounded by
	// {@link foldBelow}, which joins the lowest past `MAX_RUNS`. Mirrors the Rust `Delivered::unjudged`.
	#unjudged: Delivered | undefined;
	// Span a budget fold closed without necessarily telling the wire. Only the
	// publisher's exact record can say which verdicts it already reported.
	#unreported: Run | undefined;
	// The parts of the gaps folds closed that the upstream publisher gave up as stale, and the budget it
	// judged each under, in milliseconds, until its reader takes them. Mirrors the Rust
	// `Delivered::outdated`.
	#outdated: (Run & { budget: number })[] = [];
	// How many times {@link remove} took keys back.
	#removals = 0;

	// The index of the run containing or preceding `key`, or -1 when none starts at or below it.
	#below(key: bigint): number {
		let lo = 0;
		let hi = this.#runs.length;
		while (lo < hi) {
			const mid = (lo + hi) >>> 1;
			if (this.#runs[mid][0] <= key) lo = mid + 1;
			else hi = mid;
		}
		return lo - 1;
	}

	/** Whether `key` was handed out, or is below the floor. */
	has(key: bigint): boolean {
		const index = this.#below(key);
		return index >= 0 && key <= this.#runs[index][1];
	}

	/** Whether every key in `[start, end)` was handed out, or is below the floor. */
	covers(start: bigint, end: bigint): boolean {
		if (start >= end) return true;
		const index = this.#below(start);
		return index >= 0 && end - 1n <= this.#runs[index][1];
	}

	/** Whether a new time range can skip placement without overlooking folded history. */
	judged(start: bigint, end: bigint): boolean {
		return this.covers(start, end) && !this.hasUnjudged(start, end);
	}

	/** Whether any key in the interval was folded outside the reader's ranges. */
	hasUnjudged(start: bigint, end: bigint): boolean {
		const folded = this.#unjudged;
		if (!folded || start >= end) return false;
		const index = folded.#below(end - 1n);
		return index >= 0 && folded.#runs[index][1] >= start;
	}

	/** Record `key` as handed out; `false` when it already was. */
	add(key: bigint): boolean {
		if (this.has(key)) return false;
		this.addRun(key, key + 1n);
		return true;
	}

	/** Record every key in `[start, end)` as handed out. */
	addRun(start: bigint, end: bigint): void {
		if (start >= end) return;
		this.#unjudged?.remove(start, end);
		// The runs it overlaps or touches, `first` through `last`, merge into one.
		let first = this.#below(start - 1n);
		if (first < 0 || this.#runs[first][1] < start - 1n) first++;
		const last = this.#below(end);
		if (last < first) {
			this.#runs.splice(first, 0, [start, end - 1n]);
			return;
		}
		const merged: [bigint, bigint] = [min(start, this.#runs[first][0]), max(end - 1n, this.#runs[last][1])];
		this.#runs.splice(first, last - first + 1, merged);
	}

	/** Forget that any key in `[start, end)` was handed out, splitting the runs it cuts. */
	remove(start: bigint, end: bigint): void {
		if (start >= end) return;
		this.#removals++;
		this.#unjudged?.remove(start, end);
		// The runs reaching into it, `first` through `last`, keep only what lies outside it.
		let first = this.#below(start);
		if (first < 0 || this.#runs[first][1] < start) first++;
		const last = this.#below(end - 1n);
		if (last < first) return;
		const kept: [bigint, bigint][] = [];
		if (this.#runs[first][0] < start) kept.push([this.#runs[first][0], start - 1n]);
		if (this.#runs[last][1] >= end) kept.push([end, this.#runs[last][1]]);
		this.#runs.splice(first, last - first + 1, ...kept);
	}

	/** A record of what either this or `other` handed out. */
	union(other: Delivered): Delivered {
		const union = new Delivered();
		union.#runs = this.#runs.map(([first, last]) => [first, last]);
		for (const [first, last] of other.#runs) union.addRun(first, last + 1n);
		return union;
	}

	/** The parts of `[start, end)` not handed out, in order. */
	*gaps(start: bigint, end: bigint): Generator<{ start: bigint; end: bigint }> {
		let next = start;
		for (let index = Math.max(this.#below(start), 0); index < this.#runs.length && next < end; index++) {
			const [first, last] = this.#runs[index];
			if (first > next) yield { start: next, end: min(first, end) };
			next = max(next, last + 1n);
		}
		if (next < end) yield { start: next, end };
	}

	/** A lowered start rescans actual verdicts inside budget folds too. */
	*reportGaps(start: bigint, end: bigint): Generator<Run> {
		const folded = this.#unreported;
		if (!folded || folded.start >= end || folded.end <= start) {
			yield* this.gaps(start, end);
			return;
		}
		yield* this.gaps(start, folded.start);
		yield { start: max(start, folded.start), end: min(end, folded.end) };
		yield* this.gaps(folded.end, end);
	}

	/**
	 * Count every key below `floor` as handed out, as a fold past the reader's budget does: each gap
	 * it closes that `judged` doesn't hold, or every one while the ranges are still being placed, a
	 * range added later that holds it owes again. Mirrors the Rust `Delivered::fold_below`.
	 *
	 * A group handed out between two such gaps stays out of them, so no range hands it out again. Only
	 * past `MAX_RUNS` of them, which takes a reader narrowed or moved past as many scattered groups,
	 * does the lower half join over what `judged` doesn't hold: a range added there may then include a
	 * group handed out before, rather than miss one never handed out.
	 */
	foldBelow(floor: bigint, judged: Judged | undefined): void {
		const previous = this.runEnd(0n) ?? 0n;
		const gaps = [...this.gaps(previous, floor)];
		if (previous < floor) {
			const old = this.#unreported;
			this.#unreported = { start: min(previous, old?.start ?? previous), end: max(floor, old?.end ?? floor) };
		}
		for (const gap of gaps) {
			let from = gap.start;
			for (const held of judged?.placed(gap.start, gap.end) ?? []) {
				if (held.start > from) this.#unjudge(from, held.start);
				from = max(from, held.end);
			}
			if (from < gap.end) this.#unjudge(from, gap.end);
		}
		this.forgetBelow(floor);
		const unjudged = this.#unjudged;
		if (gaps.length === 0 || !unjudged || unjudged.#runs.length <= MAX_RUNS) return;
		const [start, end] = [unjudged.#runs[0][0], unjudged.#runs[(unjudged.#runs.length >>> 1) - 1][1] + 1n];
		let from = start;
		for (const held of [...(judged?.placed(start, end) ?? []), { start: end, end }]) {
			if (held.start > from) {
				unjudged.addRun(from, held.start);
				// Not what a reopen gave back since, which is owed rather than counted handed out.
				for (const gap of [...this.gaps(from, held.start)]) unjudged.remove(gap.start, gap.end);
			}
			from = max(from, held.end);
		}
	}

	// Remember `[start, end)` as folded unjudged.
	#unjudge(start: bigint, end: bigint): void {
		this.#unjudged ??= new Delivered();
		this.#unjudged.addRun(start, end);
	}

	/** Whether a fold counted `key` as handed out while no range held it. */
	unjudged(key: bigint): boolean {
		return this.#unjudged?.has(key) ?? false;
	}

	/**
	 * Take back each key a fold counted as handed out unjudged that `judged` now holds, so it is
	 * owed again.
	 *
	 * The keys it gave back before that `judged` no longer holds, and any other gap it doesn't, it
	 * counts as handed out unjudged again first, so the gaps never outlive the ranges that owed
	 * them, as the Rust `Record::retire` bounds them. A live join still waiting gets back what it
	 * holds once it places, as any range added later does. Returns the runs taken back.
	 */
	reopen(judged: Judged): readonly Run[] {
		const unjudged = this.#unjudged;
		if (!unjudged) return [];
		const held = unjudged.#runs.flatMap(([first, last]) => judged.placed(first, last + 1n));
		if (held.length === 0) return held;
		const last = this.#runs.at(-1);
		if (last) {
			for (const gap of [...this.gaps(0n, last[1])]) {
				let from = gap.start;
				for (const run of [...judged.placed(gap.start, gap.end), { start: gap.end, end: gap.end }]) {
					if (run.start > from) {
						this.addRun(from, run.start);
						this.#unjudge(from, run.start);
					}
					from = max(from, run.end);
				}
			}
		}
		for (const run of held) this.remove(run.start, run.end);
		return held;
	}

	/**
	 * Count every key below `floor` as handed out and judged, as an ordered read handing out `floor`
	 * passes them: it never goes back, so no range added later owes one again. Mirrors the Rust
	 * `Delivered::pass_below`.
	 */
	passBelow(floor: bigint): void {
		if (floor <= 0n) return;
		this.forgetBelow(floor);
		this.#unjudged?.remove(0n, floor);
	}

	/**
	 * Before a fold closes `run`, part of a gap, keep that the upstream publisher gave it up as stale
	 * under its `budget`, for {@link takeOutdated}.
	 */
	keepOutdated(run: Run & { budget: number }): void {
		this.#outdated.push(run);
	}

	/** The stale runs folds closed since the last call, each with the budget that judged it. */
	takeOutdated(): readonly (Run & { budget: number })[] {
		if (this.#outdated.length === 0) return this.#outdated;
		return this.#outdated.splice(0);
	}

	/** Count every key below `floor` as handed out. */
	forgetBelow(floor: bigint): void {
		if (floor <= 0n) return;
		// Every run starting at or below the floor joins it, including one starting right at it.
		const index = this.#below(floor);
		const last = max(floor - 1n, index >= 0 ? this.#runs[index][1] : 0n);
		this.#runs.splice(0, index + 1, [0n, last]);
	}

	/** The lowest key handed out above a gap. */
	aboveGap(): bigint | undefined {
		const first = this.#runs[0];
		if (!first) return undefined;
		return first[0] === 0n ? this.#runs[1]?.[0] : first[0];
	}

	/** One past the highest key handed out. */
	end(): bigint | undefined {
		const last = this.#runs.at(-1);
		return last && last[1] + 1n;
	}

	/** One past the last key of the run holding `key`, if it was handed out. */
	runEnd(key: bigint): bigint | undefined {
		const index = this.#below(key);
		return index >= 0 && key <= this.#runs[index][1] ? this.#runs[index][1] + 1n : undefined;
	}

	/** How many times a key was taken back, so a memo of what it covers knows to start over. */
	get removals(): number {
		return this.#removals;
	}

	/** How many runs it holds: one per gap, plus the floor, plus one per run folded unjudged. */
	get runs(): number {
		return this.#runs.length + (this.#unjudged?.runs ?? 0);
	}
}
