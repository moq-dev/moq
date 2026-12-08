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
	// Where the track finished, if it has.
	#finish: number | undefined;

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
	 * No caption follows: show nothing once the playhead passes both `time` and the last queued
	 * caption, so captions queued ahead of `time` still show and the last one still comes down.
	 *
	 * A final caption with no clear after it, due past `time`, is not drawn: the track gives it no
	 * duration, so it ends where it starts.
	 */
	finish(time: number): void {
		this.#finish = time;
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
		if (this.#finish !== undefined && now > Math.max(this.#finish, last?.time ?? 0)) return EMPTY;
		let due = 0;
		while (due < entries.length && entries[due].time <= now) due++;
		return due === 0 ? EMPTY : entries[due - 1].caption;
	}
}
