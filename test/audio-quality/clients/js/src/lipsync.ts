/**
 * Reads a native A/V row's lip sync back out of the files the player wrote.
 *
 * `moq play --output-video --output-audio` leaves what it presented, when. Both carry media QA's
 * pattern (`test/interop/clients/js/src/pattern.ts`): each picture paints its frame number, and the
 * tone steps to the next frequency every {@link STEP_MS}. So the picture says what media it shows and
 * the waveform says what media is sounding, and neither is taken from the player's own clock.
 *
 * Pure: `../native-av.ts` is the command that reads the files.
 *
 * @module
 */
import { decode, FPS, FRAME_BITS, STEP_MS, STEPS, stepFrequency } from "../../../../interop/clients/js/src/pattern.ts";
import { type Frame, type Ms, SAMPLE_INTERVAL_MS, type Sample, SILENCE_RMS } from "./schema.ts";

/** A `frame` line of the player's `--metrics`: times in microseconds, `wall` on the Unix epoch. */
export type Presented = { type: "frame"; index: number; pts: number; wall: number };

/** The player's last `--metrics` line. */
export type Manifest = {
	type: "manifest";
	transport?: string;
	video?: { rendition?: string; codec?: string; decoder?: string; frames: number };
	audio?: {
		rendition?: string;
		codec?: string;
		sample_rate: number;
		channels: number;
		start: number;
		frames: number;
	};
};

/** One channel of what the player sounded, from `start` on the row's clock. */
export type Heard = { pcm: Float32Array; rate: number; start: Ms };

/** An instant on the row's clock, and the media time sounding then. */
export type Mark = { at: Ms; media: Ms };

/** The render quantum the browser rows count silence in. */
const QUANTUM = 128;

/** What a frequency is read from: long enough to tell steps 140 Hz apart, short enough to place an edge. */
const WINDOW_MS = 20;
const HOP_MS = 2;

/** Windows in a row on one step before it counts, so a splice's smear is not one. */
const RUN = Math.ceil(WINDOW_MS / HOP_MS);

/** A Hann-windowed bank of the pattern's tones at one rate. */
function bank(rate: number) {
	const frames = Math.round((WINDOW_MS * rate) / 1000);
	const tones = Array.from({ length: STEPS }, (_, step) => {
		const omega = (2 * Math.PI * stepFrequency(step)) / rate;
		const re = new Float32Array(frames);
		const im = new Float32Array(frames);
		for (let i = 0; i < frames; i++) {
			const hann = 0.5 - 0.5 * Math.cos((2 * Math.PI * (i + 0.5)) / frames);
			re[i] = hann * Math.cos(omega * i);
			im[i] = hann * Math.sin(omega * i);
		}
		return { re, im };
	});
	/** The loudest step in the window from `from`, or undefined in silence. */
	return (pcm: Float32Array, from: number): number | undefined => {
		let best: { step: number; power: number } | undefined;
		for (const [step, { re, im }] of tones.entries()) {
			let a = 0;
			let b = 0;
			for (let i = 0; i < frames; i++) {
				const sample = pcm[from + i] as number;
				a += sample * (re[i] as number);
				b += sample * (im[i] as number);
			}
			const power = a * a + b * b;
			if (!best || power > best.power) best = { step, power };
		}
		// The Hann window's coherent gain halves a sine's amplitude, and correlating halves it again.
		return best && Math.sqrt(best.power) * 4 > frames * SILENCE_RMS ? best.step : undefined;
	};
}

/**
 * Every tone step's edge: when it sounded, and the media time it stands for within the pattern's
 * {@link CYCLE_MS}. Only an edge onto the very next step counts, since a skip's lands mid-step.
 */
export function edges({ pcm, rate, start }: Heard): Mark[] {
	const loudest = bank(rate);
	const hop = Math.round((HOP_MS * rate) / 1000);
	const window = Math.round((WINDOW_MS * rate) / 1000);
	const marks: Mark[] = [];
	let playing: number | undefined;
	let run: { step: number | undefined; from: number; windows: number } | undefined;
	for (let from = 0; from + window <= pcm.length; from += hop) {
		const step = loudest(pcm, from);
		if (run?.step !== step || !run) run = { step, from, windows: 0 };
		if (++run.windows !== RUN) continue;
		// The new step outweighs the old once the window's center crosses the edge.
		const at = start + ((run.from + (window - hop) / 2) / rate) * 1000;
		if (step !== undefined && playing !== undefined && step === (playing + 1) % STEPS) {
			marks.push({ at, media: step * STEP_MS });
		}
		playing = step;
	}
	return marks;
}

/** How long the tone table lasts before it repeats, which bounds the skew it can tell. */
export const CYCLE_MS = STEPS * STEP_MS;

/** Times this far apart have audio missing or repeated between them, rather than stretched. */
const BRIDGE_MS = 2 * STEP_MS;

/**
 * The media time sounding at `at`, by the edges either side, on the repeat of the tone table nearest
 * `near`. Undefined where a silence or a skip leaves no edge close enough to say.
 */
export function sounding(marks: Mark[], at: Ms, near: Ms): Ms | undefined {
	let low = 0;
	let high = marks.length;
	while (low < high) {
		const mid = (low + high) >> 1;
		if ((marks[mid] as Mark).at <= at) low = mid + 1;
		else high = mid;
	}
	const [before, after] = [marks[low - 1], marks[low]];
	if (!before || !after || after.at - before.at > BRIDGE_MS) return undefined;
	// Between consecutive edges the tone plays one step, however much the player stretched it.
	if ((after.media - before.media + CYCLE_MS) % CYCLE_MS !== STEP_MS) return undefined;
	const media = before.media + ((at - before.at) / (after.at - before.at)) * STEP_MS;
	return media + Math.round((near - media) / CYCLE_MS) * CYCLE_MS;
}

/** The media time a picture `width` wide shows by its painted counter, or undefined if it is not legible. */
export function pictured(luma: Uint8Array, width: number, pts: Ms): Ms | undefined {
	const pixels = new Uint8ClampedArray(luma.length * 4);
	for (const [i, y] of luma.entries()) pixels[i * 4] = y;
	const id = decode(pixels, width, luma.length / width)?.frameId;
	if (id === undefined) return undefined;
	const wrap = 2 ** FRAME_BITS;
	const near = (pts * FPS) / 1000;
	return ((id + Math.round((near - id) / wrap) * wrap) * 1000) / FPS;
}

/** A picture as it went up: when, and what media it showed. */
export type Picture = { at: Ms; media: Ms };

/**
 * The samples of a row whose pictures are `height` lines, at the browser probe's interval, from first audio to the end of what sounded.
 * The playhead is what the waveform says, the clock has none to compare with, and the file's own
 * frame count is the render clock.
 */
export function samplesOf(heard: Heard, pictures: Picture[], height: number): Sample[] {
	const marks = edges(heard);
	const at = (frame: number) => heard.start + (frame / heard.rate) * 1000;
	const frames: Frame[] = pictures.map((picture) => {
		const audio = sounding(marks, picture.at, picture.media);
		return { at: picture.at, timestamp: picture.media, height, ...(audio !== undefined && { audio }) };
	});
	const samples: Sample[] = [];
	const interval = Math.round((SAMPLE_INTERVAL_MS * heard.rate) / 1000 / QUANTUM) * QUANTUM;
	let [quanta, quiet, picture] = [0, 0, 0];
	let gap: { from: number; quanta: number } | undefined;
	let gaps: NonNullable<Sample["gaps"]> = [];
	const closed = ({ from, quanta }: { from: number; quanta: number }) => ({
		at: (from / heard.rate) * 1000,
		ms: ((quanta * QUANTUM) / heard.rate) * 1000,
		quanta,
		short: 0,
	});
	for (let from = 0; from + interval <= heard.pcm.length; from += interval) {
		for (let q = from; q < from + interval; q += QUANTUM) {
			const block = heard.pcm.subarray(q, q + QUANTUM);
			const silent = Math.sqrt(block.reduce((sum, x) => sum + x * x, 0) / QUANTUM) < SILENCE_RMS;
			// Counted from the first sound, as the page's tap does.
			if (!silent || quanta > 0) quanta++;
			if (silent && quanta > 0) {
				quiet++;
				gap ??= { from: q, quanta: 0 };
				gap.quanta++;
			} else if (gap) {
				gaps.push(closed(gap));
				gap = undefined;
			}
		}
		const now = at(from + interval);
		const shown: Frame[] = [];
		while (picture < frames.length && (frames[picture] as Frame).at <= now) shown.push(frames[picture++] as Frame);
		const near = shown.at(-1)?.timestamp ?? samples.at(-1)?.timestamp ?? 0;
		const timestamp = sounding(marks, now, near);
		samples.push({
			at: now,
			render: ((from + interval) / heard.rate) * 1000,
			stalled: quanta === 0,
			...(timestamp !== undefined && { timestamp }),
			quanta,
			quiet,
			...(gaps.length > 0 && { gaps }),
			...(shown.length > 0 && { frames: shown }),
		});
		gaps = [];
	}
	// Silence still open at the end counts, as the page's tap does.
	const tail = samples.at(-1);
	if (gap && tail) tail.gaps = [...(tail.gaps ?? []), closed(gap)];
	return samples;
}
