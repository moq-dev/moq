import { describe, expect, test } from "bun:test";
import { fileURLToPath } from "node:url";
import { Detector } from "./clicks.ts";
import { band, detect, dropout, faded, noise, RATE, tone } from "./signal.test-util.ts";

/** The shape of the replays' synthetic syllable that once read as buzz: three harmonics, 150 to 187 Hz, swelling. */
function glide(): Float32Array {
	let phase = 0;
	return new Float32Array(RATE).map((_, i) => {
		phase += (2 * Math.PI * Math.min(187, 150 + (37 * i) / 1024)) / RATE;
		const level = 0.03 + 0.2 * Math.sin((Math.PI * i) / RATE) ** 2;
		return level * (Math.sin(phase) + 0.5 * Math.sin(2 * phase) + 0.25 * Math.sin(3 * phase));
	});
}

describe("clean controls", () => {
	test.each([
		["-20 dBFS noise", noise(10, 0.1)],
		["-60 dBFS noise", noise(10, 0.001, 3)],
		["a 440 Hz tone", tone(10, 440)],
		["a 6 kHz tone", tone(10, 6000, 0.3)],
		["chords under drums", band(16)],
		["a tone at half the fold's rate", tone(10, 187.5)],
		["a voice gliding onto 187 Hz", glide()],
	])("%s has no click or buzz", (_, signal) => {
		const detector = detect(signal);
		expect(detector.clickEvents).toEqual([]);
		expect(detector.buzzEvents).toEqual([]);
	});

	test("a de-click fade into and out of a dropout is no click", () => {
		const detector = detect(dropout(tone(2, 440), RATE / 2 + 17, 4800, 64));
		expect(detector.clicks).toBe(0);
	});
});

describe("broken fixtures", () => {
	test("a hard dropout in a tone is two clicks, where it cuts and where it resumes", () => {
		const cut = RATE / 2 + 17;
		const detector = detect(dropout(tone(2, 440), cut, 4800));
		expect(detector.clicks).toBe(2);
		const [first, second] = detector.clickEvents.map((e) => e.at);
		expect(Math.abs(first - cut)).toBeLessThanOrEqual(3);
		expect(Math.abs(second - (cut + 4800))).toBeLessThanOrEqual(3);
	});

	test("a dropout at a zero crossing still steps the slope", () => {
		const cut = RATE / 2;
		const signal = tone(2, 375);
		// 375 Hz crosses zero every 64 samples, and RATE / 2 is a multiple of it.
		expect(Math.abs(signal[cut])).toBeLessThan(1e-9);
		expect(detect(dropout(signal, cut, 960)).clicks).toBe(2);
	});

	test("a skip that drops part of a period is one click", () => {
		const signal = tone(2, 440);
		const skipped = new Float32Array(signal.length - 37);
		skipped.set(signal.subarray(0, RATE / 2));
		skipped.set(signal.subarray(RATE / 2 + 37), RATE / 2);
		expect(detect(skipped).clicks).toBe(1);
	});

	test("a hard dropout in music is found between drum hits", () => {
		const signal = band(4);
		// Between the kick on the beat and the hat on the next eighth.
		const cut = 2 * RATE + RATE / 8;
		expect(detect(dropout(signal, cut, 2400)).clicks).toBe(2);
	});

	test("comfort noise faded every render quantum is a buzz, and the same noise unfaded is not", () => {
		const comfort = noise(2, 0.001, 4);
		const buzz = detect(faded(comfort, 128, 64));
		// Every whole fold of the two seconds.
		expect(buzz.buzz).toBe(Math.floor(comfort.length / (128 * 64)) * 128 * 64);
		expect(buzz.clicks).toBe(0);
		expect(detect(comfort).buzz).toBe(0);
	});

	test("a buzz at another period needs the detector folded at that period", () => {
		const comfort = faded(noise(2, 0.01, 5), 480, 240);
		expect(detect(comfort).buzz).toBe(0);
		expect(detect(comfort, 480).buzz).toBeGreaterThan(0);
	});
});

test("detection is the same however the stream is split", () => {
	// Between drum hits: a cut under a hi-hat burst is masked by it, and its residual hides the step.
	const signal = dropout(band(3), RATE + RATE / 8 + 333, 1000);
	const whole = new Detector({ rate: RATE });
	whole.push([signal]);
	const split = detect(signal);
	expect(split.clickEvents).toEqual(whole.clickEvents);
	expect(split.clicks).toBeGreaterThan(0);
});

test("channels are mixed before detection", () => {
	const left = dropout(tone(1, 440), RATE / 2 + 5, 480);
	const right = tone(1, 440);
	const detector = new Detector({ rate: RATE });
	detector.push([left, right]);
	expect(detector.clicks).toBe(2);
});

// The real-data control: the checked-in clips are clean, so the detector finds nothing in them,
// the music's drum attacks included.
test.each(["speech", "music"])("the %s clip has no click or buzz", (clip) => {
	const decoded = Bun.spawnSync([
		"ffmpeg",
		"-v",
		"error",
		"-i",
		fileURLToPath(new URL(`../../../clips/${clip}.opus`, import.meta.url)),
		"-ar",
		String(RATE),
		"-f",
		"f32le",
		"-",
	]);
	expect(decoded.success).toBe(true);
	const interleaved = new Float32Array(
		decoded.stdout.buffer,
		decoded.stdout.byteOffset,
		decoded.stdout.byteLength / 4,
	);
	const left = interleaved.filter((_, i) => i % 2 === 0);
	const right = interleaved.filter((_, i) => i % 2 === 1);
	const detector = new Detector({ rate: RATE });
	detector.push([left, right]);
	expect(detector.clickEvents).toEqual([]);
	expect(detector.buzzEvents).toEqual([]);
});
