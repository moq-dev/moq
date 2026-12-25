import { Instant } from "@moq/clock";

// How long each half of the search for the promptest block spans, in microseconds. The device's
// clock runs up to a few hundred ppm off the page's, so older blocks no longer compare.
const WINDOW = 1_000_000;

// How late a block may read, in microseconds, before it could instead follow a pause: a page that feeds
// a track may count samples rather than time.
const DOUBT = 100_000;

/** When a block was read, and its own timestamp in microseconds. */
export interface Arrival {
	at: Instant;
	timestamp: number;
}

const offsetOf = ({ at, timestamp }: Arrival) => at.since(Instant.ZERO).asMicros() - timestamp;

/**
 * How late a track's blocks reach the page.
 *
 * The page reads a block when it gets around to it, and a stalled page reads seconds of them at once.
 * A block's own timestamp tells how far apart they were captured, but it counts from any origin, so
 * the promptest recent block places it: whatever another took beyond that one, it spent waiting.
 */
export class Delivery {
	// The least offset between arrival and timestamp in this window and the one before it.
	#window?: { start: number; least: number; last: number; timestamp: number };

	/** Whether only the blocks queued behind this one can place it: the first, or one that reads very late. */
	doubts(arrival: Arrival): boolean {
		const window = this.#window;
		if (!window || arrival.timestamp <= window.timestamp) return true;
		return offsetOf(arrival) - Math.min(window.least, window.last) > DOUBT;
	}

	/** Place a doubted block and all those queued behind it: how long each waited, in microseconds. */
	settle(arrivals: Arrival[]): number[] {
		// The last of a backlog barely waited, so if even it reads late, nothing was: the source paused.
		if (arrivals.every((arrival) => this.doubts(arrival))) {
			const least = Math.min(...arrivals.map(offsetOf));
			const { at, timestamp } = arrivals[0];
			const start = at.since(Instant.ZERO).asMicros();
			this.#window = { start, least, last: least, timestamp: timestamp - 1 };
		}
		return arrivals.map((arrival) => this.late(arrival));
	}

	/** How long a block waited for the page, in microseconds. */
	late(arrival: Arrival): number {
		const { at, timestamp } = arrival;
		const read = at.since(Instant.ZERO).asMicros();
		const offset = offsetOf(arrival);

		// A timestamp that didn't advance comes from another origin, or a source that doesn't stamp.
		let window = this.#window;
		if (!window || timestamp <= window.timestamp) {
			window = { start: read, least: offset, last: offset, timestamp };
		} else if (read - window.start >= WINDOW) {
			window = { start: read, least: offset, last: window.least, timestamp };
		}
		window.least = Math.min(window.least, offset);
		window.timestamp = timestamp;
		this.#window = window;
		return offset - Math.min(window.least, window.last);
	}
}
