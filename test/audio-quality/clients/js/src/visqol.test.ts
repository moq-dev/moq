import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { tone } from "./signal.test-util.ts";
import { peak, RATE, spans } from "./visqol.ts";

test("an unrelated louder beat loses to the playhead across the loop seam", () => {
	const beats = Float64Array.of(0, 0, 1, 0, 0, 0.9);
	expect(peak(beats, 2)).toBe(2);
	expect(peak(beats, 2, 12)).toBe(5);
});

test("stretch keeps a contiguous span, a skip excludes the uncertain interval on both recording clocks", () => {
	const samples = [
		{ at: 1000, render: 1000, playerSkips: 0, trimmed: 0 },
		{ at: 3000, render: 3000, playerSkips: 0, trimmed: 0, accelerated: 50 },
		{ at: 3250, render: 3250, playerSkips: 1, trimmed: 300, accelerated: 50 },
		{ at: 8000, render: 8000, outputLatency: 20, playerSkips: 1, trimmed: 300, accelerated: 100 },
	];
	for (const layout of [
		{ rate: 44100, channels: 2, frame: 44100 },
		{ rate: RATE, channels: 2 },
	]) {
		const offset = layout.frame ? -RATE : RATE;
		const uncertainty = layout.frame ? 0 : 270 * 48;
		expect(spans(samples, layout, 9 * RATE, RATE, 5 * RATE)).toEqual({
			ranges: [
				{ from: RATE, to: 3 * RATE + offset - uncertainty, reference: 0 },
				{
					from: 3.25 * RATE + offset + uncertainty,
					to: 6 * RATE,
					reference: Math.round(2.55 * RATE) + offset + uncertainty,
				},
			],
			trimmedMs: 300,
		});
	}
});

test("MOS floors are inclusive, lower-bound and advisory even under enforcement", () => {
	const run = mkdtempSync(join(tmpdir(), "grade-"));
	try {
		mkdirSync(join(run, "listen"));
		const rows = [3, 4, 5, null].map((mos, i) => ({
			tag: `row${i}`,
			mos,
			scoredMs: mos ? 1000 : 0,
			windowMs: 1500,
			trimmedMs: 500,
		}));
		writeFileSync(join(run, "listen", "visqol.json"), JSON.stringify(rows));
		const budgets = join(run, "budgets.json");
		writeFileSync(
			budgets,
			JSON.stringify({ rows: [], mosFloors: Object.fromEntries(rows.map((r) => [r.tag, 4])) }),
		);
		const result = Bun.spawnSync([
			process.execPath,
			join(import.meta.dir, "../grade.ts"),
			"--listen",
			"--enforce",
			"--run",
			run,
			"--budgets",
			budgets,
		]);
		expect(result.exitCode).toBe(0);
		const lines = result.stdout
			.toString()
			.split("\n")
			.filter((line) => /^\| row\d/.test(line));
		expect(lines.map((line) => line.split("|").at(-2)?.trim())).toEqual([
			"below 4",
			"met 4",
			"met 4",
			"unmeasured 4",
		]);
		expect(lines[0]).toContain("50.0%");
	} finally {
		rmSync(run, { recursive: true, force: true });
	}
});

test("a missing scorer leaves the listening page and zero coverage", () => {
	const run = mkdtempSync(join(tmpdir(), "listen-"));
	try {
		const tag = "chromium-speech-48000-near-zero";
		const recording = join(run, `${tag}.f32`);
		writeFileSync(recording, new Uint8Array(tone(10, 440).buffer));
		writeFileSync(join(run, `${tag}.pcm.json`), JSON.stringify({ rate: RATE, channels: 1, frame: 0 }));
		writeFileSync(join(run, `${tag}.ndjson`), JSON.stringify({ at: 0, render: 0, playerSkips: 0 }));
		const clip = Bun.spawnSync([
			"ffmpeg",
			"-v",
			"error",
			"-f",
			"f32le",
			"-ar",
			String(RATE),
			"-ac",
			"1",
			"-i",
			recording,
			"-t",
			"2",
			join(run, "speech.opus"),
		]);
		expect(clip.exitCode).toBe(0);
		const result = Bun.spawnSync([
			process.execPath,
			join(import.meta.dir, "../listen.ts"),
			"--run",
			run,
			"--clips",
			run,
			"--out",
			run,
			"--rows",
			tag,
			"--seconds",
			"2",
			"--visqol",
			join(run, "missing"),
		]);
		expect(result.exitCode).toBe(1);
		expect(readFileSync(join(run, "index.html"), "utf8")).toContain("near-zero");
		const [row] = JSON.parse(readFileSync(join(run, "visqol.json"), "utf8"));
		expect(row).toMatchObject({ tag, mos: null, scoredMs: 0 });
	} finally {
		rmSync(run, { recursive: true, force: true });
	}
});
