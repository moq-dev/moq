import type * as Moq from "@moq/net";
import { type Effect, type Getter, Signal } from "@moq/signals";
import type { Status } from "./broadcast.ts";
import type { Cause } from "./flow.ts";
import type { Delay, Mode } from "./sync.ts";
import type { Hidden } from "./video/renderer.ts";

/** Media that cannot play while the player's other media does, such as audio beside playing video. */
export type PlayerSecondaryError = {
	/** The media that cannot play. */
	source: "video" | "audio";
	/** `"unsupported"`: the browser decodes none of its codecs. `"failed"`: it stopped on an error. */
	kind: "unsupported" | "failed";
	/** The codecs the catalog offers, when unsupported. */
	codecs?: string[];
	/** What went wrong, for a log rather than a viewer. */
	message: string;
};

/**
 * What a player is doing, one `kind` at a time, as plain data that survives `JSON.stringify` and
 * `postMessage`. Every kind says whether playback is paused, `"paused"` by its name and `"buffering"` and
 * `"playing"` by excluding it.
 *
 * When several apply, what explains the most wins: `"idle"`, then a connection, a broadcast, and a catalog
 * that cannot be used, then `"connecting"` and `"offline"`, and only then media or a canvas that cannot
 * play, since those errors can outlive the broadcast. Video speaks for a broadcast that has any, and
 * audio that cannot play beside it is a `secondaryError`.
 */
export type PlayerState =
	/** Nothing to do: the player or its connection is disabled or closed, or the connection has no URL. */
	| {
			/** Nothing to do. */
			kind: "idle";
			/** What stops it. */
			reason: "disabled" | "no-url";
			/** Whether playback is paused. */
			paused: boolean;
	  }
	/** No session can say yet whether the broadcast is there. */
	| {
			/** No session has answered. */
			kind: "connecting";
			/** Whether playback is paused. */
			paused: boolean;
			/** Set while redialing: why the last attempt or session ended. */
			retry?: {
				/** What went wrong, for a log rather than a viewer. */
				message: string;
			};
	  }
	/** The broadcast is not there, or it finished and all of it has played. */
	| {
			/** The broadcast is not there. */
			kind: "offline";
			/** Whether playback is paused. */
			paused: boolean;
	  }
	/** The broadcast is there, and its catalog is not yet. */
	| {
			/** Waiting on the catalog. */
			kind: "loading";
			/** Whether playback is paused. */
			paused: boolean;
	  }
	/** The broadcast is ready and playback is paused. */
	| {
			/** Playback is paused. */
			kind: "paused";
			/** Whether it plays at the live edge, rather than from history in DVR mode. */
			live: boolean;
			/** The other media, if it cannot play. */
			secondaryError?: PlayerSecondaryError;
	  }
	/** Playback is waiting on media. */
	| {
			/** Waiting on media. */
			kind: "buffering";
			/** Whether it plays at the live edge, rather than from history in DVR mode. */
			live: boolean;
			/**
			 * Why the media due next is missing: it has not arrived (`"network"`), it aged out or a cache
			 * evicted it (`"evicted"`), or it waits on a decoder that cannot keep up (`"decoder"`). Absent
			 * while the player itself is still starting.
			 */
			cause?: "network" | "evicted" | "decoder";
			/** Whether the browser holds audio back until a user gesture. */
			audioBlocked: boolean;
			/** Why video is not downloading, while its tab is hidden or its canvas is off-screen. */
			videoHidden?: "tab" | "offscreen";
			/** The other media, if it cannot play. */
			secondaryError?: PlayerSecondaryError;
	  }
	/** Media is playing, though perhaps silently or unseen: see `audioBlocked` and `videoHidden`. */
	| {
			/** Media is playing. */
			kind: "playing";
			/** Whether it plays at the live edge, rather than from history in DVR mode. */
			live: boolean;
			/** Whether the browser holds audio back until a user gesture. */
			audioBlocked: boolean;
			/** Why video is not downloading, while its tab is hidden or its canvas is off-screen. */
			videoHidden?: "tab" | "offscreen";
			/** The other media, if it cannot play. */
			secondaryError?: PlayerSecondaryError;
	  }
	/** This player or browser cannot play the broadcast. */
	| {
			/** The broadcast cannot play here. */
			kind: "unsupported";
			/** Whether playback is paused. */
			paused: boolean;
			/** What is unsupported: a catalog needing a newer player, or every codec of the media. */
			reason: "catalog" | "video" | "audio";
			/** The codecs the catalog offers, for `"video"` and `"audio"`. */
			codecs?: string[];
			/** What went wrong, for a log rather than a viewer. */
			message: string;
	  }
	/** Something failed, and the player stopped trying. */
	| {
			/** Something failed. */
			kind: "failed";
			/** Whether playback is paused. */
			paused: boolean;
			/**
			 * What failed: a connection that gave up, a refused broadcast, an unreadable catalog, a decoder,
			 * or the canvas `renderer`.
			 */
			source: "connection" | "broadcast" | "catalog" | "video" | "audio" | "renderer";
			/** What went wrong, for a log rather than a viewer. */
			message: string;
	  };

/** Media, or the canvas, that cannot play. */
type Fault = { kind: "unsupported" | "failed"; codecs?: string[]; message: string };

/** What the state is made from. */
type Input = {
	enabled: boolean;
	paused: boolean;
	live: boolean;
	/** Absent when the player reads an origin or a broadcast instead. */
	connection?: {
		url?: URL;
		status: Moq.Connection.Status;
		error?: Error;
		failure?: Error;
		/** Whether it was disabled or closed, so nothing is dialing. */
		stopped: boolean;
	};
	broadcast: {
		status: Status;
		/** Whether there is a broadcast to read, which a manual catalog does not wait for. */
		active: boolean;
		error?: Error;
		/** Whether `error` is the catalog's. */
		catalog?: boolean;
	};
	/** The media speaking for the broadcast, or the canvas showing it, if it cannot play. */
	primary?: Fault & { source: "video" | "audio" | "renderer" };
	secondary?: PlayerSecondaryError;
	/** Set while media being played is missing. */
	stalled?: { cause?: Cause };
	audioBlocked: boolean;
	videoHidden?: Hidden;
};

const message = (error: Error) => error.message || error.name;

/** Settle on the one state that explains the most. @internal */
export function playerState(input: Input): PlayerState {
	const { enabled, paused, live, connection, broadcast, primary, secondary } = input;
	if (!enabled) return { kind: "idle", reason: "disabled", paused };
	if (connection && !connection.url) return { kind: "idle", reason: "no-url", paused };
	// A connection that gave up explains more than an older refusal of the broadcast.
	if (connection?.error) {
		return { kind: "failed", source: "connection", message: message(connection.error), paused };
	}
	if (broadcast.status === "unsupported") {
		return { kind: "unsupported", reason: "catalog", message: "the catalog needs a newer player", paused };
	}
	if (broadcast.error) {
		const source = broadcast.catalog ? "catalog" : "broadcast";
		return { kind: "failed", source, message: message(broadcast.error), paused };
	}
	// A manual catalog is accepted before any session is there to read its media from.
	const dialing = connection && connection.status !== "connected" && !broadcast.active;
	if (broadcast.status === "connecting" || (dialing && broadcast.status !== "offline")) {
		if (connection?.stopped) return { kind: "idle", reason: "disabled", paused };
		const retry = connection?.failure && { message: message(connection.failure) };
		return { kind: "connecting", paused, ...(retry && { retry }) };
	}
	if (broadcast.status === "offline") return { kind: "offline", paused };
	if (primary) {
		const { kind, source, codecs, message } = primary;
		if (kind === "failed" || source === "renderer") return { kind: "failed", source, message, paused };
		return { kind, reason: source, message, paused, ...(codecs && { codecs }) };
	}
	if (broadcast.status === "loading") return { kind: "loading", paused };

	const secondaryError = secondary && { secondaryError: secondary };
	if (paused) return { kind: "paused", live, ...secondaryError };
	const playing = {
		live,
		audioBlocked: input.audioBlocked,
		...(input.videoHidden && { videoHidden: input.videoHidden }),
		...secondaryError,
	};
	if (!input.stalled) return { kind: "playing", ...playing };
	const { cause } = input.stalled;
	return { kind: "buffering", ...playing, ...(cause && { cause }) };
}

/** The parts of a player its state is made from. */
type Viewer = {
	connection: Getter<
		| (Pick<Moq.Connection, "url" | "status" | "error" | "failure"> & {
				enabled: Getter<boolean>;
				closed: Getter<Error | null | undefined>;
		  })
		| undefined
	>;
	/** The broadcast being played, which can move to an archive. */
	broadcast: Getter<{
		catalogError: Getter<Error | undefined>;
		out: {
			status: Getter<Status>;
			active: Getter<object | undefined>;
			error: Getter<Error | undefined>;
		};
	}>;
	video: Media;
	audio: Media & { in: { enabled: Getter<boolean> }; out: { blocked: Getter<boolean> } };
	renderer: { hidden: Getter<Hidden | undefined>; out: { error: Getter<Error | undefined> } };
	controls: {
		enabled: Getter<boolean>;
		paused: Getter<boolean>;
		mode: Getter<Mode>;
		delay: Getter<Delay>;
	};
};

type Media = {
	source: {
		out: {
			catalog: Getter<{ renditions: Record<string, { codec: string }> } | undefined>;
			config: Getter<object | undefined>;
			error: Getter<Error | undefined>;
		};
	};
	out: { error: Getter<Error | undefined>; stalled: Getter<boolean> };
	cause: Getter<Cause | undefined>;
};

// Why `media` cannot play. A rendition the publisher withdrew or muted leaves its decoder's error behind,
// which is no failure.
function fault(effect: Effect, { source, out }: Media): Fault | undefined {
	const unsupported = effect.get(source.out.error);
	if (unsupported) {
		const renditions = Object.values(effect.get(source.out.catalog)?.renditions ?? {});
		return {
			kind: "unsupported",
			codecs: [...new Set(renditions.map(({ codec }) => codec))],
			message: message(unsupported),
		};
	}
	const failed = effect.get(source.out.config) && effect.get(out.error);
	return failed && { kind: "failed", message: message(failed) };
}

/** Follow what `player` is doing until `parent` closes, which leaves it idle. @internal */
export function observeState(parent: Effect, player: Viewer): Getter<PlayerState> {
	const { video, audio, renderer, controls } = player;
	const idle = (): PlayerState => ({ kind: "idle", reason: "disabled", paused: controls.paused.peek() });
	const state = new Signal<PlayerState>(
		controls.enabled.peek() ? { kind: "connecting", paused: controls.paused.peek() } : idle(),
	);
	parent.cleanup(() => state.set(idle()));
	parent.run((effect) => {
		const connection = effect.get(player.connection);
		const broadcast = effect.get(player.broadcast);

		// Video speaks for the broadcast unless the reachability filter left no video renditions.
		const visual = Object.keys(effect.get(video.source.out.catalog)?.renditions ?? {}).length > 0;
		const audible = fault(effect, audio);
		const picture = visual ? fault(effect, video) : undefined;
		const canvas = visual && effect.get(video.source.out.config) ? effect.get(renderer.out.error) : undefined;
		const primary = visual
			? picture
				? ({ source: "video", ...picture } as const)
				: canvas && ({ source: "renderer", kind: "failed", message: message(canvas) } as const)
			: audible && ({ source: "audio", ...audible } as const);

		const audioBlocked = effect.get(audio.out.blocked);
		const videoStalled = !!effect.get(video.source.out.config) && effect.get(video.out.stalled);
		// The ring starts stalled and drains when disabled. Only downloaded audio can buffer, so not audio
		// that failed, and audio the browser blocks waits on the viewer, not on data.
		const audioStalled =
			effect.get(audio.in.enabled) &&
			!!effect.get(audio.source.out.config) &&
			!effect.get(audio.out.error) &&
			effect.get(controls.delay) !== "instant" &&
			!audioBlocked &&
			effect.get(audio.out.stalled);
		const stalled = videoStalled ? video : audioStalled ? audio : undefined;

		state.set(
			playerState({
				enabled: effect.get(controls.enabled),
				paused: effect.get(controls.paused),
				live: effect.get(controls.mode) === "live",
				connection: connection && {
					url: effect.get(connection.url),
					status: effect.get(connection.status),
					error: effect.get(connection.error),
					failure: effect.get(connection.failure),
					stopped: !effect.get(connection.enabled) || effect.get(connection.closed) !== undefined,
				},
				broadcast: {
					status: effect.get(broadcast.out.status),
					active: effect.get(broadcast.out.active) !== undefined,
					error: effect.get(broadcast.out.error),
					catalog: effect.get(broadcast.catalogError) !== undefined,
				},
				primary,
				secondary: visual && audible ? { source: "audio", ...audible } : undefined,
				stalled: stalled && { cause: effect.get(stalled.cause) },
				audioBlocked,
				videoHidden: visual ? effect.get(renderer.hidden) : undefined,
			}),
		);
	});
	return state;
}
