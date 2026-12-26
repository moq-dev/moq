import { describe, expect, test } from "bun:test";
import { analyze, type Input, percentile, recovery } from "./analyze.ts";
import type { Sample, Shaper } from "./schema.ts";

const row = { runtime: "chromium", codec: "opus", rate: 48000, profile: "mild" } as const;
const counters = { packets: 100, lost: 0, overflowed: 0, throttled: 0, delayed: 100, reordered: 0, socketDropped: 0 };
const shaper: Shaper = { seed: 7, status: 0, up: counters, down: counters };

/** A clean run: 40 s of samples, the render clock 1000 ms behind the viewer's, the playhead 200 ms behind. */
function clean(): Sample[] {
	return Array.from({ length: 160 }, (_, i) => {
		const at = 1000 + i * 250;
		return {
			at,
			render: at - 1000,
			timestamp: at - 200,
			stalled: false,
			delay: 120,
			quanta: i * 94,
			quiet: 0,
		};
	});
}

const input = (samples: Sample[], extra: Partial<Input> = {}): Input => ({
	row,
	samples,
	environment: { transport: "webtransport" },
	voids: [],
	notes: [],
	shaper,
	schedule: [],
	warmupMs: 5000,
	...extra,
});

test("recovery ends back near the previous rest or on the shared clock", () => {
	const at = (lags: (number | "stalled")[]) =>
		lags.map((lag, i) => ({
			at: i * 250,
			lag: lag === "stalled" ? undefined : lag,
			stalled: lag === "stalled",
		}));
	// Resting 30 ms behind, jittering within a frame, then a stall and a trail that recovers.
	const rest = [30, 40, 25, 35, 30, 30];
	expect(recovery(at([...rest, "stalled", 400, 200, 60, 45, 30]), 20)).toBe(1000);
	// Ahead of where it rested counts too, as after a target rise.
	expect(recovery(at([...rest, -70, -20, 15, 30]), 20)).toBe(500);
	// Native Opus step: the shared clock moves, then audio settles on it, far from its old lag.
	expect(recovery(at([...rest, -14, -14, -3, -3, -3, -3]), 20)).toBe(500);
	expect(recovery(at([...rest, -3, -3, -3]), 20)).toBe(0);
	// Settling far from both the clock and the old rest lasts to the last sample.
	expect(recovery(at([...rest, 200, 200, 200]), 20)).toBe(500);
	expect(recovery(at(rest), 20)).toBe(0);
	// Nothing before the first sample to rest on.
	expect(recovery(at(["stalled"]), 20)).toBeNull();
	// What precedes `from` only sets the rest, so a disturbance right at it is still measured.
	expect(recovery(at([...rest, "stalled", 200, 30]), 20, 1500)).toBe(500);
	expect(recovery(at(["stalled", 30, ...rest]), 20, 500)).toBe(0);
	// Settling somewhere new before `from` is the tune-in: the rest at `from` is where it settled.
	expect(recovery(at([0, 0, 100, 100, 100, 100, 100, 100, "stalled", 300, 100]), 20, 1500)).toBe(500);
});

test("percentile is nearest rank", () => {
	expect(percentile([5, 1, 4, 2, 3], 50)).toBe(3);
	expect(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 95)).toBe(10);
	expect(percentile([], 50)).toBeNull();
});

describe("analyze", () => {
	test("clipping is graded inside the window only, and the true peak in dBTP", () => {
		const at = (i: number) => (i < 10 ? { clipped: 7, truePeak: 2 } : { clipped: i < 100 ? 7 : 9, truePeak: 0.5 });
		const samples = clean().map((s, i) => ({ ...s, ...at(i) }));
		expect(analyze(input(samples)).metrics).toMatchObject({ clipped_samples_total: 2, true_peak_dbtp_max: -6 });
	});

	test("a peak measured before the window is not the window's", () => {
		// First audio is sample 0, so the 5 s warmup ends at sample 20, whose peak covers the warmup's end.
		const samples = clean().map((s, i) => ({ ...s, truePeak: i <= 20 ? 1 : 0.5 }));
		expect(analyze(input(samples)).metrics.true_peak_dbtp_max).toBe(-6);
	});

	test("clipping never measured, or a silent output's peak, is null", () => {
		expect(analyze(input(clean())).metrics).toMatchObject({
			clipped_samples_total: null,
			true_peak_dbtp_max: null,
		});
		const silent = clean().map((s) => ({ ...s, clipped: 0, truePeak: 0 }));
		expect(analyze(input(silent)).metrics).toMatchObject({ clipped_samples_total: 0, true_peak_dbtp_max: null });
	});

	test("a clean run has nothing to report and nothing void", () => {
		const summary = analyze(input(clean()));
		expect(summary.voids).toEqual([]);
		expect(summary.metrics).toMatchObject({
			underruns_total: 0,
			stalled_share: 0,
			silence_share: 0,
			target_ms_p95: 120,
			converge_ms_last: 0,
		});
		// Every key in the schema is present, measured or null.
		expect(summary.metrics.render_load_max).toBeNull();
		expect(summary.drift.find((d) => d.clock === "render")).toEqual({ clock: "render", rate: 0, offset: 1000 });
	});

	test("a render clock that only starts with the audio is not void", () => {
		// A native device sits unpulled for the first two seconds of its stream, before first audio.
		const startup = Array.from({ length: 8 }, (_, i) => ({ at: i * 125, render: 0, stalled: true }));
		const summary = analyze(input([...startup, ...clean()]));
		expect(summary.voids).toEqual([]);
		expect(summary.drift.find((d) => d.clock === "render")).toEqual({ clock: "render", rate: 0, offset: 1000 });
	});

	test("a gap on the render clock is counted where it lands on the viewer's", () => {
		const samples = clean();
		// 20 s into the viewer clock is 19 s on the render clock.
		samples[100] = { ...samples[100], gaps: [{ at: 19_000, ms: 8, quanta: 3, short: 1 }] } as Sample;
		// Inside the warmup, so not graded.
		samples[10] = { ...samples[10], gaps: [{ at: 1_000, ms: 4, quanta: 2, short: 1 }] } as Sample;
		const summary = analyze(input(samples));
		expect(summary.metrics).toMatchObject({
			underruns_total: 3,
			short_quanta_total: 1,
			underrun_episodes_total: 1,
			underrun_ms_total: 8,
			underrun_ms_max: 8,
		});
	});

	test("the player's own underruns are its counter's rise across the window", () => {
		// Three counted by the end of the warmup, then three more inside the window.
		const samples = clean().map((s, i) => ({ ...s, playerUnderruns: i < 100 ? 3 : 6 }));
		expect(analyze(input(samples)).metrics).toMatchObject({ player_underruns_total: 3 });
		expect(analyze(input(clean())).metrics.player_underruns_total).toBeNull();
	});

	test("the player's own skips are its counter's rise across the window", () => {
		const samples = clean().map((s, i) => ({ ...s, playerSkips: i < 100 ? 1 : 3 }));
		expect(analyze(input(samples)).metrics).toMatchObject({ player_skips_total: 2 });
		expect(analyze(input(clean())).metrics.player_skips_total).toBeNull();
	});

	test("the A/V lag is how far the playhead trails the shared clock while playing", () => {
		// Three in four samples 20 ms ahead of the clock, the rest 10 ms; a stalled sample's playhead is
		// frozen, so it is left out however far the clock has run.
		const samples = clean().map((s, i) => {
			const timestamp = s.timestamp ?? 0;
			if (i === 50) return { ...s, stalled: true, clock: timestamp + 500 };
			return { ...s, clock: timestamp - 20 + (i % 4 === 3 ? 10 : 0) };
		});
		expect(analyze(input(samples)).metrics).toMatchObject({ av_lag_ms_p50: -20, av_lag_ms_p95: -10 });
		expect(analyze(input(clean())).metrics.av_lag_ms_p50).toBeNull();
	});

	test("a gap that is the ring stalling is not an underrun", () => {
		const samples = clean();
		samples[100] = {
			...samples[100],
			gaps: [{ at: 19_000, ms: 300, quanta: 110, short: 0 }],
			stalls: [
				{ at: 19_020, stalled: true },
				{ at: 19_300, stalled: false },
			],
		} as Sample;
		expect(analyze(input(samples)).metrics.underruns_total).toBe(0);
	});

	test("recovery is the longest audio spent off where it rested before a disturbance", () => {
		// At rest 20 ms ahead of the clock; samples 80 to 83 stall, and audio then trails until 91.
		const samples = clean().map((s, i) => {
			const timestamp = s.timestamp ?? 0;
			if (i >= 80 && i < 84) return { ...s, stalled: true, clock: timestamp + 500 };
			const lag = i >= 84 && i < 92 ? 300 - (i - 84) * 30 : -20;
			return { ...s, clock: timestamp + lag };
		});
		// 300 down to 90 ms trail by more than a frame past rest; 92 is back.
		expect(analyze(input(samples)).metrics).toMatchObject({ av_lag_ms_p50: -20, recover_ms_max: 12 * 250 });
		expect(analyze(input(clean())).metrics.recover_ms_max).toBeNull();
	});

	test("a shaper that failed or never carried the page voids the row", () => {
		const failed = analyze(input(clean(), { shaper: { ...shaper, status: 1 } }));
		expect(failed.voids.map((v) => v.assertion)).toEqual(["shaper"]);
		const idle = analyze(input(clean(), { shaper: { ...shaper, down: { ...counters, packets: 0 } } }));
		expect(idle.voids.map((v) => v.assertion)).toEqual(["shaper"]);
	});

	test("a render clock that is not running at wall rate voids the row", () => {
		const samples = clean().map((s) => ({ ...s, render: (s.at - 1000) * 0.5 }));
		expect(analyze(input(samples)).voids.map((v) => v.assertion)).toEqual(["clock"]);
	});

	test("no audio at all voids the window", () => {
		const samples = clean().map((s) => ({ ...s, timestamp: undefined, stalled: true }));
		expect(analyze(input(samples)).voids.map((v) => v.assertion)).toContain("window");
	});

	test("convergence is the last move, not the first plateau", () => {
		const samples = clean().map((s, i) => ({ ...s, delay: i < 40 ? 100 : i < 60 ? 300 : 100 }));
		// First audio at sample 0, the target back on its final value from sample 60.
		expect(analyze(input(samples)).metrics.converge_ms_last).toBe(60 * 250);
	});

	test("video late count rises across the window and unthrottled A/V rows void with no picture", () => {
		const samples = clean().map((s, i) => ({ ...s, videoLate: i < 100 ? 2 : 7 }));
		const summary = analyze(
			input(samples, {
				environment: {
					transport: "webtransport",
					video: [{ name: "v", height: 480, framerate: 30 }],
				},
			}),
		);
		expect(summary.metrics.video_late_total).toBe(5);
		expect(summary.voids.map((v) => v.assertion)).toContain("video");
	});

	test("an A/V row voids without every bitrate, and takes the ones its catalog leaves out", () => {
		const frames = [480, 240].flatMap((height, half) =>
			Array.from({ length: 600 }, (_, i) => {
				const at = 1000 + (half * 600 + i) * (1000 / 30);
				return { at, timestamp: at - 200, height };
			}),
		);
		const samples = clean().map((s, i) => (i === 159 ? { ...s, frames } : s));
		const environment = {
			transport: "webtransport",
			video: [
				{ name: "hi", height: 480, framerate: 30 },
				{ name: "lo", height: 240, framerate: 30 },
			],
		};
		const unrated = analyze(input(samples, { environment }));
		expect(unrated.voids).toEqual([{ assertion: "ladder", detail: "no bitrate is known for hi, lo, audio" }]);
		expect(unrated.metrics.video_switches_total).toBeNull();

		const encoded = {
			audio: 128_000,
			video: [
				{ width: 640, height: 480, bitrate: 1_200_000 },
				{ width: 320, height: 240, bitrate: 200_000 },
			],
		};
		// Only 1.3 Mbit/s is left as the picture steps down, which the top rung fits without its audio.
		const schedule = [
			{ at: 0, bps: 4_000_000 },
			{ at: 20_000, bps: 1_300_000 },
		];
		const known = analyze(input(samples, { environment, encoded, schedule }));
		expect(known.voids).toEqual([]);
		expect(known.metrics.video_switches_total).toBe(1);
		expect(known.metrics.video_downgrade_ms_max).toBeCloseTo(1000, 0);

		const silent = analyze(input(samples, { environment: { transport: "webtransport" }, encoded }));
		expect(silent.voids).toEqual([{ assertion: "ladder", detail: "the catalog advertised no video" }]);
	});
});
