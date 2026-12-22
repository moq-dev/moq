import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type PcmLayout, SAMPLE_INTERVAL_MS, type Sample } from "./schema.ts";

/** ViSQOL audio mode uses this rate even for speech. */
export const RATE = 48_000;
const frames = (ms: number) => Math.round((ms * RATE) / 1000);

/** After WSOLA, a repeated beat can match better a phrase away. Search only placements
 * overlapping the expected probe once the playhead has anchored the loop. */
export function peak(correlation: Float64Array, probe: number, reference?: number) {
	const length = correlation.length;
	const center = reference === undefined ? 0 : ((reference % length) + length) % length;
	let best = center;
	for (let i = reference === undefined ? 1 : 1 - probe; i < (reference === undefined ? length : probe); i++) {
		const k = (center + i + length) % length;
		if (correlation[k] > correlation[best]) best = k;
	}
	return best;
}

/** Exclude the entire observation interval containing each jump. Never splice across it. */
export function spans(samples: Sample[], layout: PcmLayout, length: number, start: number, count: number) {
	const end = start + count;
	const ranges: { from: number; to: number; reference: number }[] = [];
	const observed = samples.filter(
		(s): s is Sample & { render: number; playerSkips: number } =>
			s.render !== undefined && s.playerSkips !== undefined,
	);
	const last = observed.at(-1);
	if (!last) return { ranges, trimmedMs: 0 };
	// The tap records its first render frame. The Pulse monitor starts before the device
	// opens and stops with it, so estimate its origin from the final device pull.
	const origin =
		layout.frame === undefined ? length - frames(last.render) : -Math.round((layout.frame * RATE) / layout.rate);
	// The final pull can precede monitor shutdown by one metrics interval plus device buffering.
	const uncertainty = layout.frame === undefined ? frames(SAMPLE_INTERVAL_MS + (last.outputLatency ?? 0)) : 0;
	// Anchor the source timeline to the already aligned export. Project the last
	// observation before the cut to the cut on the render clock.
	const anchor = observed.findLast((s) => origin + frames(s.render) <= start);
	let reference = 0;
	let from = start;
	let trimmedMs = 0;
	for (let i = 1; i < observed.length; i++) {
		const prev = observed[i - 1];
		const next = observed[i];
		const delta = (next.trimmed ?? 0) - (prev.trimmed ?? 0);
		if (next.playerSkips === prev.playerSkips && delta === 0) continue;
		const before = origin + frames(prev.render) - uncertainty;
		const after = origin + frames(next.render) + uncertainty;
		if (after <= start || before >= end) continue;
		if (before > from) ranges.push({ from, to: before, reference });
		from = Math.max(from, after);
		trimmedMs += Math.max(0, delta);
		reference =
			next.timestamp !== undefined && anchor?.timestamp !== undefined
				? frames(next.timestamp - anchor.timestamp) + origin + frames(anchor.render) - start + uncertainty
				: from - start + frames(trimmedMs);
	}
	if (from < end) ranges.push({ from, to: end, reference });
	return { ranges, trimmedMs };
}

/** One listening export. Coverage includes unscored intervals and media removed by skips. */
export type Perceptual = {
	tag: string;
	mos: number | null;
	scoredMs: number;
	windowMs: number;
	trimmedMs: number;
	segments: { startMs: number; durationMs: number; offsetMs: number; match: number; mos: number }[];
};

/** Run the reference binary with fresh output, since it appends JSON and can exit zero on failure. */
export function score(root: string, write: (reference: string, degraded: string) => void): number {
	const dir = mkdtempSync(join(tmpdir(), "visqol-"));
	try {
		const reference = join(dir, "reference.wav");
		const degraded = join(dir, "degraded.wav");
		const debug = join(dir, "result.json");
		write(reference, degraded);
		const result = Bun.spawnSync(
			[
				join(root, "bin/visqol"),
				"--use_lattice_model=false",
				"--similarity_to_quality_model",
				join(root, "share/visqol/libsvm_nu_svr_model.txt"),
				"--reference_file",
				reference,
				"--degraded_file",
				degraded,
				"--output_debug",
				debug,
			],
			{ stderr: "inherit", env: { ...process.env, OPENBLAS_NUM_THREADS: "1" } },
		);
		if (!result.success) throw new Error("ViSQOL failed");
		const { moslqo } = JSON.parse(readFileSync(debug, "utf8"));
		if (!Number.isFinite(moslqo)) throw new Error("ViSQOL returned no MOS-LQO");
		return moslqo;
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}
