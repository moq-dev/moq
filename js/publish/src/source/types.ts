import type * as Audio from "../audio/index.ts";
import type * as Video from "../video/index.ts";

/** Audio and video captured by a publish source. */
export type Media = {
	video?: Video.Source;
	audio?: Audio.Source;
};

/** Why a source stopped producing media. */
export type End =
	// The capture ended on its own: the user stopped sharing, or the device or surface went away.
	| { reason: "stopped" }
	// The user dismissed the picker or refused permission.
	| { reason: "dismissed" }
	// The browser could not capture or decode.
	| { reason: "error"; error: Error };

/**
 * The phase of a publish source. A screen share holds `ended` until the next enable, so it says why
 * sharing stopped even after the app switches it off in response; the others return to `off`.
 */
export type State =
	// Disabled, or nothing selected.
	| { kind: "off" }
	// Waiting on the user or the browser: a permission prompt, a picker, a retry, or a file probe.
	| { kind: "prompting" }
	| { kind: "live"; media: Media }
	| ({ kind: "ended" } & End);

/** The state of a source that is off. */
export const OFF: State = { kind: "off" };

/** Classify a capture failure: a refused permission or dismissed picker is `dismissed`, anything else an `error`. */
export function ended(error: unknown): State {
	// The spec reports a refused permission or dismissed picker as NotAllowedError, and nothing else does.
	if (error instanceof DOMException && error.name === "NotAllowedError")
		return { kind: "ended", reason: "dismissed" };
	return { kind: "ended", reason: "error", error: error instanceof Error ? error : new Error(String(error)) };
}
