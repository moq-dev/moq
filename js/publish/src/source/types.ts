import { Derived, type Getter, Signal } from "@moq/signals";
import type * as Audio from "../audio/index.ts";
import { asError } from "../error.ts";
import type * as Video from "../video/index.ts";

/** Audio and video captured by a publish source. */
export type Media = {
	/** The captured video, if the source has any. */
	video?: Video.Source;
	/** The captured audio, if the source has any. */
	audio?: Audio.Source;
};

/** Why a source stopped producing media. */
export type End =
	| {
			/**
			 * A screen share ended on its own: the user stopped sharing, or the surface went away. A
			 * camera or microphone that goes away and can't be reopened reports the reopen's `error`
			 * instead.
			 */
			reason: "stopped";
	  }
	| {
			/** The user dismissed the picker or refused permission. */
			reason: "dismissed";
	  }
	| {
			/** The browser could not capture or decode. */
			reason: "error";
			/** What the browser reported. */
			error: Error;
	  };

/**
 * The phase of a publish source. A screen share holds `ended` until the next enable, so it says why
 * sharing stopped even after the app switches it off in response; the others return to `off`.
 */
export type State =
	| {
			/** Disabled, or nothing selected. */
			kind: "off";
	  }
	| {
			/** Waiting on the user or the browser: a permission prompt, a picker, a retry, or a file probe. */
			kind: "prompting";
	  }
	| {
			/** Capturing. */
			kind: "live";
			/** The media being captured. */
			media: Media;
	  }
	| ({
			/** Stopped, with why in the rest of the state. */
			kind: "ended";
	  } & End);

/** The state of a source that is off. */
export const OFF: State = { kind: "off" };

/** Classify a capture failure: a refused permission or dismissed picker is `dismissed`, anything else an `error`. */
export function ended(error: unknown): State {
	// The spec reports a refused permission or dismissed picker as NotAllowedError, and nothing else does.
	if (error instanceof DOMException && error.name === "NotAllowedError")
		return { kind: "ended", reason: "dismissed" };
	return { kind: "ended", reason: "error", error: asError(error) };
}

/**
 * A source's state and the media it holds while live, kept in step so `source` notifies only when
 * the media changes, not on every phase change.
 */
export class Phase {
	readonly state = new Signal<State>(OFF);
	readonly source = new Signal<Media | undefined>(undefined);

	/** A failure that left the rest of the media live, until the next phase. */
	readonly partial = new Signal<Error | undefined>(undefined);

	/** Why the source failed, or undefined while it hasn't. A dismissal is the user's choice, not a failure. */
	readonly error: Getter<Error | undefined> = new Derived([this.state, this.partial], (state, partial) =>
		state.kind === "ended" && state.reason === "error" ? state.error : partial,
	);

	set(state: State): void {
		this.partial.set(undefined);
		this.source.set(state.kind === "live" ? state.media : undefined);
		this.state.set(state);
	}

	update(fn: (state: State) => State): void {
		this.set(fn(this.state.peek()));
	}
}
