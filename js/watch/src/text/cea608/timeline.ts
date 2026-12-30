import type { Caption } from "./model.ts";

/**
 * The most captions a timeline holds. A publisher whose timestamps run far ahead of the playhead
 * would otherwise grow it without bound; the earliest go first.
 */
const MAX_PENDING = 1024;

/**
 * How far behind the playhead, in seconds, a timeline still knows what showed, so a playhead that
 * steps back (a playout delay that grew) finds it. The same horizon the cue store keeps.
 */
const HISTORY = 30;

const EMPTY: Caption = { rows: [] };

/**
 * The captions a decoder produced, each from its frame's time until the next one's, so they show
 * against the playhead rather than when they arrived.
 */
export class Timeline {
	// Sorted by time. Of the entries due at the last `at`, those replaced before `HISTORY` are dropped.
	#entries: { time: number; caption: Caption }[] = [];
	// Where the track finished, if it has, and whether that is its declared end.
	#finish: { time: number; declared: boolean } | undefined;

	/** Show `caption` from `time`, in seconds on the media clock, until a later entry. */
	push(time: number, caption: Caption): void {
		const entries = this.#entries;
		let i = entries.length;
		while (i > 0 && entries[i - 1].time > time) i--;
		// A later frame at the same time replaces its caption.
		if (i > 0 && entries[i - 1].time === time) entries[i - 1].caption = caption;
		else entries.splice(i, 0, { time, caption });
		if (entries.length > MAX_PENDING) entries.splice(0, entries.length - MAX_PENDING);
	}

	/**
	 * Show nothing from `time` until the next `push`, as after a decoder reset. Captions due before
	 * `time` still show until then; any from `time` on are forgotten.
	 */
	clear(time: number): void {
		const entries = this.#entries;
		let keep = entries.length;
		while (keep > 0 && entries[keep - 1].time >= time) keep--;
		entries.splice(keep, entries.length - keep, { time, caption: EMPTY });
	}

	/**
	 * No caption follows, and the track's `end`, in seconds on the media clock, is where the last one
	 * comes down. The last call wins.
	 *
	 * An `estimate` stands in for an end the track has not declared: captions queued ahead of it still
	 * show, but a final one with no clear after it, due past `end`, has no known duration and is not
	 * drawn.
	 */
	finish(end: number, estimate = false): void {
		this.#finish = { time: end, declared: !estimate };
	}

	/**
	 * The caption showing at `now`, dropping the ones replaced more than `HISTORY` before it. Empty
	 * before the first is due, and once past a finish.
	 */
	at(now: number): Caption {
		const entries = this.#entries;
		let stale = 0;
		while (stale + 1 < entries.length && entries[stale + 1].time <= now - HISTORY) stale++;
		entries.splice(0, stale);

		const last = entries.at(-1);
		const finish = this.#finish;
		if (finish?.declared && now >= finish.time) return EMPTY;
		if (finish && now > Math.max(finish.time, last?.time ?? 0)) return EMPTY;
		let due = 0;
		while (due < entries.length && entries[due].time <= now) due++;
		return due === 0 ? EMPTY : entries[due - 1].caption;
	}
}
