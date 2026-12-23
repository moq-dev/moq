/** Which part of an audio change a silence belongs to: the handoff, or the playback after it. */

/**
 * One run of silence: when it started, in epoch milliseconds, how long it lasted, and how much of it
 * the player's ring ran dry for. The rest is silence the ring played.
 */
export type Silence = { at: number; duration: number; missing: number };

/** What `gap-worklet.js` measured: frames rendered, and every silence in them. */
export type GapReport = { rendered: number; silences: Silence[] };

/** The longest silence of each phase, absent where the phase had none. */
export type Gaps = { handoff?: Silence; steady?: Silence };

/**
 * The longest silence starting up to `handoff`, and the longest starting after it.
 *
 * Every silence lands in one phase, so grading both to one limit is as strict as grading the longest.
 */
export function gaps(silences: Silence[], handoff: number): Gaps {
	const longest = (phase: Silence[]) =>
		phase.reduce<Silence | undefined>((a, b) => (a && a.duration >= b.duration ? a : b), undefined);
	return {
		handoff: longest(silences.filter(({ at }) => at <= handoff)),
		steady: longest(silences.filter(({ at }) => at > handoff)),
	};
}
