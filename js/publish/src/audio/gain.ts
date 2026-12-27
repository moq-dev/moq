import { Duration } from "@moq/clock";
import type { AudioFrame } from "./capture.ts";

// Float32Array rounds values close enough to one to exactly one. Keep the soft clip strictly
// inside the representable audio range even for very large gains or samples.
const FLOAT32_LIMIT = 1 - 2 ** -23;

/** Scale one sample, soft-clipping boosted output near full scale. */
function scale(sample: number, gain: number): number {
	if (gain <= 1) return sample * gain;

	const magnitude = Math.abs(sample);
	const scaled = magnitude * gain;
	const knee = Math.max(0.8, 1 / gain);
	if (scaled <= knee) return sample * gain;

	// This rational curve meets the linear section with the same slope and approaches one without
	// ever reaching it. The gain-dependent knee keeps the curve continuous as a ramp crosses unity.
	const distance = 1 - knee;
	const clipped = 1 - (distance * distance) / (scaled + 1 - 2 * knee);
	const limited = Math.min(clipped, FLOAT32_LIMIT);
	return sample < 0 ? -limited : limited;
}

/**
 * Scales PCM toward a target level, ramping across samples rather than jumping to it.
 *
 * One implementation for every source. The capture graph used to ride a Web Audio gain node while
 * decoded samples were scaled by hand, so muting followed a different curve depending on where the
 * audio came from.
 */
export class Gain {
	#current: number;
	#target: number;

	// The ramp toward #target, in ms until the next frame converts it to samples at that frame's rate.
	#fade: Duration = Duration.ZERO;
	#remaining: number | undefined = 0;

	/** Start at `initial`, avoiding a ramp from unity before the first frame. */
	constructor(initial = 1) {
		this.#current = initial;
		this.#target = initial;
	}

	/**
	 * Ramp toward `value`, where 1 is unity and 0 is silence, reaching it `fade` after the next frame
	 * starts. Every change takes the whole `fade` whatever its size, so a mute is silent on time.
	 * A `fade` of 0 steps at once. Repeating the current target leaves a ramp in progress alone.
	 */
	set(value: number, fade: Duration): void {
		if (value === this.#target) return;
		this.#target = value;
		this.#fade = fade;
		this.#remaining = undefined;
	}

	/**
	 * Scale a frame, advancing the ramp across its samples.
	 *
	 * Returns a new frame rather than writing through: one capture feeds every rendition, and each
	 * has its own volume, so scaling in place would let one rendition's mute silence the others.
	 * At unity it returns the input untouched, which is the common case and copies nothing.
	 */
	apply(frame: AudioFrame, sampleRate: number): AudioFrame {
		// Unity already, and staying there: every sample would be multiplied by 1.
		if (this.#current === 1 && this.#target === 1) return frame;

		this.#remaining ??= Math.round(this.#fade.asSecs() * sampleRate);

		const samples = frame.channels[0]?.length ?? 0;
		const channels = frame.channels.map((channel) => new Float32Array(channel));

		for (let index = 0; index < samples; index++) {
			// Spread what is left evenly over the samples left, landing on the target exactly.
			if (this.#remaining <= 1) this.#current = this.#target;
			else this.#current += (this.#target - this.#current) / this.#remaining;
			if (this.#remaining > 0) this.#remaining--;

			if (this.#current === 1) continue;
			for (const channel of channels) channel[index] = scale(channel[index], this.#current);
		}

		return { timestamp: frame.timestamp, channels };
	}
}
