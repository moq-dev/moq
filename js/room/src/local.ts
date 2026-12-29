/**
 * The local participant: camera+mic and screenshare publishers.
 *
 * @module
 */

import { Stats } from "@moq/hang";
import type * as Moq from "@moq/net";
import * as Publish from "@moq/publish";
import { Derived, Effect, type Getter, type Readonlys, Signal, type SignalInit, type SignalInputs } from "@moq/signals";
import { TRACK as CHAT } from "./chat.ts";
import { publishScreen } from "./flow.ts";
import { type Preview, serve, TRACK, type UserProps, userFields } from "./metadata.ts";
import { broadcastPath, KIND } from "./path.ts";

/** The local participant's writable settings: set one any time, or pass a Signal to share it. */
export type LocalControls = {
	/** Whether to announce the camera broadcast, joining the room. Defaults to false. */
	enabled: Signal<boolean>;
	/** Participant identity; broadcast names are `{identity}/camera.hang` and `{identity}/screen.hang`. */
	identity: Signal<Moq.Path.Valid>;
	/** Whether both broadcasts publish a stats track; see {@link Publish.BroadcastControls.stats}. Defaults to false. */
	stats: Signal<boolean>;
	/**
	 * Where viewers may publish feedback, relative to each broadcast; see
	 * {@link Publish.BroadcastControls.echoPath}. Both broadcasts share it: `viewers` solicits feedback
	 * for camera and screen alike under `{identity}/viewers`, so a viewer watching both needs a
	 * distinct echo name per player, while the empty reference `""` solicits it under each
	 * broadcast's own path. Viewers need publish grants there. Undefined (the default) solicits none.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
	 */
	echoPath: Signal<Moq.Path.Relative | undefined>;
};

/**
 * Constructor options: where to publish, the settings, and seeds for each device. Publish over a
 * `connection`, which supplies its origin, bandwidth and measurements, or into an `origin` of your own.
 */
export type LocalProps = Publish.Destination &
	SignalInputs<LocalControls> & {
		/** Participant identity; broadcast names are `{identity}/camera.hang` and `{identity}/screen.hang`. */
		identity: SignalInit<Moq.Path.Valid>;
		/** Seed {@link Local.camera}. */
		camera?: Local.CameraProps;
		/** Seed {@link Local.microphone}. */
		microphone?: Local.MicrophoneProps;
		/** Seed {@link Local.screen}. */
		screen?: Local.ScreenProps;
		/** Seed the published user.json fields. */
		user?: UserProps;
	};

/** Signals the local participant derives. */
export type LocalOutput = {
	/** Latest preview.json value this participant is publishing. */
	preview: Getter<Preview>;
};

/**
 * Local camera and screen broadcasts for one participant.
 *
 * Enable {@link enabled} to join (announce `{identity}/camera.hang`). Camera and
 * microphone capture are separate switches; the screenshare broadcast is
 * announced only while joined and a share is live, so nothing is published
 * before joining or after leaving.
 *
 * @example
 * ```ts
 * import { Local } from "@moq/room";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection;
 * const local = new Local({ connection, identity: Path.from("alice") });
 * local.camera.enabled.set(true); // Every device starts off.
 * local.enabled.set(true); // Defaults to false. Join before announcing camera media.
 * // Call local.close() to leave and release devices.
 * ```
 */
export class Local implements Readonly<LocalControls> {
	/** Whether to announce the camera broadcast, joining the room. */
	readonly enabled: Signal<boolean>;
	/** Participant identity, which names both broadcasts. */
	readonly identity: Signal<Moq.Path.Valid>;
	/** Whether both broadcasts publish a stats track. */
	readonly stats: Signal<boolean>;
	/**
	 * Where viewers may publish feedback, relative to each broadcast. See {@link LocalControls.echoPath}.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
	 */
	readonly echoPath: Signal<Moq.Path.Relative | undefined>;

	/** The camera: its switch, device, capture, and the broadcast it publishes. */
	readonly camera: Local.Camera;
	/** The microphone: its switch, device, and encoding. It publishes on the camera's broadcast. */
	readonly microphone: Local.Microphone;
	/** The screen share: its switch, picker, capture, and the broadcast it publishes. */
	readonly screen: Local.Screen;

	/** True while the local participant is composing a chat message. */
	readonly typing: Signal<boolean>;
	/** True while a chat message is live. */
	readonly chatting: Signal<boolean>;

	/** Published user.json fields. */
	readonly user: ReturnType<typeof userFields>;

	readonly #out = {
		preview: new Signal<Preview>({}),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<LocalOutput> = this.#out;

	#cameraVideo = new Signal<Publish.Video.Source | undefined>(undefined);
	#cameraAudio = new Signal<Publish.Audio.Source | undefined>(undefined);
	#screenVideo = new Signal<Publish.Video.Source | undefined>(undefined);
	#screenAudioSource = new Signal<Publish.Audio.Source | undefined>(undefined);
	#screenLive = new Signal(false);

	// The screen broadcast and its encoders run only while joined and sharing.
	#screenPublished = new Signal(false);

	// Created only once every setting is accepted, so a refused one leaves nothing to close.
	#signals: Effect;

	constructor(props: LocalProps) {
		const {
			enabled,
			identity,
			stats,
			echoPath,
			camera = {},
			microphone = {},
			screen = {},
			user,
			...destination
		} = props;
		this.enabled = Signal.from(enabled ?? false);
		this.identity = Signal.from(identity);
		this.stats = Signal.from(stats ?? false);
		this.echoPath = Signal.from(echoPath);
		const cameraEnabled = Signal.from(camera.enabled ?? false);
		const microphoneEnabled = Signal.from(microphone.enabled ?? false);
		const screenEnabled = Signal.from(screen.enabled ?? false);
		const cameraRenditions = ladder("camera", camera.renditions ?? CAMERA);
		const screenRenditions = ladder("screen", screen.renditions ?? SCREEN);
		this.typing = new Signal(false);
		this.chatting = new Signal(false);
		this.user = userFields(user);
		this.#signals = new Effect();

		try {
			const own = <T extends { close(): void }>(part: T): T => {
				this.#signals.cleanup(() => part.close());
				return part;
			};

			const webcam = own(
				new Publish.Source.Camera({
					enabled: cameraEnabled,
					constraints: camera.constraints ?? {
						width: { ideal: 1280 },
						height: { ideal: 720 },
						frameRate: { ideal: 30 },
						facingMode: { ideal: "user" },
					},
				}),
			);
			const mic = own(
				new Publish.Source.Microphone({
					enabled: microphoneEnabled,
					constraints: microphone.constraints ?? {
						channelCount: { ideal: 1, max: 2 },
						autoGainControl: { ideal: true },
						noiseSuppression: { ideal: true },
						echoCancellation: { ideal: true },
					},
				}),
			);
			const share = own(
				new Publish.Source.Screen({
					enabled: screenEnabled,
					video: screen.constraints ?? {
						frameRate: { ideal: 30 },
						width: { max: 1920 },
						height: { max: 1080 },
					},
					audio: screen.audio?.constraints ?? {
						channelCount: { ideal: 2, max: 2 },
						autoGainControl: { ideal: false },
						echoCancellation: { ideal: false },
						noiseSuppression: { ideal: false },
					},
				}),
			);
			this.#signals.run((effect) => {
				effect.set(this.#cameraVideo, effect.get(webcam.out.source)?.video);
				effect.set(this.#cameraAudio, effect.get(mic.out.source)?.audio);
			});

			const cameraCapture = own(
				new Publish.Video.Capture({ source: this.#cameraVideo, orientation: webcam.out.orientation }),
			);
			const screenCapture = own(new Publish.Video.Capture({ source: this.#screenVideo }));

			const cameraName = new Signal(broadcastPath(this.identity.peek(), KIND.camera));
			const screenName = new Signal(broadcastPath(this.identity.peek(), KIND.screen));
			this.#signals.run((effect) => {
				const identity = effect.get(this.identity);
				cameraName.set(broadcastPath(identity, KIND.camera));
				screenName.set(broadcastPath(identity, KIND.screen));
			});

			const shared = { ...destination, stats: this.stats, echoPath: this.echoPath };
			const cameraBroadcast = own(
				new Publish.Broadcast({
					...shared,
					enabled: this.enabled,
					name: cameraName,
					display: cameraCapture.out.display,
					rotation: cameraCapture.out.rotation,
				}),
			);
			this.#signals.run((effect) => {
				this.#screenPublished.set(publishScreen(effect.get(this.enabled), () => effect.get(this.#screenLive)));
			});
			const screenBroadcast = own(
				new Publish.Broadcast({
					...shared,
					enabled: this.#screenPublished,
					name: screenName,
					display: screenCapture.out.display,
				}),
			);

			const cameraEncoders = cameraRenditions.map(([name, config]) =>
				own(
					new Publish.Video.Encoder(name, {
						broadcast: cameraBroadcast,
						capture: cameraCapture,
						enabled: cameraEnabled,
						config,
					}),
				),
			);
			const microphoneCapture = own(
				new Publish.Audio.Capture({ source: this.#cameraAudio, enabled: microphoneEnabled }),
			);
			// A muted microphone stays in the catalog and its listeners stay subscribed, so the next word
			// reaches them at once; its capture is still released.
			const microphoneMuted = new Signal(!microphoneEnabled.peek());
			this.#signals.run((effect) => microphoneMuted.set(!effect.get(microphoneEnabled)));
			const microphoneEncoder = own(
				new Publish.Audio.Encoder(AUDIO, {
					broadcast: cameraBroadcast,
					capture: microphoneCapture,
					muted: microphoneMuted,
					volume: microphone.volume,
					config: microphone.config,
				}),
			);

			const screenEncoders = screenRenditions.map(([name, config]) =>
				own(
					new Publish.Video.Encoder(name, {
						broadcast: screenBroadcast,
						capture: screenCapture,
						enabled: this.#screenPublished,
						config,
					}),
				),
			);
			const shareCapture = own(
				new Publish.Audio.Capture({ source: this.#screenAudioSource, enabled: this.#screenLive }),
			);
			const shareEncoder = own(
				new Publish.Audio.Encoder(AUDIO, {
					broadcast: screenBroadcast,
					capture: shareCapture,
					enabled: this.#screenPublished,
					volume: screen.audio?.volume,
					config: screen.audio?.config,
				}),
			);

			this.camera = {
				enabled: cameraEnabled,
				source: webcam,
				capture: cameraCapture,
				broadcast: cameraBroadcast,
				...recovery(cameraEncoders, webcam),
			};
			this.microphone = {
				enabled: microphoneEnabled,
				source: mic,
				...encoding(microphoneEncoder, microphoneCapture, mic),
			};
			this.screen = {
				enabled: screenEnabled,
				source: share,
				capture: screenCapture,
				broadcast: screenBroadcast,
				audio: encoding(shareEncoder, shareCapture),
				...recovery(screenEncoders, share),
			};

			this.#signals.run((effect) => {
				const state = effect.get(share.out.state);
				const media = state.kind === "live" ? state.media : undefined;
				effect.set(this.#screenVideo, media?.video);
				effect.set(this.#screenAudioSource, media?.audio);
				this.#screenLive.set(media !== undefined);
				// A share that ended for any reason, including a dismissed picker, turns sharing off, so the
				// next share takes a new toggle. `screen.source.out.state` keeps the reason.
				if (state.kind === "ended") screenEnabled.set(false);
			});

			this.#signals.run((effect) => {
				this.#out.preview.set({
					video: !!effect.get(webcam.out.source)?.video,
					audio: !!effect.get(mic.out.source)?.audio,
					screen: effect.get(this.#screenLive),
					name: effect.get(this.user.name),
					avatar: effect.get(this.user.avatar),
					chat: effect.get(this.chatting),
					typing: effect.get(this.typing),
				});
			});

			own(serve(cameraBroadcast, { user: this.user, preview: this.#out.preview }));
		} catch (error) {
			// A refused destination, or any setting its part refuses, leaves no device to open.
			this.#signals.close();
			throw error;
		}
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}

// The audio track of both broadcasts.
const AUDIO = "audio";

const CAMERA: Local.Renditions = {
	"video/hd": { maxPixels: 1280 * 720 },
	"video/sd": { maxPixels: 640 * 360 },
};
const SCREEN: Local.Renditions = {
	"video/hd": { maxPixels: 1920 * 1080 },
	"video/sd": { maxPixels: 960 * 540 },
};

// Tracks the broadcasts publish besides their video.
const RESERVED = ["", AUDIO, Publish.Broadcast.CATALOG_TRACK, Stats.TRACK, CHAT, ...Object.values(TRACK)];

// The renditions to encode, refusing none at all and any whose track would collide with another.
function ladder(kind: string, renditions: Local.Renditions): [string, SignalInit<Publish.Video.Config | undefined>][] {
	const entries = Object.entries(renditions);
	if (entries.length === 0) throw new RangeError(`Local ${kind}.renditions names no rendition`);
	for (const [name] of entries) {
		if (RESERVED.includes(name))
			throw new RangeError(`Local ${kind}.renditions names a reserved track: ${JSON.stringify(name)}`);
	}
	return entries;
}

type Recoverable = { out: { error: Getter<Error | undefined> }; retry?(): void };

// The first failure, a device's before its renditions', and a retry that leaves the healthy ones alone.
function recovery(encoders: readonly Recoverable[], source?: Recoverable) {
	const parts = source ? [source, ...encoders] : encoders;
	return {
		error: new Derived(
			parts.map((part) => part.out.error),
			(...errors) => errors.find((error) => error !== undefined),
		),
		retry: () => {
			for (const part of parts) part.retry?.();
		},
	};
}

// One audio encoder and its capture, from the microphone or a share.
function encoding(
	encoder: Publish.Audio.Encoder,
	capture: Publish.Audio.Capture,
	source?: Publish.Source.Microphone,
): Local.Audio {
	return {
		volume: encoder.volume,
		config: encoder.config,
		root: capture.out.root,
		// Whether a gesture would start the capture, which one can't once its graph failed.
		blocked: new Derived([capture.blocked], (blocked) => blocked === "gesture"),
		...recovery([encoder], source),
	};
}

/** Types on {@link Local}: one per device, each holding that device's switch and what it feeds. */
export namespace Local {
	/**
	 * Video renditions of one capture, keyed by catalog track name, each with its encoder's settings; see
	 * {@link Publish.Video.Encoder.config}. Name at least one.
	 */
	export type Renditions = Readonly<Record<string, SignalInit<Publish.Video.Config | undefined>>>;

	/** Seeds for {@link Camera}. */
	export interface CameraProps {
		/** Capture the camera. Defaults to false. */
		enabled?: SignalInit<boolean>;
		/**
		 * The capture constraints, also live-editable via `source.constraints`. Defaults to the front camera at
		 * 720p and 30 fps.
		 */
		constraints?: SignalInit<Publish.Video.Constraints | undefined>;
		/** What to encode. Defaults to `video/hd` (720p) and `video/sd` (360p). */
		renditions?: Renditions;
	}

	/** Seeds for {@link Microphone}. */
	export interface MicrophoneProps extends AudioProps {
		/** Capture the microphone. Defaults to false. */
		enabled?: SignalInit<boolean>;
		/** The capture constraints, also live-editable via `source.constraints`. Defaults to voice processing. */
		constraints?: SignalInit<Publish.Audio.Constraints | undefined>;
	}

	/** Seeds for {@link Screen}. */
	export interface ScreenProps {
		/** Prompt for and capture a screen; turns off when the share ends. Defaults to false. */
		enabled?: SignalInit<boolean>;
		/**
		 * The next picker's video constraints, also live-editable via `source.video`. Defaults to at most 1080p,
		 * preferring 30 fps.
		 */
		constraints?: SignalInit<Publish.Video.Constraints | boolean | undefined>;
		/** What to encode. Defaults to `video/hd` (1080p) and `video/sd` (540p). */
		renditions?: Renditions;
		/** Seed the share's audio. */
		audio?: AudioProps & {
			/** The next picker's audio constraints, also live-editable via `source.audio`; false shares none. */
			constraints?: SignalInit<Publish.Audio.Constraints | boolean | undefined>;
		};
	}

	/** Seeds for {@link Audio}. */
	export interface AudioProps {
		/** Linear gain applied before encoding, where 1 (the default) is unity. */
		volume?: SignalInit<number>;
		/** The encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
		config?: SignalInit<Publish.Audio.Config | undefined>;
	}

	/** The camera: its switch, device, capture, and broadcast. */
	export interface Camera {
		/** Capture the camera. */
		readonly enabled: Signal<boolean>;
		/** The camera device. */
		readonly source: Publish.Source.Camera;
		/** Shared capture feeding every camera rendition. */
		readonly capture: Publish.Video.Capture;
		/** Camera+mic broadcast at `{identity}/camera.hang`. */
		readonly broadcast: Publish.Broadcast;
		/**
		 * Why the camera isn't publishing: its device's failure, or else the first among its renditions, which
		 * can stop encoding while the device stays live.
		 */
		readonly error: Getter<Error | undefined>;
		/** Retry the device or the failed renditions, leaving healthy ones alone. */
		retry(): void;
	}

	/** One encoded audio track: its gain, settings, and health. */
	export interface Audio {
		/** Linear gain applied before encoding, where 1 is unity. */
		readonly volume: Signal<number>;
		/** The encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
		readonly config: Signal<Publish.Audio.Config | undefined>;
		/** The raw capture graph while capture is running; its context may render silently. */
		readonly root: Getter<AudioNode | undefined>;
		/** Why the audio isn't publishing: its device's failure, its capture graph's, or its encoder's. */
		readonly error: Getter<Error | undefined>;
		/** Retry whichever of them failed. */
		retry(): void;
		/**
		 * True only while capture waits for the page's first click or keypress, which starts it; a failure is
		 * reported by `error` instead.
		 */
		readonly blocked: Getter<boolean>;
	}

	/** The microphone: its switch, device, and encoding. It publishes on the camera's broadcast. */
	export interface Microphone extends Audio {
		/** Capture the microphone. Off mutes the rendition rather than removing it. */
		readonly enabled: Signal<boolean>;
		/** The microphone device. */
		readonly source: Publish.Source.Microphone;
	}

	/** The screen share: its switch, picker, capture, broadcast, and audio. */
	export interface Screen {
		/** Prompt for and capture a screen. Turns off when the share ends, and `source.out.state` says why. */
		readonly enabled: Signal<boolean>;
		/** The screen picker and its share. */
		readonly source: Publish.Source.Screen;
		/** Shared capture feeding every screen rendition. */
		readonly capture: Publish.Video.Capture;
		/** Screenshare broadcast at `{identity}/screen.hang`. */
		readonly broadcast: Publish.Broadcast;
		/** The share's audio, silent when the share has none. */
		readonly audio: Audio;
		/**
		 * Why the screen isn't publishing: the picker's failure, or else the first among its renditions, which
		 * can stop encoding while the share stays live. A dismissed picker is not a failure.
		 */
		readonly error: Getter<Error | undefined>;
		/** Retry the failed renditions on the same share. Turn `enabled` on again to open another picker. */
		retry(): void;
	}
}
