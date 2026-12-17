import { ComfortNoise } from "./comfort.ts";
import type { AudioRingBuffer } from "./ring-buffer.ts";

// Samples to fade over when playback stops or resumes short of a full quantum. A shortfall
// otherwise steps straight to silence and back, which is an audible click on every underrun.
const RAMP = 64;

/**
 * The render worklet's per-quantum playout: the ring read, the fades around a shortfall or a
 * declared silence, and the comfort noise filling one. Free of worklet globals, so a replay renders
 * exactly what a listener hears.
 */
export class Renderer {
	/** The ring this reads. */
	readonly ring: AudioRingBuffer;
	/** Whether the ring is consumed; held playback renders silence without reading. */
	playing: boolean;
	#comfort: ComfortNoise;
	readonly #random: () => number;
	// Whether the previous quantum ended short, so the next one fades back in.
	#short = false;

	/** `random` draws the comfort noise: `Math.random` unless a replay needs it repeatable. */
	constructor(ring: AudioRingBuffer, playing = true, random: () => number = Math.random) {
		this.ring = ring;
		this.playing = playing;
		this.#random = random;
		this.#comfort = new ComfortNoise(ring.rate, random);
	}

	/** Forget the level heard so far, for a flushed timeline. */
	reset(): void {
		this.#comfort = new ComfortNoise(this.ring.rate, this.#random);
	}

	/** Render one quantum into `output`, which arrives zeroed, returning how many samples per channel the ring supplied. */
	render(output: Float32Array[]): number {
		const read = this.read(output);
		this.shape(output, read);
		return read;
	}

	/**
	 * Samples of a `length` quantum the ring owed and did not supply, given the `read` it did: none while
	 * held, or in the silence a publisher declared.
	 */
	missing(length: number, read: number): number {
		return this.playing && !this.ring.silent ? length - read : 0;
	}

	/** The ring's half of {@link render}: its samples at the front of `output`, before any fade or fill. */
	read(output: Float32Array[]): number {
		return this.playing ? this.ring.read(output) : 0;
	}

	/** The rest of {@link render}: fade and fill around the `read` samples the ring supplied. */
	shape(output: Float32Array[], read: number): void {
		const ring = this.ring;
		// A declared silence between two buffered utterances plays as comfort noise, faded like any other.
		const quiet = this.playing ? ring.quiet : undefined;
		if (quiet) {
			const [from, to] = quiet;
			this.#comfort.played(output, 0, from);
			fadeOut(output, from);
			fadeIn(output, to, read);
			this.#comfort.fill(output, from, to);
			this.#comfort.played(output, to, read);
		} else {
			this.#comfort.played(output, 0, read);
		}

		if (read < output[0].length) {
			// Fade the tail of what we did read down to the silence that follows it.
			fadeOut(output, read);
			// The publisher declared this silence, including the refill before its next utterance.
			if (ring.silent) this.#comfort.fill(output, read);
			this.#short = true;
		} else {
			// Fade back in from the silence the shortfall left behind.
			if (this.#short) fadeIn(output, 0, read);
			// A declared silence running to the end of the quantum fades the next one in.
			this.#short = quiet !== undefined && quiet[1] === read;
		}
	}
}

// Fade `output` down over the samples just before `at`.
function fadeOut(output: Float32Array[], at: number): void {
	const ramp = Math.min(RAMP, at);
	for (const channel of output) {
		for (let i = 0; i < ramp; i++) channel[at - ramp + i] *= 1 - (i + 1) / ramp;
	}
}

// Fade `output` up over the samples from `at`, short of `end`.
function fadeIn(output: Float32Array[], at: number, end: number): void {
	const ramp = Math.min(RAMP, end - at);
	for (const channel of output) {
		for (let i = 0; i < ramp; i++) channel[at + i] *= (i + 1) / ramp;
	}
}
