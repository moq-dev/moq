import { Duration, type Instant, now } from "@moq/clock";
import type { Status } from "./broadcast.ts";

/** The inter-picture gap at which playback counts as stalled. @internal */
export const BUFFERING = Duration.millis(500);

// A replacement codec earns another restart after five seconds of continuous progress.
const HEALTHY = Duration.secs(5);

/** Track both playout and media time so neither a stall nor a decode burst counts as recovery. @internal */
export class PlaybackHealth {
	#start?: { at: Instant; media: number };
	#last?: { at: Instant; media: number };

	readonly #declared?: number;
	#observed?: number;

	constructor(framerate?: number | "auto") {
		// Audio is continuous. A video's catalog rate is a maximum, so its
		// interval is a lower bound even when the publisher throttles capture.
		if (framerate !== undefined)
			this.#declared = framerate === "auto" || framerate <= 0 ? 0 : 1_000_000 / framerate;
	}

	advance(micros: number): boolean {
		const sample = { at: now(), media: micros };
		const last = this.#last;
		this.#last = sample;
		if (!this.#start || !last) {
			this.#start = sample;
			return false;
		}
		// Allow two frame intervals for slow video. When slower than advertised,
		// require similar consecutive steps so a stall followed by a burst cannot
		// count as steady progress. A full recovery window is always a stall.
		const step = micros - last.media;
		const interval = this.#declared === undefined ? 0 : Math.max(this.#declared, this.#observed ?? step);
		const gap = Math.min(HEALTHY.asMicros(), Math.max(BUFFERING.asMicros(), 2 * interval));
		this.#observed = step;
		if (
			sample.at.since(last.at).asMicros() >= gap ||
			step <= 0 ||
			step >= gap ||
			interval >= Math.max(BUFFERING.asMicros(), 2 * step, 2 * (this.#declared ?? 0))
		) {
			this.#start = sample;
			return false;
		}
		return sample.at.since(this.#start.at).ge(HEALTHY) && micros - this.#start.media >= HEALTHY.asMicros();
	}
}

/**
 * Why media due to play is missing: it never arrived, it aged out or was evicted before it was read, or
 * it arrived and waits on the decoder. @internal
 */
export type Cause = "network" | "evicted" | "decoder";

/** What remains after discovery, catalog completion and playout settle. @internal */
export function status(
	progress: Exclude<Status, "connecting" | "offline"> | "absent",
	connecting: boolean,
	finished: boolean,
	tail: boolean,
): Status {
	if (progress === "absent") return connecting ? "connecting" : "offline";
	if (progress === "live" && finished && !tail) return "offline";
	return progress;
}

/** A paused poster still needs its first picture. @internal */
export function videoEnabled(enabled: boolean, visible: boolean, paused: boolean, painted: boolean): boolean {
	return enabled && visible && (!paused || !painted);
}

/** A track holds the broadcast open only until its active decoder drains. @internal */
export function hasTail(video: boolean, audio: boolean): boolean {
	return video || audio;
}

/** Decide whether to wait for a first picture or arm the inter-frame stall timer. @internal */
export function videoBuffering(enabled: boolean, ended: boolean, painted: boolean) {
	if (!enabled || ended) return "idle";
	return painted ? "watching" : "waiting";
}

/** Declared silence is intentional, even when the ring runs dry. @internal */
export function audioStalled(dry: boolean, silent: () => boolean) {
	return dry && !silent();
}
