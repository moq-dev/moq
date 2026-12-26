/**
 * Measures how near rendered PCM comes to full scale: the true peak a device's reconstruction
 * reaches between samples, and the samples a device must clip.
 *
 * The true peak is read at four times the sample rate, as ITU-R BS.1770 has it, through a windowed
 * sinc that keeps the samples themselves exact. Each channel is measured alone, since each clips alone.
 *
 * Streaming and allocation-free per sample, so the same meter runs in the harness's tap worklet and
 * over a replay.
 *
 * @module
 */

/** Points read per sample. */
const OVERSAMPLE = 4;
/** Input samples either side of an interpolated point. */
const REACH = 12;
const TAPS = 2 * REACH;

/** The interpolation kernels, one per point between two samples, each of unit gain at DC. */
const KERNELS = Array.from({ length: OVERSAMPLE - 1 }, (_, phase) => {
	const kernel = Float64Array.from({ length: TAPS }, (_, k) => {
		const x = REACH - 1 + (phase + 1) / OVERSAMPLE - k;
		return (Math.sin(Math.PI * x) / (Math.PI * x)) * Math.cos((Math.PI * x) / TAPS) ** 2;
	});
	const sum = kernel.reduce((a, b) => a + b, 0);
	return kernel.map((tap) => tap / sum);
});

/** A streaming true-peak and clipped-sample meter. */
export class Peak {
	/** Samples at or past full scale so far, over every channel. */
	clipped = 0;
	#peak = 0;
	// Each channel's last TAPS samples, written twice so any run of them is contiguous.
	readonly #history: Float64Array[] = [];
	#at = 0;

	/** Feed `length` samples of planar audio. A channel that stopped arriving is silent. */
	push(channels: Float32Array[], length: number): void {
		while (this.#history.length < channels.length) this.#history.push(new Float64Array(2 * TAPS));
		for (let c = 0; c < this.#history.length; c++) {
			const history = this.#history[c];
			const channel = channels[c];
			let at = this.#at;
			for (let i = 0; i < length; i++) {
				const x = channel?.[i] ?? 0;
				history[at] = x;
				history[at + TAPS] = x;
				at = (at + 1) % TAPS;
				const level = Math.abs(x);
				if (level >= 1) this.clipped++;
				if (level > this.#peak) this.#peak = level;
				for (const kernel of KERNELS) {
					let sum = 0;
					for (let k = 0; k < TAPS; k++) sum += kernel[k] * history[at + k];
					this.#peak = Math.max(this.#peak, Math.abs(sum));
				}
			}
		}
		this.#at = (this.#at + length) % TAPS;
	}

	/** The highest true peak since the last call, as a linear amplitude: 1 is full scale. */
	take(): number {
		const peak = this.#peak;
		this.#peak = 0;
		return peak;
	}
}
