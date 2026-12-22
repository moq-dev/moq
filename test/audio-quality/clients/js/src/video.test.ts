import { expect, test } from "bun:test";
import harness from "../../../ladder.json";
import type { Frame, RateStep, Rung } from "./schema.ts";
import { cadence, freezes, rated, recovered, rungOf, video } from "./video.ts";

const ladder: Rung[] = [
	{ name: "hi", bitrate: 1_200_000, height: 480, framerate: 30 },
	{ name: "mid", bitrate: 500_000, height: 360, framerate: 30 },
	{ name: "lo", bitrate: 200_000, height: 240, framerate: 30 },
];
const AUDIO = 160_000;
const INTERVAL = 1000 / 30;

/** Pictures every frame interval from `from` to `to`, at `height`, with audio `skew` ahead of each. */
function run(from: number, to: number, height: number, skew = 0): Frame[] {
	const frames: Frame[] = [];
	for (let at = from; at < to; at += INTERVAL)
		frames.push({ at, timestamp: at - 100, height, audio: at - 100 + skew });
	return frames;
}

test("a coded height padded past the advertised one still names its rung", () => {
	expect(rungOf(ladder, 368)?.name).toBe("mid");
	expect(rungOf(ladder, 480)?.name).toBe("hi");
	expect(rungOf([{ name: "x" }], 480)).toBeUndefined();
});

test("a freeze is a gap past two frame intervals, including a picture held to the window's end", () => {
	const frames = [...run(0, 1000, 480), ...run(1500, 2000, 480)];
	const found = freezes(frames, INTERVAL, 0, 3000);
	expect(found).toHaveLength(2);
	expect(found[0]?.end).toBe(1500);
	// The last picture went up just short of 2000, and nothing followed before 3000.
	expect(found[1]?.end).toBe(3000);
	// Two intervals exactly is not a freeze; one more frame's worth is.
	const steady = [
		{ at: 0, timestamp: 0, height: 480 },
		{ at: 2 * INTERVAL, timestamp: 0, height: 480 },
	];
	expect(freezes(steady, INTERVAL, 0, 2 * INTERVAL)).toHaveLength(0);
});

test("video recovers at its first two seconds without a freeze after the rate comes back", () => {
	const z = (start: number, end: number) => ({ start, end });
	// Nothing froze: recovered at once.
	expect(recovered([], 10_000, 20_000)).toBe(10_000);
	// A freeze running across the rise, then a short gap and another, then clear.
	expect(recovered([z(9_000, 10_500), z(11_000, 11_400)], 10_000, 20_000)).toBe(11_400);
	// A lone hiccup after two clear seconds is not the congestion lasting.
	expect(recovered([z(12_500, 12_700)], 10_000, 20_000)).toBe(10_000);
	// Freezing to within two seconds of the next change never recovered: it lasts to the change.
	expect(recovered([z(10_000, 19_000)], 10_000, 20_000)).toBe(20_000);
});

test("a row with no picture in its window measures no video", () => {
	const metrics = video({ frames: [], ladder, schedule: [], audioBitrate: AUDIO, from: 0, to: 10_000 });
	expect(metrics.video_freezes_total).toBeNull();
	expect(metrics.video_switches_total).toBeNull();
});

test("an unshaped steady row freezes never and switches never, and grades no steps", () => {
	const metrics = video({
		frames: run(0, 10_000, 480, 25),
		ladder,
		schedule: [],
		audioBitrate: AUDIO,
		from: 0,
		to: 10_000,
	});
	expect(metrics).toMatchObject({
		video_freezes_total: 0,
		video_freeze_ms_max: 0,
		video_bursts_total: 0,
		video_switches_total: 0,
		video_reversals_max: null,
		video_downgrade_ms_max: null,
		video_upgrade_ms_max: null,
		video_recover_ms_max: null,
	});
	expect(Math.max(...metrics.video_cadence_ms)).toBeCloseTo(0, 6);
	expect(new Set(metrics.video_skew_ms.map(Math.round))).toEqual(new Set([25]));
});

// The staircase: 4 Mbit/s, down to 1 Mbit/s at 10 s and 450 kbit/s at 20 s, then 4 Mbit/s at 30 s.
const schedule: RateStep[] = [
	{ at: -5000, bps: 4_000_000 },
	{ at: 10_000, bps: 1_000_000 },
	{ at: 20_000, bps: 450_000 },
	{ at: 30_000, bps: 4_000_000 },
];

test("a ladder that steps down once per stair and back up grades each stair", () => {
	const frames = [
		...run(0, 10_500, 480),
		// Down to mid 500 ms after the first stair.
		...run(10_500, 21_000, 360),
		// A freeze across the second stair, then lo 1.5 s after it.
		...run(21_500, 30_200, 240),
		// Back on top 2 s after the rate returns, after one more freeze.
		...run(30_800, 32_000, 240),
		...run(32_000, 40_000, 480),
	];
	const metrics = video({ frames, ladder, schedule, audioBitrate: AUDIO, from: 0, to: 40_000 });
	expect(metrics.video_freezes_total).toBe(2);
	expect(metrics.video_freeze_ms_max).toBeCloseTo(600, 0);
	expect(metrics.video_downgrade_ms_max).toBeCloseTo(1500, 0);
	expect(metrics.video_upgrade_ms_max).toBeCloseTo(2000, 0);
	expect(metrics.video_recover_ms_max).toBeCloseTo(800, 0);
	expect(metrics.video_switches_total).toBe(3);
	expect(metrics.video_reversals_max).toBe(0);
});

test("a rung that never steps down, or never comes back, lasts to the next change", () => {
	const stuck = video({ frames: run(0, 40_000, 480), ladder, schedule, audioBitrate: AUDIO, from: 0, to: 40_000 });
	// Top plus audio fits neither stair down, so each waits out its whole 10 s; the rate's return finds
	// the top rung already playing.
	expect(stuck.video_downgrade_ms_max).toBe(10_000);
	expect(stuck.video_upgrade_ms_max).toBe(0);

	const low = video({
		frames: [...run(0, 10_200, 480), ...run(10_200, 40_000, 240)],
		ladder,
		schedule,
		audioBitrate: AUDIO,
		from: 0,
		to: 40_000,
	});
	expect(low.video_upgrade_ms_max).toBe(10_000);
});

test("a rung oscillating within a stair counts each turn back", () => {
	const frames = [
		...run(0, 10_000, 480),
		...run(10_000, 11_000, 360),
		...run(11_000, 12_000, 480),
		...run(12_000, 13_000, 360),
		...run(13_000, 40_000, 360),
	];
	const metrics = video({ frames, ladder, schedule, audioBitrate: AUDIO, from: 0, to: 40_000 });
	// hi to mid is the step, back to hi turns back once, and down to mid again turns back twice.
	expect(metrics.video_reversals_max).toBe(2);
});

test("a drop walked down two rungs ends its downgrade at the rung that fits, and does not oscillate", () => {
	// One stair from 4 Mbit/s straight to 450 kbit/s, where only lo plus audio fits.
	const bloat: RateStep[] = [
		{ at: -5000, bps: 4_000_000 },
		{ at: 10_000, bps: 450_000 },
		{ at: 20_000, bps: 4_000_000 },
	];
	const frames = [
		...run(0, 10_500, 480),
		// mid plus audio still overflows 450 kbit/s, so only lo, 3 s after the drop, ends it.
		...run(10_500, 13_000, 360),
		...run(13_000, 20_500, 240),
		...run(20_500, 21_000, 360),
		...run(21_000, 30_000, 480),
	];
	const metrics = video({ frames, ladder, schedule: bloat, audioBitrate: AUDIO, from: 0, to: 30_000 });
	expect(metrics.video_downgrade_ms_max).toBeCloseTo(3000, 0);
	expect(metrics.video_switches_total).toBe(4);
	expect(metrics.video_reversals_max).toBe(0);
});

test("cadence catches sub-freeze micro-stutters and rapid burst dumps", () => {
	// 30 fps (33.33 ms interval): one 55 ms micro-stutter (below the 66.67 ms freeze threshold),
	// followed by two frames dumped 4 ms apart after a delay drop.
	const frames: Frame[] = [
		{ at: 0, timestamp: 0, height: 480 },
		{ at: INTERVAL, timestamp: INTERVAL, height: 480 },
		{ at: INTERVAL + 55, timestamp: 2 * INTERVAL, height: 480 },
		{ at: INTERVAL + 59, timestamp: 3 * INTERVAL, height: 480 },
		{ at: INTERVAL + 63, timestamp: 4 * INTERVAL, height: 480 },
	];
	const metrics = video({ frames, ladder, schedule: [], audioBitrate: AUDIO, from: 0, to: INTERVAL + 63 });
	expect(metrics.video_freezes_total).toBe(0);
	expect(metrics.video_bursts_total).toBe(2);
	expect(Math.max(...metrics.video_cadence_ms)).toBeCloseTo(INTERVAL - 4, 4);
	const scoped = cadence(frames, INTERVAL, INTERVAL + 56, 1000);
	expect(scoped.bursts).toBe(2);
	expect(scoped.errors).toHaveLength(2);
});

test("a freeze straddling the window's start counts only its part inside", () => {
	const frames = [
		{ at: 3000, timestamp: 0, height: 480 },
		{ at: 6000, timestamp: 0, height: 480 },
	];
	expect(freezes(frames, INTERVAL, 5000, 6000)).toEqual([{ start: 5000, end: 6000 }]);
});

test("a ladder naming no frame rate falls back to the default interval", () => {
	const metrics = video({
		frames: run(0, 1000, 480),
		ladder: [],
		schedule: [],
		audioBitrate: AUDIO,
		from: 0,
		to: 1000,
	});
	expect(metrics.video_freezes_total).toBe(0);
});

test("a ladder without declared bitrates is rated by what the harness encoded, and grades its switches", () => {
	// As the catalog advertises it: heights, one padded to whole macroblocks, and no bitrate.
	const advertised: Rung[] = [
		{ name: "hi", height: 480, framerate: 30 },
		{ name: "mid", height: 368, framerate: 30 },
		{ name: "lo", height: 240, framerate: 30 },
	];
	const known = rated(advertised, harness);
	expect(known.map((r) => r.bitrate)).toEqual([1_200_000, 500_000, 200_000]);

	const frames = [...run(0, 10_500, 480), ...run(10_500, 21_500, 360), ...run(21_500, 32_000, 240)];
	const row = { frames: [...frames, ...run(32_000, 40_000, 480)], schedule, from: 0, to: 40_000 };
	expect(video({ ...row, ladder: known, audioBitrate: harness.audio })).toMatchObject({
		video_switches_total: 3,
		video_downgrade_ms_max: expect.closeTo(1500, 0),
		video_upgrade_ms_max: expect.closeTo(2000, 0),
	});
	// Unrated, none of them is measured, rather than a zero nobody counted.
	expect(video({ ...row, ladder: advertised, audioBitrate: harness.audio })).toMatchObject({
		video_switches_total: null,
		video_reversals_max: null,
		video_downgrade_ms_max: null,
		video_upgrade_ms_max: null,
	});
});

test("a declared bitrate wins, and a rung the harness never encoded stays unrated", () => {
	const known = rated(
		[{ name: "declared", bitrate: 900_000, height: 480 }, { name: "foreign", height: 720 }, { name: "sizeless" }],
		harness,
	);
	expect(known.map((r) => r.bitrate)).toEqual([900_000, undefined, undefined]);
	expect(rated([{ name: "hi", height: 480 }], undefined)[0]?.bitrate).toBeUndefined();
});
