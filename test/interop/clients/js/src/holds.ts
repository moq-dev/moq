/**
 * Logs every stretch the page's audio stood still at one stage of its path, so a failed window can
 * tell which stage a silence came from.
 *
 * @module
 */
import { AUDIO_HOLDS, type AudioHold } from "./contract";

type Stage = AudioHold["stage"];

/**
 * Stillness shorter than this is ordinary pacing: a capture quantum every 10 ms, a frame every 20 ms.
 * The player holds about 80 ms, so this shows a stop well before one alone could empty it.
 */
const HOLD_MS = 40;

/** Enough for minutes of a struggling page; the driver only ever reads the last few seconds. */
const KEEP = 500;

/** The page's clock in epoch milliseconds, which every page's logs share. */
export const epoch = (): number => performance.timeOrigin + performance.now();

// One log per page, so the driver finds it whichever fixture or player the page is running now.
const holds: AudioHold[] = [];
// When each stage last moved, so a hold still open when the log is read shows.
const last = new Map<Stage, number>();

/** Log that `stage` stood still from `at` to `now`, if that is longer than ordinary pacing. */
export function held(stage: Stage, at: number, now: number): void {
	if (now - at < HOLD_MS) return;
	holds.push({ stage, at, duration: Math.round(now - at) });
	if (holds.length > KEEP) holds.shift();
}

Object.defineProperty(globalThis, AUDIO_HOLDS, {
	get: (): AudioHold[] => {
		const now = epoch();
		const open = [...last].flatMap(([stage, at]) =>
			now - at >= HOLD_MS ? [{ stage, at, duration: Math.round(now - at), open: true }] : [],
		);
		return [...holds, ...open];
	},
});

/** Track one stage of the audio path. `reset` forgets when it last moved, as when it stops on purpose. */
export function stage(name: Stage): { moved: (at?: number) => void; reset: () => void } {
	return {
		moved: (at = epoch()) => {
			const since = last.get(name);
			// An arrival can be stamped before the one read ahead of it.
			if (since !== undefined && at <= since) return;
			if (since !== undefined) held(name, since, at);
			last.set(name, at);
		},
		reset: () => {
			last.delete(name);
		},
	};
}
