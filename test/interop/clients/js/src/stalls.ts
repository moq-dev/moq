/**
 * Logs every stall of the page's main thread: as long animation frames, with the scripts that ran
 * longest in them, where the browser reports those, and as late timers everywhere.
 *
 * A media window that fails because a page's main thread stopped for hundreds of milliseconds looks
 * the same from its samples whatever stopped it: a script of ours, the browser, or a starved host.
 * This log is what tells them apart. Importing the module starts it.
 *
 * @module
 */

import { LONG_FRAMES, type LongFrame, MAIN_PAUSES, type MainPause } from "./contract";
import { epoch } from "./holds";

/** Enough for minutes of a struggling page; the driver only ever reads the last few seconds. */
const KEEP = 500;

/** How often the main thread is checked. */
const TICK_MS = 10;

/** Lateness worth logging: past one 20 ms Opus frame, so any pause that could matter to audio shows. */
const PAUSE_MS = 20;

const page = globalThis as unknown as Record<string, LongFrame[] | "unavailable" | MainPause[]>;

type Script = { duration: number; invoker: string; sourceFunctionName: string; sourceURL: string };
type Entry = PerformanceEntry & { blockingDuration: number; scripts?: Script[] };

if (PerformanceObserver.supportedEntryTypes?.includes("long-animation-frame")) {
	const log: LongFrame[] = [];
	page[LONG_FRAMES] = log;
	new PerformanceObserver((list) => {
		for (const entry of list.getEntries() as Entry[]) {
			const scripts = [...(entry.scripts ?? [])]
				.sort((a, b) => b.duration - a.duration)
				.slice(0, 2)
				.map(
					(s) =>
						`${s.invoker} ${s.sourceFunctionName || "?"}@${s.sourceURL.split("/").pop() ?? ""} ${Math.round(s.duration)}ms`,
				);
			log.push({
				at: performance.timeOrigin + entry.startTime,
				duration: Math.round(entry.duration),
				blocking: Math.round(entry.blockingDuration),
				scripts: scripts.join(", ") || "no script",
			});
			if (log.length > KEEP) log.shift();
		}
	}).observe({ type: "long-animation-frame", buffered: true });
} else {
	page[LONG_FRAMES] = "unavailable";
}

const pauses: MainPause[] = [];
page[MAIN_PAUSES] = pauses;
let due = epoch() + TICK_MS;
self.setInterval(() => {
	const now = epoch();
	if (now - due >= PAUSE_MS) {
		pauses.push({ at: due, duration: Math.round(now - due) });
		if (pauses.length > KEEP) pauses.shift();
	}
	due = now + TICK_MS;
}, TICK_MS);
