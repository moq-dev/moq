import { Duration, now, sleepUntil } from "@moq/clock";

/** How often the send-rate estimate is sampled from the live transport while a reservation reads it. */
const PERIOD = Duration.millis(100);

// One page-wide ticker: each subscriber's callback runs once per tick, all in the same task, so N
// connections sampling `getStats()` cost one timer wakeup per period instead of N loops ticking out
// of phase. The loop runs only while a subscriber is registered.
const subscribers = new Set<() => void>();
let running: AbortController | undefined;

/** Runs `fn` on every page-wide tick until the returned dispose is called. */
export function tick(fn: () => void): () => void {
	subscribers.add(fn);
	if (!running) start();
	return () => {
		if (!subscribers.delete(fn) || subscribers.size > 0) return;
		// Aborted, so a pending sleep does not outlive the last subscriber.
		running?.abort();
		running = undefined;
	};
}

function start() {
	const abort = new AbortController();
	running = abort;
	void (async () => {
		for (;;) {
			await sleepUntil(now().saturatingAdd(PERIOD), { signal: abort.signal }).catch(() => {});
			if (abort.signal.aborted) return;
			// Snapshot so a callback that unsubscribes doesn't skip a neighbour.
			for (const fn of [...subscribers]) {
				try {
					fn();
				} catch (err) {
					console.error("ticker callback error", err);
				}
			}
		}
	})();
}
