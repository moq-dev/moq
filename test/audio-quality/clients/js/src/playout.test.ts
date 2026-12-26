/**
 * The click detector on what the browser player renders: arrivals replayed through its consumer,
 * ring, and render worklet step (`js/watch/src/audio/replay.test-util.ts`), fades and comfort noise
 * included, on a simulated clock.
 */
import { afterEach, beforeEach, expect, type Mock, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";
import { Renderer } from "../../../../../js/watch/src/audio/renderer.ts";
import { type Arrival, type Options, replay } from "../../../../../js/watch/src/audio/replay.test-util.ts";
import { AudioRingBuffer } from "../../../../../js/watch/src/audio/ring-buffer.ts";
import { Detector } from "./clicks.ts";

const RATE = 48_000;
const CONFIG = { codec: "opus", sampleRate: RATE, numberOfChannels: 1 } as Catalog.AudioConfig;
/** Samples before the first audio is settled: the start is its own test. */
const START = RATE / 2;

/** Twenty ms frames for `seconds` from media `from`, five a group, each arriving 30 ms after capture. */
function paced(seconds: number, from = 0, group = 0): Arrival[] {
	return Array.from({ length: seconds * 50 }, (_, i) => ({
		at: from + i * 20 + 30,
		timestamp: from + i * 20,
		group: group + Math.floor(i / 5),
		duration: 20,
	}));
}

/** Render `trace` and detect on what a listener hears. */
async function rendered(trace: Arrival[], options: Options): Promise<Detector> {
	const detector = new Detector({ rate: RATE });
	for await (const quantum of replay(trace, options)) detector.push([quantum.rendered]);
	return detector;
}

let warn: Mock<typeof console.warn>;
beforeEach(() => {
	warn = spyOn(console, "warn").mockImplementation(() => {});
});
afterEach(() => warn.mockRestore());

const options = (duration: number, more: Partial<Options> = {}): Options => ({
	rate: RATE,
	config: CONFIG,
	delay: Duration.millis(100),
	duration,
	...more,
});

test("an evenly paced sender renders without a click or a buzz once playing", async () => {
	const detector = await rendered(paced(6), options(6020));
	expect(detector.clickEvents.filter((click) => click.at > START)).toEqual([]);
	expect(detector.buzzEvents).toEqual([]);
});

test("playback starts without a click", async () => {
	const detector = await rendered(paced(6), options(6020));
	expect(detector.clickEvents).toEqual([]);
});

test("a frame missing inside a group renders without a click", async () => {
	const trace = paced(6).filter((_, i) => i !== 152);
	const detector = await rendered(trace, options(6020));
	expect(detector.clickEvents).toEqual([]);
});

test("running dry fades without a click, wherever in the tone and the quantum it happens", () => {
	const QUANTUM = 128;
	const clicked: string[] = [];
	for (const rate of [44_100, 48_000]) {
		for (const hz of [220, 440, 1000]) {
			// One sample of audio in the last quantum through all but one of them.
			for (const have of [1, 8, 32, 59, 96, 127]) {
				for (let phase = 0; phase < 12; phase++) {
					const tone = (from: number, count: number) =>
						Float32Array.from(
							{ length: count },
							(_, i) => 0.5 * Math.sin(2 * Math.PI * ((hz * (from + i)) / rate + phase / 12)),
						);
					const ring = new AudioRingBuffer({ rate, channels: 1, latency: 20 });
					const renderer = new Renderer(ring);
					const detector = new Detector({ rate });
					const render = (quanta: number) => {
						for (let q = 0; q < quanta; q++) {
							const output = new Float32Array(QUANTUM);
							renderer.render([output]);
							detector.push([output]);
						}
					};
					const dry = 10 * QUANTUM + have;
					ring.write(0, [tone(0, dry)]);
					// The quantum it runs dry in, and one more with nothing.
					render(12);
					const resume = 12 * QUANTUM;
					ring.write((resume / rate) * 1_000_000, [tone(resume, 20 * QUANTUM)]);
					render(18);
					expect(ring.underruns).toBeGreaterThan(0);
					if (detector.clicks > 0) clicked.push(`${hz} Hz at ${rate}, ${have} samples, phase ${phase}/12`);
				}
			}
		}
	}
	expect(clicked).toEqual([]);
});

test("a buffered declared silence plays comfort noise without a buzz or click", async () => {
	const detector = await silence();
	expect(detector.buzz).toBe(0);
	expect(detector.clickEvents).toEqual([]);
});

/** Two seconds of talk, the publisher's end at 2 s, and the next utterance from 2.3 s, held ahead in a buffered ring. */
async function silence(): Promise<Detector> {
	const first = paced(2);
	const end: Arrival = { at: 2030, timestamp: 2000, group: 100, duration: 0, end: true };
	const second = paced(2, 2300, 200);
	const detector = new Detector({ rate: RATE });
	let energy = 0;
	for await (const quantum of replay(
		[...first, end, ...second],
		options(5000, { delay: Duration.millis(500), lookahead: 1000 }),
	)) {
		detector.push([quantum.rendered]);
		if (quantum.at > 2600 && quantum.at < 2700) for (const sample of quantum.rendered) energy += sample * sample;
	}
	expect(energy).toBeGreaterThan(0);
	expect(energy).toBeLessThan(0.01);
	return detector;
}

test("a declared pause is no stall, and an outage of the same length is one", async () => {
	// A talker released for 1.5 s: the publisher declares the end, and the next utterance resumes.
	const talk = paced(2);
	const end: Arrival = { at: 2030, timestamp: 2000, group: 100, duration: 0, end: true };
	const resumed = paced(2, 3500, 200);
	// The same gap with nothing declared is media that never came.
	const outage = [...talk, ...paced(2, 3500, 200)];
	const stalled = async (trace: Arrival[]) => {
		let quanta = 0;
		let silent = 0;
		for await (const quantum of replay(trace, options(5600))) {
			if (quantum.at < 2500 || quantum.at > 3400) continue;
			if (quantum.stalled) quanta++;
			if (quantum.silent) silent++;
		}
		return { quanta, silent };
	};
	const paused = await stalled([...talk, end, ...resumed]);
	expect(paused.quanta).toBe(0);
	expect(paused.silent).toBeGreaterThan(0);
	const lost = await stalled(outage);
	expect(lost.quanta).toBeGreaterThan(0);
	expect(lost.silent).toBe(0);
});

test("a replay renders the same comfort noise every run", async () => {
	const render = async () => {
		const out: number[] = [];
		let noise = 0;
		const trace = [
			...paced(2),
			{ at: 2030, timestamp: 2000, group: 100, duration: 0, end: true },
			...paced(2, 3500, 200),
		];
		for await (const quantum of replay(trace, options(5600))) {
			out.push(...quantum.rendered);
			if (quantum.silent) for (const x of quantum.rendered) noise += x * x;
		}
		return { out, noise };
	};
	const first = await render();
	// Guards the comparison: a pause with no comfort noise in it would match vacuously.
	expect(first.noise).toBeGreaterThan(0);
	expect((await render()).out).toEqual(first.out);
});
