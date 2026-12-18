import { Duration } from "@moq/clock";
import type * as Container from "@moq/hang/container";

/** The least media a measurement spans, so a keyframe never dominates it. */
export const WINDOW = Duration.secs(1);

/**
 * Measures the rate a rendition's media needs, in bits per second: the bytes read from one group
 * start to the first at least {@link WINDOW} later, over the media time between them.
 *
 * Only what arrived counts, so a link too slow for the rendition, whose groups are cut short or
 * skipped, measures about what it carried: never more than the media needs.
 */
export class Meter {
	#start?: Duration;
	#bytes = 0;

	/** Count a frame read in decode order, returning the rate of the window it closes, if any. */
	frame(frame: Container.Frame): number | undefined {
		const bytes = frame.payload.byteLength;
		if (!frame.keyframe || this.#start === undefined || frame.timestamp.lt(this.#start)) {
			// A group start before the window's is a new timeline, which starts the window over.
			if (frame.keyframe) this.#restart(frame.timestamp, bytes);
			else if (this.#start !== undefined) this.#bytes += bytes;
			return undefined;
		}

		const span = frame.timestamp.sub(this.#start);
		if (span.lt(WINDOW)) {
			this.#bytes += bytes;
			return undefined;
		}
		const rate = Math.round((this.#bytes * 8) / span.asSecs());
		this.#restart(frame.timestamp, bytes);
		return rate;
	}

	#restart(start: Duration, bytes: number): void {
		this.#start = start;
		this.#bytes = bytes;
	}
}
