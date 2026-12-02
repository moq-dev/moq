import { Decoder } from "./decoder.ts";
import type { Channel } from "./model.ts";
import { Timeline } from "./timeline.ts";

/**
 * Feeds one `cea608` track, read group by group in sequence order, to a {@link Decoder} and the
 * {@link Timeline} of the captions it shows. The decoder starts over wherever the stream may have
 * lost pairs: a gap in the groups, a group that ended in error, or a discontinuity marker.
 */
export class Feed {
	readonly decoder: Decoder;
	readonly timeline = new Timeline();
	#previous?: bigint;

	constructor(channel?: Channel) {
		this.decoder = new Decoder(channel);
	}

	/** Whether to read a frame of the group at `key`: a group below one already read is stale. */
	group(key: bigint): boolean {
		if (this.#previous !== undefined && key < this.#previous) return false;
		this.#previous = key;
		return true;
	}

	/** The stream may have lost pairs from `time` on the media clock: start over there. */
	reset(time: number): void {
		this.decoder.reset();
		this.timeline.clear(time);
	}

	/** One frame's byte pairs at `time`. An empty frame is the discontinuity marker. */
	frame(time: number, pairs: Uint8Array): void {
		if (pairs.length === 0) this.reset(time);
		let changed = false;
		for (let i = 0; i + 1 < pairs.length; i += 2) {
			changed = this.decoder.push(pairs[i], pairs[i + 1]) || changed;
		}
		if (changed) this.timeline.push(time, this.decoder.caption());
	}
}
