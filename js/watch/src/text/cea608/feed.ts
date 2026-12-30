import { Decoder } from "./decoder.ts";
import type { Channel } from "./model.ts";
import { Timeline } from "./timeline.ts";

/**
 * Feeds one `cea608` track's frames, in the order its groups are read, to a {@link Decoder} and the
 * {@link Timeline} of the captions it shows.
 */
export class Feed {
	readonly decoder: Decoder;
	readonly timeline = new Timeline();
	// The stream broke since the last frame, so the screen clears where the next frame lands.
	#broken = false;

	constructor(channel?: Channel) {
		this.decoder = new Decoder(channel);
	}

	/**
	 * The stream may have lost pairs here, or the publisher declared a discontinuity: decode afresh
	 * from the next frame. What was decoded before still shows until that frame's time.
	 */
	break(): void {
		this.decoder.reset();
		this.#broken = true;
	}

	/** One frame's byte pairs at `time`, in seconds on the media clock. */
	frame(time: number, pairs: Uint8Array): void {
		if (this.#broken) {
			this.timeline.clear(time);
			this.#broken = false;
		}
		let changed = false;
		for (let i = 0; i + 1 < pairs.length; i += 2) {
			changed = this.decoder.push(pairs[i], pairs[i + 1]) || changed;
		}
		if (changed) this.timeline.push(time, this.decoder.caption());
	}

	/**
	 * The publisher finished the track at `end`, or at an `estimate` of it: show the captions already
	 * queued, as {@link Timeline.finish} does.
	 */
	finish(end: number, estimate = false): void {
		this.decoder.reset();
		this.#broken = false;
		this.timeline.finish(end, estimate);
	}

	/** The subscription ended or failed: show nothing from `time` on, keeping the captions due before it. */
	end(time: number): void {
		this.decoder.reset();
		this.#broken = false;
		this.timeline.clear(time);
	}
}
