/**
 * Reading a broadcast's thumbnail stills, live or from its history.
 * @module
 */

import * as Moq from "@moq/net";

/** The span of a thumbnail track's history to read, on the catalog's media clock. */
export type Range = {
	/** Where to start: the still showing at this time, or else the first one after it. */
	start: Moq.Time.Timestamp;
	/** Where to stop, including the still showing at this time. Omitted, the read continues live. */
	end?: Moq.Time.Timestamp;
};

/**
 * Reads stills from one thumbnail track, without subscribing to any video or audio.
 *
 * Pick a rendition with `Catalog.Thumbnail.select` and open its track with `Catalog.track` in the
 * broadcast its `broadcast` reference names. Each group's first frame is one complete image in the
 * entry's `mime` without a container prefix. Mirrors the Rust `hang::thumbnail::Consumer`.
 */
export class Consumer {
	// Resolved at once for a live read. A range waits for the track's timescale first.
	#track: Moq.Track.Ordered | Promise<Moq.Track.Ordered | undefined>;
	#closed = new AbortController();

	/**
	 * Subscribe at the latest still, or read `range` oldest first. A range holds only the stills the
	 * publisher still keeps, and reading one from a track without a timescale fails with a
	 * `RangeError`.
	 */
	constructor(track: Moq.Track.Consumer, range?: Range) {
		if (!range) {
			this.#track = track.subscribe().ordered();
			return;
		}
		this.#track = this.#seek(track, range);
		// Reported by `next`.
		this.#track.catch(() => {});
	}

	async #seek(track: Moq.Track.Consumer, range: Range): Promise<Moq.Track.Ordered | undefined> {
		const signal = this.#closed.signal;
		let timescale: Moq.Time.Timescale | null;
		try {
			({ timescale } = await track.info({ signal }));
		} catch (err) {
			if (signal.aborted) return undefined;
			throw err;
		}
		if (signal.aborted) return undefined;
		if (timescale === null) throw new RangeError(`thumbnail track ${track.name} has no timescale to seek by`);
		const start = BigInt(Moq.Time.floorAt(range.start, timescale));
		const end = range.end && BigInt(Moq.Time.floorAt(range.end, timescale));
		this.#track = track.subscribe({ ranges: [{ start, end, order: "ascending" }] }).ordered();
		return this.#track;
	}

	/**
	 * Get the next still, or `undefined` once the range or track ends or the consumer closes.
	 *
	 * A live read first returns the image the subscription joined at, which may be a cached one,
	 * then waits for each newer one: a join asks the publisher for a fresh sample. A still that
	 * fails, such as one superseded mid-transfer, is skipped.
	 */
	async next(): Promise<Moq.Group.Frame | undefined> {
		const track = await this.#track;
		for (;;) {
			const still = await track?.readFrame();
			// A group is one image: ignore any frame past its first.
			if (!still || still.frame === 0) return still;
		}
	}

	/** End the subscription. Idempotent. */
	close(): void {
		this.#closed.abort();
		if (!(this.#track instanceof Promise)) this.#track.close();
	}
}
