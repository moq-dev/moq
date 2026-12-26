/**
 * Finds audible discontinuities in rendered PCM: waveform steps (clicks), and a noise envelope
 * modulated at a fixed period (buzz, such as comfort noise faded every 128-sample quantum, which
 * sounds as a 375 Hz tone at 48 kHz).
 *
 * Both read the signal's second difference, `x[n] - 2x[n-1] + x[n-2]`, which a smooth waveform keeps
 * small and a step turns into a spike. A click is a spike far above the residual on *both* sides of
 * it: a drum attack or a consonant raises the residual after it and stays raised, while a step from
 * one smooth waveform to another, or to silence, is a lone spike. A buzz is the residual's energy
 * folded onto the period: noise and music average out across a fold, while a per-period fade carves
 * a dip that every period repeats. A waveform that itself repeats every two periods, such as a tone near
 * a multiple of 187.5 Hz (at 48 kHz, folded at 128 samples), dips there too with nothing modulating it,
 * so a block whose residual matches itself two periods back is no buzz.
 *
 * Streaming and allocation-free per sample, so the same instance runs in the harness's tap worklet
 * and over a recorded file. It reports counts, plus the first {@link EVENTS} events for diagnosis.
 *
 * Limits: a fade every period over such a tone is not told from the tone; a step smaller than {@link Options.floor} is ignored.
 *
 * @module
 */

/** Events kept per detector; counts continue past it. */
const EVENTS = 1000;

/** What a detector looks for. */
export type Options = {
	/** Samples per second, which sizes the windows. */
	rate: number;
	/** The period a buzz repeats at, in samples (default: a Web Audio render quantum, 128). */
	period?: number;
	/** The smallest step reported, as a linear amplitude (default: 0.001, -60 dBFS). */
	floor?: number;
};

/** One click: a lone spike in the second difference. */
export type Click = {
	/** Sample index of the spike, from the first sample pushed. */
	at: number;
	/** The spike's size, as a linear amplitude. */
	size: number;
	/** How far the spike stands above the residual around it, as a ratio. */
	ratio: number;
};

/** One block whose noise envelope repeats at the fold period. */
export type Buzz = {
	/** Sample index of the block's start. */
	at: number;
	/** The block's length, in samples. */
	samples: number;
	/** How deep the folded envelope dips, from 0 (flat) to 1 (to silence). */
	depth: number;
};

/**
 * A spike must stand this far above the residual on both sides of it. A hard cut at a 375 Hz zero
 * crossing stands about 28 times above; the worklet's 64-sample de-click fade on a tone about 8.
 */
const RATIO = 16;
/** Samples either side of a spike that belong to it: a step spreads over three in the second difference. */
const GUARD = 3;
/** Spikes this close (ms) are one click. */
const MERGE_MS = 1;
/** The residual window either side of a spike, in ms. */
const WINDOW_MS = 2;
/** Periods folded into one buzz block. */
const FOLD = 64;
/** Bins averaged when smoothing a folded envelope, which the per-bin estimate needs. */
const SMOOTH = 5;
/** A block is buzz when its smoothed envelope dips this deep. Seeded noise and drums read under 0.4, a per-quantum fade 0.99. */
const DEPTH = 0.7;
/**
 * A block matching itself two periods back this well, as a normalized correlation, is a waveform
 * repeating rather than an envelope. Noise faded every quantum reads 0.02, a vowel gliding onto 187 Hz 0.84.
 */
const REPEATS = 0.5;
/** A block quieter than this residual RMS has no envelope to read. */
const QUIET = 1e-5;

/** A streaming click and buzz detector over one channel, or a mix of several. */
export class Detector {
	/** Clicks found so far. */
	clicks = 0;
	/** Samples inside buzzing blocks so far. */
	buzz = 0;
	/** The first {@link EVENTS} clicks. */
	readonly clickEvents: Click[] = [];
	/** The first {@link EVENTS} buzzing blocks. */
	readonly buzzEvents: Buzz[] = [];

	readonly #floor: number;
	readonly #window: number;
	readonly #merge: number;
	// Residuals from the centre's window before it to its window after, as a ring.
	readonly #ring: Float64Array;
	#count = 0;
	#x1 = 0;
	#x2 = 0;
	#before = 0;
	#after = 0;
	#last = Number.NEGATIVE_INFINITY;

	readonly #period: number;
	// The period being measured, then the block's periods folded in.
	readonly #scratch: Float64Array;
	// The residuals of the last two periods, and how well the block's periods match those two back, summed.
	readonly #previous: Float64Array;
	#dot = 0;
	#older = 0;
	#match = 0;
	readonly #bins: Float64Array;
	#loud = 0;

	constructor(options: Options) {
		this.#floor = options.floor ?? 0.001;
		this.#window = Math.max(8, Math.round((options.rate * WINDOW_MS) / 1000));
		this.#merge = Math.round((options.rate * MERGE_MS) / 1000);
		// One past both windows, so the residual leaving `before` is read before the newest overwrites it.
		this.#ring = new Float64Array(2 * (this.#window + GUARD) + 2);
		this.#period = options.period ?? 128;
		this.#scratch = new Float64Array(this.#period);
		this.#bins = new Float64Array(this.#period);
		this.#previous = new Float64Array(2 * this.#period);
	}

	/** Feed planar channels, mixed to mono; every channel must be the same length. */
	push(channels: Float32Array[]): void {
		const length = channels[0]?.length ?? 0;
		const scale = 1 / Math.max(1, channels.length);
		for (let i = 0; i < length; i++) {
			let x = 0;
			for (const channel of channels) x += channel[i] ?? 0;
			this.#sample(x * scale);
		}
	}

	#sample(x: number): void {
		const residual = x - 2 * this.#x1 + this.#x2;
		this.#x2 = this.#x1;
		this.#x1 = x;
		const n = this.#count++;
		const span = this.#window + GUARD;

		// The centre moves to `n - span`: before covers [c-span, c-GUARD), after covers (c+GUARD, n].
		const centre = n - span;
		const leaving = this.#at(centre - span - 1);
		this.#ring[n % this.#ring.length] = residual;
		this.#after = Math.max(0, this.#after + residual * residual - this.#at(centre + GUARD) ** 2);
		this.#before = Math.max(0, this.#before + this.#at(centre - GUARD - 1) ** 2 - leaving ** 2);

		// A stream starting mid-waveform is no click, so nothing is judged until a whole window precedes it.
		if (centre >= span) {
			const spike = Math.abs(this.#at(centre));
			if (spike >= this.#floor) {
				const level = Math.sqrt(Math.max(this.#before, this.#after) / this.#window);
				const ratio = level > 0 ? spike / level : Number.POSITIVE_INFINITY;
				if (ratio >= RATIO) this.#click(centre, spike, ratio);
			}
		}

		const phase = n % this.#period;
		this.#scratch[phase] = residual * residual;
		const slot = n % this.#previous.length;
		const earlier = this.#previous[slot];
		this.#previous[slot] = residual;
		this.#dot += residual * earlier;
		this.#older += earlier * earlier;
		if (phase === this.#period - 1) {
			this.#measure();
			if ((n + 1) % (this.#period * FOLD) === 0) this.#fold(n + 1 - this.#period * FOLD);
		}
	}

	// The residual at stream index `i`; samples before the stream are taken as silence.
	#at(i: number): number {
		return i < 0 ? 0 : this.#ring[i % this.#ring.length];
	}

	#click(at: number, size: number, ratio: number): void {
		if (at - this.#last <= this.#merge) {
			this.#last = at;
			const event = this.clickEvents.at(-1);
			if (event && at - event.at <= this.#merge * 4 && size > event.size) Object.assign(event, { size, ratio });
			return;
		}
		this.#last = at;
		this.clicks++;
		if (this.clickEvents.length < EVENTS) this.clickEvents.push({ at, size, ratio });
	}

	// Fold one period's residual energy in as its shape, so a loud transient weighs no more than any
	// other period and only a dip every period repeats survives the average.
	#measure(): void {
		const scratch = this.#scratch;
		let total = 0;
		for (let i = 0; i < scratch.length; i++) total += scratch[i];
		if (Math.sqrt(total / scratch.length) >= QUIET) {
			for (let i = 0; i < scratch.length; i++) this.#bins[i] += scratch[i] / total;
			this.#loud++;
			if (this.#older > 0) this.#match += this.#dot / Math.sqrt(total * this.#older);
		}
		this.#dot = 0;
		this.#older = 0;
	}

	#fold(at: number): void {
		const bins = this.#bins;
		const period = this.#period;
		// A block mostly silent has no envelope to read.
		if (this.#loud >= FOLD / 2) {
			const mean = 1 / period;
			const half = Math.floor(SMOOTH / 2);
			let low = Number.POSITIVE_INFINITY;
			for (let i = 0; i < period; i++) {
				let sum = 0;
				for (let j = -half; j <= half; j++) sum += bins[(i + j + period) % period];
				low = Math.min(low, sum / SMOOTH / this.#loud);
			}
			const depth = 1 - low / mean;
			if (depth >= DEPTH && this.#match / this.#loud < REPEATS) {
				const samples = period * FOLD;
				this.buzz += samples;
				if (this.buzzEvents.length < EVENTS) this.buzzEvents.push({ at, samples, depth });
			}
		}
		bins.fill(0);
		this.#loud = 0;
		this.#match = 0;
	}
}
