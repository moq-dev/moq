import { ComfortNoise } from "./comfort.ts";
import type { AudioRingBuffer } from "./ring-buffer.ts";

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
	// An underrun can start after the previous quantum went to the device. Crossfade
	// forward from the last audible sample without delaying playback for lookahead.
	readonly #last: Float32Array;
	readonly #delta: Float32Array;
	readonly #slope: Float32Array;
	readonly #source: Float32Array;
	readonly #ramp: number;
	#left = 0;
	#audio: boolean | undefined = false;

	/** `random` draws the comfort noise: `Math.random` unless a replay needs it repeatable. */
	constructor(ring: AudioRingBuffer, playing = true, random: () => number = Math.random) {
		this.ring = ring;
		this.#last = new Float32Array(ring.channels);
		this.#delta = new Float32Array(ring.channels);
		this.#slope = new Float32Array(ring.channels);
		this.#source = new Float32Array(ring.channels);
		this.#ramp = Math.max(2, Math.round(ring.rate / 500));
		this.playing = playing;
		this.#random = random;
		this.#comfort = new ComfortNoise(ring.rate, random);
	}

	/** Forget the noise floor, retaining the last output for the fade across the flush. */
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
		let at = 0;
		if (this.playing) {
			for (const { from, to, noise } of this.ring.transitions) {
				this.#span(output, at, from, true);
				if (from === to)
					this.#audio = undefined; // Fade into either audio or silence after a cut.
				else {
					if (noise) this.#comfort.fill(output, from, to);
					this.#span(output, from, to, false);
				}
				at = to;
			}
		}
		this.#span(output, at, read, true);
		if (read < output[0].length) {
			if (this.playing && this.ring.silent) this.#comfort.fill(output, read);
			this.#span(output, read, output[0].length, false);
		}
	}

	#span(output: Float32Array[], from: number, to: number, audio: boolean): void {
		if (from >= to) return;
		if (audio) this.#comfort.played(output, from, to);
		if (audio !== this.#audio) {
			this.#audio = audio;
			this.#source.set(this.#last);
			this.#slope.set(this.#delta);
			this.#left = this.#ramp;
		}
		const count = Math.min(to - from, this.#left);
		for (let c = 0; c < output.length; c++) {
			const channel = output[c];
			for (let i = 0; i < count; i++) {
				const x = (this.#left - i - 1) / this.#ramp;
				const t = this.#ramp - this.#left + i + 1;
				// Continue the slope briefly, damped faster for steep waveforms so extrapolation cannot
				// grow with the rate or the ramp length, as moq-audio's fade does.
				const slope = this.#slope[c];
				const decay = 1 + (t - 1) * (6 / this.#ramp + Math.abs(slope));
				const source = this.#source[c] + (slope * t) / (decay * decay);
				channel[from + i] += (source - channel[from + i]) * x * x * (3 - 2 * x);
			}
			const last = channel[to - 1];
			this.#delta[c] = last - (to - from > 1 ? channel[to - 2] : this.#last[c]);
			this.#last[c] = last;
		}
		this.#left -= count;
	}
}
