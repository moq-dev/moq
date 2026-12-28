import { Duration, timeout } from "@moq/clock";

// Three frame intervals at the 20 fps of the camera in #14628. Leave time for a busy page
// to deliver one frame, but never wait indefinitely for a stalled device or a still screen.
export const DRAIN = Duration.millis(150);

/** Owns a native processor and its private track, on the window or in the capture worker. */
export class NativeReader {
	readonly #track: MediaStreamTrack;
	readonly #reader: ReadableStreamDefaultReader<VideoFrame>;
	#pending?: Promise<VideoFrame | undefined>;
	#stopping?: Promise<void>;

	constructor(track: MediaStreamTrack) {
		this.#track = track;
		try {
			// @ts-expect-error TypeScript's DOM lib lacks MediaStreamTrackProcessor.
			this.#reader = new MediaStreamTrackProcessor({ track }).readable.getReader();
		} catch (error) {
			track.stop();
			throw error;
		}
	}

	set enabled(enabled: boolean) {
		this.#track.enabled = enabled;
	}

	// Stream pulls are serialized, so there can only be one frame in flight.
	read(enabled: boolean): Promise<VideoFrame | undefined> {
		this.enabled = enabled;
		this.#pending = this.#reader.read().then(({ value }) => {
			this.#pending = undefined;
			if (this.#stopping === undefined) return value;
			// Keep closing even a frame that arrives after the deadline.
			value?.close();
			return undefined;
		});
		return this.#pending;
	}

	stop(reason?: unknown): Promise<void> {
		this.#stopping ??= this.#stop(reason);
		return this.#stopping;
	}

	async #stop(reason: unknown): Promise<void> {
		// Before Chromium 160, cancelling or stopping between a frame's creation and its
		// delivery leaks the frame inside the browser until GC (crbug.com/586747255).
		if (this.#pending !== undefined) await timeout(DRAIN, this.#pending).catch(() => {});
		try {
			await this.#reader.cancel(reason);
		} catch {
			// An errored reader rejects cancel with the read error.
		} finally {
			this.#track.stop();
		}
	}
}
