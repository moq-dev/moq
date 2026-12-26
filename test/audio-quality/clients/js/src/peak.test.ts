import { expect, test } from "bun:test";
import { Peak } from "./peak.ts";
import { band, RATE, tone } from "./signal.test-util.ts";

const db = (amplitude: number) => 20 * Math.log10(amplitude);

function measure(...channels: Float32Array[]): { peak: number; clipped: number } {
	const meter = new Peak();
	// In render quanta, as the tap feeds it.
	for (let i = 0; i < channels[0].length; i += 128) {
		const quantum = channels.map((channel) => channel.subarray(i, i + 128));
		meter.push(quantum, quantum[0].length);
	}
	return { peak: meter.take(), clipped: meter.clipped };
}

/** A quarter-rate sine sampled 45 degrees off its crests, faded in so nothing rings but the tone. */
const between = (amplitude: number) =>
	Float32Array.from(
		{ length: RATE / 10 },
		(_, i) => Math.min(1, i / 480) * amplitude * Math.sin((Math.PI * i) / 2 + Math.PI / 4),
	);

test.each([
	["a 440 Hz tone", 440],
	["a 6 kHz tone", 6000],
	["a 15 kHz tone", 15_000],
])("%s peaks at its amplitude and clips nothing", (_, hz) => {
	const faded = tone(0.2, hz).map((x, i) => x * Math.min(1, i / 480));
	const { peak, clipped } = measure(faded);
	expect(Math.abs(db(peak) - db(0.5))).toBeLessThan(0.1);
	expect(clipped).toBe(0);
});

test("a peak between samples is read past full scale though no sample clips", () => {
	const signal = between(1.2);
	expect(Math.max(...signal)).toBeLessThan(1);
	const { peak, clipped } = measure(signal);
	expect(Math.abs(db(peak) - db(1.2))).toBeLessThan(0.1);
	expect(clipped).toBe(0);
});

test("a tone driven into full scale counts each clipped sample, and overshoots it between them", () => {
	const signal = tone(0.1, 1000, 1.5).map((x) => Math.max(-1, Math.min(1, x)));
	const flat = signal.filter((x) => Math.abs(x) === 1).length;
	const { peak, clipped } = measure(signal);
	expect(flat).toBeGreaterThan(0);
	expect(clipped).toBe(flat);
	expect(peak).toBeGreaterThan(1);
});

test("channels are measured alone, so opposite phases never cancel", () => {
	const left = between(1.2);
	expect(
		measure(
			left,
			left.map((x) => -x),
		).peak,
	).toBeCloseTo(measure(left).peak, 9);
	expect(measure(new Float32Array([1, 0]), new Float32Array([-1, 0])).clipped).toBe(2);
});

test("taking the peak starts the next one, and a channel that stops arriving is silent", () => {
	const meter = new Peak();
	meter.push([between(0.5)], RATE / 10);
	expect(meter.take()).toBeGreaterThan(0.4);
	// The kernel still spans the end of the tone, then nothing.
	meter.push([], 128);
	meter.take();
	meter.push([], 128);
	expect(meter.take()).toBe(0);
});

test("ffmpeg's EBU R128 true peak agrees on music", () => {
	const signal = band(4);
	const measured = Bun.spawnSync(
		["ffmpeg", "-hide_banner", "-nostats", "-f", "f32le", "-ar", String(RATE), "-ac", "1", "-i", "-"].concat([
			...["-af", "ebur128=peak=true", "-f", "null", "-"],
		]),
		{ stdin: new Uint8Array(signal.buffer) },
	);
	const reported = measured.stderr.toString().match(/True peak:\s+Peak:\s+(-?[\d.]+) dBFS/)?.[1];
	expect(reported).toBeDefined();
	expect(Math.abs(db(measure(signal).peak) - Number(reported))).toBeLessThan(0.2);
});
