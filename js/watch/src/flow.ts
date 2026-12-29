import type { Status } from "./broadcast.ts";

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
