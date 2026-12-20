/**
 * Seeded signals for the click detector's tests and the fixtures built on it.
 *
 * @module
 */
import { Detector } from "./clicks.ts";

/** The rate every fixture is at. */
export const RATE = 48_000;

/** Mulberry32, so every fixture is the same on every run. */
function random(seed: number): () => number {
	let state = seed;
	return () => {
		state = (state + 0x6d2b79f5) | 0;
		let t = state;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

export function tone(seconds: number, hz: number, amplitude = 0.5): Float32Array {
	const out = new Float32Array(Math.round(seconds * RATE));
	for (let i = 0; i < out.length; i++) out[i] = amplitude * Math.sin((2 * Math.PI * hz * i) / RATE);
	return out;
}

/** Uniform noise at `rms`. */
export function noise(seconds: number, rms: number, seed = 1): Float32Array {
	const next = random(seed);
	const out = new Float32Array(Math.round(seconds * RATE));
	const amplitude = rms * Math.sqrt(3);
	for (let i = 0; i < out.length; i++) out[i] = (next() * 2 - 1) * amplitude;
	return out;
}

/**
 * Sustained chords under a drum loop at 120 bpm: a kick (a falling sine with a 1 ms attack), a snare
 * (a noise burst over a tone), and hi-hats (a short burst of differentiated noise) on every eighth.
 * Real drums start this fast, but never from a step.
 */
export function band(seconds: number, seed = 2): Float32Array {
	const next = random(seed);
	const out = new Float32Array(Math.round(seconds * RATE));
	const chords = [
		[220, 277.18, 329.63],
		[196, 246.94, 293.66],
		[174.61, 220, 261.63],
		[196, 246.94, 311.13],
	];
	const beat = RATE / 2;
	for (let i = 0; i < out.length; i++) {
		const chord = chords[Math.floor(i / (4 * beat)) % chords.length];
		let x = 0;
		for (const hz of chord) x += 0.08 * Math.sin((2 * Math.PI * hz * i) / RATE);
		out[i] = x;
	}
	const attack = Math.round(RATE / 1000);
	const hit = (at: number, length: number, voice: (t: number, k: number) => number) => {
		for (let k = 0; k < length && at + k < out.length; k++) {
			const envelope = Math.min(1, k / attack) * Math.exp(-k / (length / 5));
			out[at + k] += envelope * voice(k / RATE, k);
		}
	};
	let previous = 0;
	for (let at = 0; at < out.length; at += beat / 2) {
		const eighth = Math.round(at / (beat / 2));
		hit(at, RATE / 20, () => {
			const white = next() * 2 - 1;
			const hat = white - previous;
			previous = white;
			return 0.15 * hat;
		});
		if (eighth % 4 === 0)
			hit(at, RATE / 4, (t) => 0.6 * Math.sin(2 * Math.PI * (40 * t + 60 * (1 - Math.exp(-t * 30)))));
		if (eighth % 4 === 2) hit(at, RATE / 6, (t) => 0.3 * (next() * 2 - 1) + 0.2 * Math.sin(2 * Math.PI * 190 * t));
	}
	return out;
}

export function detect(signal: Float32Array, period?: number): Detector {
	const detector = new Detector({ rate: RATE, period });
	// In render quanta, as the tap feeds it.
	for (let i = 0; i < signal.length; i += 128) detector.push([signal.subarray(i, Math.min(signal.length, i + 128))]);
	return detector;
}

/** Fade `signal` down to silence ending at `at`, and back up after `gap` samples, each over `ramp` samples. */
export function dropout(signal: Float32Array, at: number, gap: number, ramp = 0): Float32Array {
	const out = signal.slice();
	for (let i = 0; i < ramp; i++) out[at - ramp + i] *= 1 - (i + 1) / ramp;
	out.fill(0, at, at + gap);
	for (let i = 0; i < ramp; i++) out[at + gap + i] *= (i + 1) / ramp;
	return out;
}

/** Comfort noise as the render worklet fades it: each `period` samples fade in over `ramp`. */
export function faded(signal: Float32Array, period: number, ramp: number): Float32Array {
	const out = signal.slice();
	for (let i = 0; i < out.length; i++) {
		const k = i % period;
		if (k < ramp) out[i] *= (k + 1) / ramp;
	}
	return out;
}
