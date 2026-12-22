/**
 * Reduces the pictures a row put up, against the shaped rate, to its video metrics.
 *
 * Pure, like `analyze.ts`, so each derivation is unit tested against synthetic frames. Every number
 * is read off when pictures went up and which rung each was, never off the player's choice of
 * rendition: a switch the player made but never showed is not one a viewer saw.
 *
 * @module
 */
import type { Encoded, Frame, Ms, RateStep, Rung } from "./schema.ts";

/** What the video reduction reads. */
export type VideoInput = {
	/** Every picture the row put up, in order. */
	frames: Frame[];
	/** The ladder the catalog advertised, rated by {@link rated}. */
	ladder: Rung[];
	/** The shaped downlink rate over the run, in order, or empty for an unshaped one. */
	schedule: RateStep[];
	/** The audio rendition's bitrate, which shares every rate step with video, or undefined when unknown. */
	audioBitrate: number | undefined;
	/** The graded window, on the `viewer` clock. */
	from: Ms;
	to: Ms;
};

/** The video metrics, keyed as `METRICS` names them. Null is unmeasured. */
export type VideoMetrics = {
	video_freezes_total: number | null;
	video_freeze_ms_total: number | null;
	video_freeze_ms_max: number | null;
	video_cadence_ms: number[];
	video_bursts_total: number | null;
	video_skew_ms: number[];
	video_recover_ms_max: number | null;
	video_downgrade_ms_max: number | null;
	video_upgrade_ms_max: number | null;
	video_switches_total: number | null;
	video_reversals_max: number | null;
};

/** A frame interval when the ladder names no frame rate. */
const DEFAULT_FPS = 30;

/** A gap between pictures past this many frame intervals is a freeze. */
const FREEZE_INTERVALS = 2;

/** Consecutive pictures closer than this fraction of a frame interval are a burst dump. */
const BURST_INTERVAL_SHARE = 0.5;

/**
 * Video has recovered once it plays this long without a freeze: two of the publisher's one-second
 * groups, so a lone hiccup well after the rate came back is not read as the congestion lasting.
 */
const RECOVERED_MS = 2000;

/** The rung a picture's height names: the advertised height nearest it, since coding can pad it. */
export function rungOf(ladder: Rung[], height: number): Rung | undefined {
	let best: Rung | undefined;
	for (const rung of ladder) {
		if (rung.height === undefined) continue;
		if (!best || Math.abs(rung.height - height) < Math.abs((best.height ?? 0) - height)) best = rung;
	}
	return best;
}

/** H.264 codes whole macroblocks, so a height that is not a multiple of this is padded up to one. */
const MACROBLOCK = 16;

/**
 * The advertised ladder with each bitrate the catalog leaves out filled from what the harness encoded
 * at that height. A bitrate the catalog declares wins, and a rung nothing encoded stays without one.
 */
export function rated(ladder: Rung[], encoded: Encoded | undefined): Rung[] {
	return ladder.map((rung) => {
		const { height } = rung;
		if (rung.bitrate !== undefined || height === undefined) return rung;
		const source = encoded?.video.find((v) => height >= v.height && height - v.height < MACROBLOCK);
		return source ? { ...rung, bitrate: source.bitrate } : rung;
	});
}

/** A freeze: the picture stood still from `start` until the next went up at `end`, or the window ended. */
type Freeze = { start: Ms; end: Ms };

/**
 * The freezes whose end falls in the window, clipped to start no earlier than it: gaps between
 * consecutive pictures longer than {@link FREEZE_INTERVALS} frame intervals, and a last picture held
 * that long before the window ends.
 */
export function freezes(frames: Frame[], intervalMs: Ms, from: Ms, to: Ms): Freeze[] {
	const limit = FREEZE_INTERVALS * intervalMs;
	const out: Freeze[] = [];
	for (let i = 1; i < frames.length; i++) {
		const start = (frames[i - 1] as Frame).at;
		const end = (frames[i] as Frame).at;
		if (end >= from && end <= to && end - start > limit) out.push({ start: Math.max(start, from), end });
	}
	const last = frames.filter((f) => f.at <= to).at(-1);
	if (last && to - last.at > limit) out.push({ start: last.at, end: to });
	return out;
}

/**
 * Inter-frame paint cadence deviations (`|dt - intervalMs|`) and burst dumps (`dt < 0.5 * intervalMs`)
 * for consecutive pictures whose second paint falls inside `[from, to]`.
 */
export function cadence(frames: Frame[], intervalMs: Ms, from: Ms, to: Ms): { errors: Ms[]; bursts: number } {
	const burstLimit = BURST_INTERVAL_SHARE * intervalMs;
	const errors: Ms[] = [];
	let bursts = 0;
	for (let i = 1; i < frames.length; i++) {
		const start = (frames[i - 1] as Frame).at;
		const end = (frames[i] as Frame).at;
		if (end < from || end > to) continue;
		const dt = end - start;
		errors.push(Math.abs(dt - intervalMs));
		if (dt < burstLimit) bursts++;
	}
	return { errors, bursts };
}

/**
 * When video recovered after the rate came back at `from`: the start of its first stretch of
 * {@link RECOVERED_MS} without a freeze, or `to` when none began before the next change.
 */
export function recovered(frozen: Freeze[], from: Ms, to: Ms): Ms {
	let clear = from;
	for (const z of frozen) {
		if (z.end <= clear) continue;
		if (z.start >= to || z.start - clear >= RECOVERED_MS) break;
		clear = z.end;
	}
	return to - clear >= RECOVERED_MS ? clear : to;
}

/** Reduce a row's pictures. Every metric is null when the row put up no picture in its window. */
export function video(input: VideoInput): VideoMetrics {
	const { frames, ladder, schedule, audioBitrate, from, to } = input;
	const shown = frames.filter((f) => f.at >= from && f.at <= to);
	if (shown.length === 0) {
		return {
			video_freezes_total: null,
			video_freeze_ms_total: null,
			video_freeze_ms_max: null,
			video_cadence_ms: [],
			video_bursts_total: null,
			video_skew_ms: [],
			video_recover_ms_max: null,
			video_downgrade_ms_max: null,
			video_upgrade_ms_max: null,
			video_switches_total: null,
			video_reversals_max: null,
		};
	}

	const fps = Math.max(0, ...ladder.map((r) => r.framerate ?? 0)) || DEFAULT_FPS;
	const intervalMs = 1000 / fps;
	const frozen = freezes(frames, intervalMs, from, to);
	const pacing = cadence(frames, intervalMs, from, to);

	const skew = shown.flatMap((f) => (f.audio === undefined ? [] : [f.audio - f.timestamp]));

	// Rungs are told apart and ordered by bitrate, so a ladder missing any measures no switch.
	const ranked = ladder.length > 0 && ladder.every((r) => r.bitrate !== undefined);
	// Each picture's rung, by bitrate; a picture no rung names is left out of the switches.
	const bitrateOf = (f: Frame) => rungOf(ladder, f.height)?.bitrate;
	const top = Math.max(0, ...ladder.map((r) => r.bitrate ?? 0));
	const switches = (pictures: Frame[]) => {
		let count = 0;
		let previous: number | undefined;
		for (const f of pictures) {
			const bitrate = bitrateOf(f);
			if (bitrate === undefined) continue;
			if (previous !== undefined && bitrate !== previous) count++;
			previous = bitrate;
		}
		return count;
	};
	// Oscillation: how often the rung turned back the way it came, so a clean walk across several
	// rungs counts none however many stairs it takes.
	const reversals = (pictures: Frame[], playing?: number) => {
		let count = 0;
		let previous = playing;
		let direction = 0;
		for (const f of pictures) {
			const bitrate = bitrateOf(f);
			if (bitrate === undefined) continue;
			if (previous !== undefined && bitrate !== previous) {
				const next = Math.sign(bitrate - previous);
				if (direction !== 0 && next !== direction) count++;
				direction = next;
			}
			previous = bitrate;
		}
		return count;
	};

	// Each step inside the window, until the next or the window's end. A step before the window has no
	// pictures graded against it.
	let recover: number | null = null;
	let downgrade: number | null = null;
	let upgrade: number | null = null;
	let reversed: number | null = null;
	for (let i = 1; i < schedule.length; i++) {
		const step = schedule[i] as RateStep;
		if (step.at < from || step.at >= to) continue;
		const prior = (schedule[i - 1] as RateStep).bps;
		const end = Math.min(to, schedule[i + 1]?.at ?? to);
		const during = frames.filter((f) => f.at >= step.at && f.at < end);
		const playing = frames.filter((f) => f.at < step.at).at(-1);
		const before = playing === undefined ? undefined : bitrateOf(playing);
		// Counted from the rung playing as the rate changed, so turning back on it is one.
		if (ranked) reversed = Math.max(reversed ?? 0, reversals(during, before));

		if (step.bps > prior) {
			recover = Math.max(recover ?? 0, recovered(frozen, step.at, end) - step.at);
		}
		// What fits the link is unknown without every rate.
		if (!ranked || audioBitrate === undefined) continue;

		if (step.bps > prior) {
			// Room for the top rung again: how long until it showed. One that never did lasts to the
			// next change.
			if (top + audioBitrate <= step.bps) {
				const reached = before === top ? step : during.find((f) => bitrateOf(f) === top);
				upgrade = Math.max(upgrade ?? 0, (reached?.at ?? end) - step.at);
			}
		} else if (step.bps < prior && before !== undefined && before + audioBitrate > step.bps) {
			// No room for the rung playing: how long until a rung that fits showed. A lower rung that still
			// overflows the link keeps the queue dropping, so it does not end the downgrade.
			const fits = during.find((f) => {
				const bitrate = bitrateOf(f);
				return bitrate !== undefined && bitrate + audioBitrate <= step.bps;
			});
			downgrade = Math.max(downgrade ?? 0, (fits?.at ?? end) - step.at);
		}
	}

	return {
		video_freezes_total: frozen.length,
		video_freeze_ms_total: frozen.reduce((a, z) => a + (z.end - z.start), 0),
		video_freeze_ms_max: Math.max(0, ...frozen.map((z) => z.end - z.start)),
		video_cadence_ms: pacing.errors,
		video_bursts_total: pacing.bursts,
		video_skew_ms: skew,
		video_recover_ms_max: recover,
		video_downgrade_ms_max: downgrade,
		video_upgrade_ms_max: upgrade,
		video_switches_total: ranked ? switches(shown) : null,
		video_reversals_max: reversed,
	};
}
