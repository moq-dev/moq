/**
 * Reading a broadcast's thumbnail stills, live or from its history.
 * @module
 */

import type * as Moq from "@moq/net";

/**
 * Reads stills from one thumbnail track, without subscribing to any video or audio.
 *
 * Pick a rendition with `Catalog.Thumbnail.select` and open its track with `Catalog.track` in the
 * broadcast its `broadcast` reference names. Each group's first frame is one complete image in the
 * entry's `mime` without a container prefix. Mirrors the Rust `hang::thumbnail::Consumer`.
 */
export class Consumer {
	#track: Moq.Track.Ordered;

	/**
	 * Subscribe at the latest still, or read `range` using `@moq/net`'s `Track.Range` (history
	 * ranges default to `"ascending"` order; live ranges keep `@moq/net`'s default). A history
	 * range holds only the stills the publisher still keeps.
	 */
	constructor(track: Moq.Track.Consumer, range?: Moq.Track.Range) {
		const subscription: Moq.Track.Subscription | undefined = range
			? {
					ranges: [
						typeof range.start === "object" && range.start !== null
							? range
							: { ...range, order: range.order ?? "ascending" },
					],
				}
			: undefined;
		this.#track = track.subscribe(subscription).ordered();
	}

	/**
	 * Get the next still, or `undefined` once the range or track ends or the consumer closes.
	 *
	 * A live read first returns the image the subscription joined at, which may be a cached one,
	 * then waits for each newer one: a join asks the publisher for a fresh sample. A still that
	 * fails, such as one superseded mid-transfer, is skipped.
	 */
	async next(): Promise<Moq.Group.Frame | undefined> {
		for (;;) {
			const still = await this.#track.readFrame();
			// A group is one image: ignore any frame past its first.
			if (!still || still.frame === 0) return still;
		}
	}

	/** End the subscription. Idempotent. */
	close(): void {
		this.#track.close();
	}
}
