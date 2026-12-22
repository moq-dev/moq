import { expect, test } from "bun:test";
import { STEP_MS, stepFrequency } from "../../../../interop/clients/js/src/pattern.ts";
import { CYCLE_MS, edges, samplesOf, sounding } from "./lipsync.ts";
import { video } from "./video.ts";

const RATE = 48_000;

/** The pattern's tone for `ms`, sounding the media time `mediaAt` says at each instant, or silence. */
function tone(ms: number, mediaAt: (at: number) => number | undefined): Float32Array {
	const pcm = new Float32Array((ms * RATE) / 1000);
	for (let i = 0; i < pcm.length; i++) {
		const media = mediaAt((i * 1000) / RATE);
		if (media === undefined || media < 0) continue;
		// A time stretch keeps the pitch, so the tone runs on the output's time whatever the media's pace.
		pcm[i] = 0.5 * Math.sin((2 * Math.PI * stepFrequency(Math.floor(media / STEP_MS)) * i) / RATE);
	}
	return pcm;
}

const pictures = (ms: number, mediaAt: (at: number) => number) =>
	Array.from({ length: Math.floor((ms * 30) / 1000) }, (_, i) => {
		const media = (i * 1000) / 30;
		return { at: media - mediaAt(0), media };
	});

test("an edge is placed within an analysis hop of where the tone steps", () => {
	const marks = edges({ pcm: tone(4000, (at) => at), rate: RATE, start: 1000 });
	expect(marks).toHaveLength(19);
	for (const [i, mark] of marks.entries()) {
		const media = (i + 1) * STEP_MS;
		expect(Math.abs(mark.at - 1000 - media)).toBeLessThanOrEqual(2);
		expect(mark.media).toBe(media % CYCLE_MS);
	}
});

test("the media sounding is told past the tone table's repeat and through a stretch", () => {
	// Media runs 10% fast from 1 s, as a player catching up plays it.
	const media = (at: number) => (at < 1000 ? at : 1000 + (at - 1000) * 1.1);
	const marks = edges({ pcm: tone(8000, media), rate: RATE, start: 0 });
	for (const at of [500, 1500, 4000, 7500]) {
		expect(Math.abs((sounding(marks, at, media(at) + 300) as number) - media(at))).toBeLessThan(4);
	}
});

test("a silence or a skip says nothing about the media sounding across it", () => {
	const skipped = edges({ pcm: tone(4000, (at) => (at < 2050 ? at : at + 730)), rate: RATE, start: 0 });
	expect(sounding(skipped, 2050, 2050)).toBeUndefined();
	expect(sounding(skipped, 1500, 1500)).toBeCloseTo(1500, -1);
	expect(sounding(skipped, 3000, 3730)).toBeCloseTo(3730, -1);
	const silent = edges({
		pcm: tone(4000, (at) => (at > 1500 && at < 2300 ? undefined : at)),
		rate: RATE,
		start: 0,
	});
	expect(sounding(silent, 1900, 1900)).toBeUndefined();
});

test.each([-120, 0, 45, 200])("a picture %i ms off its sound measures as that skew", (skew) => {
	// The sound plays `skew` ahead of the picture beside it, which the metric reads as video behind.
	const ms = 8000;
	const samples = samplesOf(
		{ pcm: tone(ms, (at) => at + skew), rate: RATE, start: 0 },
		pictures(ms, () => 0),
		240,
	);
	const frames = samples.flatMap((sample) => sample.frames ?? []);
	const metrics = video({ frames, ladder: [], schedule: [], audioBitrate: undefined, from: 1000, to: 7000 });
	expect(metrics.video_skew_ms.length).toBeGreaterThan(170);
	for (const measured of metrics.video_skew_ms) expect(Math.abs(measured - skew)).toBeLessThanOrEqual(4);
	expect(metrics.video_freezes_total).toBe(0);
});

test("silence counts from the first sound, and each gap once", () => {
	const pcm = tone(4000, (at) => (at < 500 || (at >= 2000 && at < 2100) || at >= 3600 ? undefined : at));
	const samples = samplesOf({ pcm, rate: RATE, start: 0 }, [], 240);
	expect(samples[0]?.stalled).toBe(true);
	expect(samples.at(-1)?.stalled).toBe(false);
	const gaps = samples.flatMap((sample) => sample.gaps ?? []);
	// The second is still open when the recording ends.
	expect(gaps).toHaveLength(2);
	expect(Math.abs((gaps[1]?.at ?? 0) - 3600)).toBeLessThan(5);
	expect(Math.abs((gaps[0]?.at ?? 0) - 2000)).toBeLessThan(5);
	expect(Math.abs((gaps[0]?.ms ?? 0) - 100)).toBeLessThan(8);
});
