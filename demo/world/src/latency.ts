/**
 * Matches this viewer's inputs to the painted frame that first shows them.
 *
 * @module
 */

import type * as Moq from "@moq/net";
import type { FrameTiming } from "./schemas.ts";

/** A frame drawn to the canvas. Times are in milliseconds on the page's monotonic clock. */
export interface Paint {
	timestampUs: number;
	/** When it was drawn. */
	at: number;
	decodeMs?: number;
	renderMs?: number;
}

/** One measured round trip from an input event to the canvas. */
export interface Sample extends Paint {
	sequence: number;
	totalMs: number;
	/** The producer's stages, absent without a `frame-timing` track. */
	producer?: FrameTiming;
}

// Several seconds of frames or inputs.
const LIMIT = 256;

/** Set `key`, forgetting the oldest entry past the limit. */
export function remember<T>(samples: Map<number, T>, key: number, value: T): void {
	samples.set(key, value);
	if (samples.size <= LIMIT) return;
	const oldest = samples.keys().next();
	if (!oldest.done) samples.delete(oldest.value);
}

/** What the total leaves after every stage and round trip that was measured. */
export function residual(sample: Sample, browserRttMs: number | undefined): number {
	const { producer } = sample;
	const parts = [
		producer?.waitMs,
		producer?.sceneMs,
		producer?.encodeMs,
		producer?.producerRttMs,
		sample.decodeMs,
		sample.renderMs,
		browserRttMs,
	];
	return parts.reduce<number>((rest, part) => rest - (part ?? 0), sample.totalMs);
}

/** The inputs awaiting a frame, and the frames awaiting their timing. */
export class Latency {
	/** Whether the producer publishes `frame-timing`, or undefined until known. */
	timing?: boolean;

	#singleViewer: Moq.Signals.Getter<boolean>;
	// When each input not yet seen happened, by sequence.
	#pending = new Map<number, number>();
	// By presentation timestamp, since a frame and its timing arrive in either order.
	#paints = new Map<number, Paint>();
	#timings = new Map<number, FrameTiming>();

	/** Without `frame-timing`, trust the marker in the picture only while `singleViewer`. */
	constructor(singleViewer: Moq.Signals.Getter<boolean>) {
		this.#singleViewer = singleViewer;
	}

	/** Note an input event at `at`, published as `sequence`. */
	sent(sequence: number, at: number): void {
		remember(this.#pending, sequence, at);
	}

	/** Forget the inputs in flight, once the control broadcast that sent them ended. */
	reset(): void {
		this.#pending.clear();
		this.#timings.clear();
	}

	/**
	 * Note a painted frame, returning the round trip if it completes one. `marker` reads the sequence
	 * in its picture, which names no viewer, so it is called only when nobody else could have sent it.
	 */
	painted(paint: Paint, marker: () => number | undefined): Sample | undefined {
		remember(this.#paints, paint.timestampUs, paint);
		if (this.timing !== false || !this.#singleViewer.peek()) return this.#match(paint.timestampUs);
		const sequence = marker();
		return sequence === undefined ? undefined : this.#take(sequence, paint);
	}

	/**
	 * Note a snapshot's frames, returning the newest round trip they complete. Only entries of
	 * `viewer` count: every viewer has its own counter, so another's may hold the same numbers.
	 */
	timed(frames: readonly FrameTiming[], viewer: string | undefined): Sample | undefined {
		let newest: Sample | undefined;
		for (const frame of frames) {
			// Later frames repeat an input already measured.
			if (frame.viewer !== viewer || !this.#pending.has(frame.sequence)) continue;
			remember(this.#timings, frame.timestampUs, frame);
			newest = this.#match(frame.timestampUs) ?? newest;
		}
		return newest;
	}

	#match(timestampUs: number): Sample | undefined {
		const paint = this.#paints.get(timestampUs);
		const timing = this.#timings.get(timestampUs);
		return paint && timing && this.#take(timing.sequence, paint, timing);
	}

	// Measure an input, superseding every earlier one.
	#take(sequence: number, paint: Paint, producer?: FrameTiming): Sample | undefined {
		const sentAt = this.#pending.get(sequence);
		if (sentAt === undefined) return undefined;
		for (const earlier of this.#pending.keys()) if (earlier <= sequence) this.#pending.delete(earlier);
		return { ...paint, sequence, totalMs: paint.at - sentAt, producer };
	}
}
