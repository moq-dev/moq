/**
 * Reading a broadcast's latest thumbnail still on demand.
 * @module
 */

import type * as Moq from "@moq/net";

/**
 * Reads the newest stills from one thumbnail track, without subscribing to any video or audio.
 *
 * Pick a rendition with `Catalog.Thumbnail.select` and open its track with `Catalog.track` in the
 * broadcast its `broadcast` reference names. The subscription joins at the latest group, whose
 * first frame is one complete image in the entry's `mime` without a container prefix. Close the
 * consumer once read: a held subscription asks the publisher to keep sampling. Mirrors the Rust
 * `hang::thumbnail::Consumer`.
 */
export class Consumer {
	// In sequence order, which reads past a failed group, such as one a newer still superseded
	// mid-transfer, and throws only for the track's own abort.
	#track: Moq.Track.Ordered;

	/** Subscribe to a thumbnail track at its latest group. */
	constructor(track: Moq.Track.Consumer) {
		this.#track = track.subscribe().ordered();
	}

	/**
	 * Get the newest still not yet returned, or `undefined` once the track ends or the consumer
	 * closes.
	 *
	 * The first read returns the image the subscription joined at. A later read waits for a newer
	 * group, which the publisher samples when another reader joins or asks for a refresh. A group
	 * that fails is skipped.
	 */
	latest(): Promise<Moq.Group.Frame | undefined> {
		return this.#track.readFrame();
	}

	/** End the subscription. Idempotent. */
	close(): void {
		this.#track.close();
	}
}
