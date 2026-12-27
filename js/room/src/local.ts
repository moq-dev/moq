/**
 * The local participant: camera+mic and screenshare publishers.
 *
 * @module
 */

import type * as Moq from "@moq/net";
import * as Publish from "@moq/publish";
import {
	Derived,
	Effect,
	type Getter,
	type GetterInit,
	getter,
	type Inputs,
	type Readonlys,
	Signal,
} from "@moq/signals";
import { publishScreen } from "./flow.ts";
import { type Preview, serve, type UserProps, userFields } from "./metadata.ts";
import { broadcastPath, KIND } from "./path.ts";

/** Signals the local participant reads. */
export type LocalInput = {
	/** The origin to publish into, normally a connection's `origin`. Nothing publishes while undefined. */
	origin: Getter<Moq.Origin.Table | undefined>;
	/** The bandwidth allocator the encoders draw from, normally the connection's `allocator`. */
	bandwidth: Getter<Moq.Bandwidth.Handle | undefined>;
	/** Participant identity; broadcast names are `{identity}/camera.hang` and `{identity}/screen.hang`. */
	identity: Getter<Moq.Path.Valid>;
	/** Whether both broadcasts publish a stats track; see {@link Publish.BroadcastInput.stats}. Defaults to false. */
	stats?: Getter<boolean>;
	/** Which renditions wait for a subscriber before encoding. Defaults to `"retain"`. */
	onDemand?: Getter<Publish.OnDemand>;
	/** The connection's PROBE estimates, which the stats tracks report; see {@link Publish.BroadcastInput.probe}. */
	probe?: Getter<Moq.Connection.Probe | undefined>;
	/** Transport counters the stats tracks report; see {@link Publish.BroadcastInput.sample}. */
	sample?: Getter<Moq.Connection.Sample | undefined>;
	/** The wire transport the stats tracks report; see {@link Publish.BroadcastInput.transport}. */
	transport?: Getter<Moq.Connection.Transport | undefined>;
	/**
	 * Where viewers may publish feedback, relative to each broadcast; see
	 * {@link Publish.BroadcastInput.echoPath}. Both broadcasts share it: `viewers` solicits feedback
	 * for camera and screen alike under `{identity}/viewers`, so a viewer watching both needs a
	 * distinct echo name per player, while the empty reference `""` solicits it under each
	 * broadcast's own path. Viewers need publish grants there. Undefined (the default) solicits none.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
	 */
	echoPath?: Getter<Moq.Path.Relative | undefined>;
};

/** Constructor options: the wired inputs, the switches, and the audio and user seeds. */
export type LocalProps = Inputs<LocalInput> & {
	/** Participant identity; broadcast names are `{identity}/camera.hang` and `{identity}/screen.hang`. */
	identity: GetterInit<Moq.Path.Valid>;
	/**
	 * When true, announce the camera broadcast (joining the room). Pass a Signal to share it with the app. Defaults to false.
	 * Each switch is a writable Signal since the app and Local both write it, so a read-only input could not stay in step.
	 */
	enabled?: boolean | Signal<boolean>;
	/** Camera capture and publishing. */
	camera?: {
		/** Capture the camera. Pass a Signal to share it with the app. Defaults to false. */
		enabled?: boolean | Signal<boolean>;
		/** Which camera and microphone renditions wait for a subscriber before encoding. Inherits the top-level value. */
		onDemand?: GetterInit<Publish.OnDemand>;
	};
	/** The microphone's switch. */
	microphone?: {
		/** Capture the microphone. Pass a Signal to share it with the app. Defaults to false. */
		enabled?: boolean | Signal<boolean>;
		/** The microphone encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
		config?: Publish.Audio.Config | Signal<Publish.Audio.Config | undefined>;
	};
	/** Screen capture and publishing. */
	screen?: {
		/** Prompt for and capture a screen; turns off when the share ends. Pass a Signal to share it with the app. Defaults to false. */
		enabled?: boolean | Signal<boolean>;
		/** Which screen renditions wait for a subscriber before encoding. Inherits the top-level value. */
		onDemand?: GetterInit<Publish.OnDemand>;
		/** The screen video capture and rendition settings. */
		video?: {
			/** Constraints for the next `getDisplayMedia` picker. Defaults to at most 1920×1080 with 30 fps preferred. */
			constraints?: Publish.Video.Constraints | Signal<Publish.Video.Constraints | boolean | undefined>;
			/**
			 * Video renditions keyed by catalog track name. Defaults to `video/hd` (1080p) and `video/sd` (540p).
			 * Supply at least one track. Empty names, `audio`, and `catalog.json` are reserved.
			 */
			renditions?: Readonly<Record<string, Publish.Video.Config | Signal<Publish.Video.Config | undefined>>>;
		};
		/** The share's audio. */
		audio?: {
			/** The share audio encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
			config?: Publish.Audio.Config | Signal<Publish.Audio.Config | undefined>;
		};
	};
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
 * microphone capture are separate knobs; the screenshare broadcast is
 * announced only while joined and a share is live, so nothing is published
 * before joining or after leaving.
 *
 * @example
 * ```ts
 * import { Local } from "@moq/room";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection;
 * const local = new Local({
 *     origin: connection.origin, bandwidth: connection.allocator, identity: Path.from("alice"),
 * });
 * local.enabled.set(true); // Defaults to false. Join before announcing camera media.
 * // Call local.close() to leave and release devices.
 * ```
 */
export class Local {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<LocalInput>;

	/** Announce the camera broadcast (join the room). */
	readonly enabled: Signal<boolean>;

	/** The camera: its switch, device, capture, and the broadcast it publishes. */
	readonly camera: Local.Camera;
	/** The microphone: its switch, device, and gain. It publishes on the camera's broadcast. */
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

	// Created only once every switch is accepted, so a refused one leaves nothing to close.
	#signals: Effect;

	constructor(props: LocalProps) {
		const screenRenditions = Object.entries(
			props.screen?.video?.renditions ?? {
				"video/hd": { maxPixels: 1920 * 1080 },
				"video/sd": { maxPixels: 960 * 540 },
			},
		);
		if (screenRenditions.length === 0) throw new RangeError("Local screen video renditions cannot be empty");
		for (const [name] of screenRenditions) {
			if (name === "" || name === "audio" || name === Publish.Broadcast.CATALOG_TRACK) {
				throw new RangeError(`Local screen video rendition name is invalid: ${JSON.stringify(name)}`);
			}
		}
		this.in = {
			origin: getter(props.origin),
			bandwidth: getter(props.bandwidth),
			identity: getter(props.identity),
			stats: getter(props.stats ?? false),
			onDemand: getter(props.onDemand ?? "retain"),
			probe: getter(props.probe),
			sample: getter(props.sample),
			transport: getter(props.transport),
			echoPath: getter(props.echoPath),
		};
		this.enabled = knob("enabled", props.enabled);
		const cameraEnabled = knob("camera.enabled", props.camera?.enabled);
		const microphoneEnabled = knob("microphone.enabled", props.microphone?.enabled);
		const screenEnabled = knob("screen.enabled", props.screen?.enabled);
		this.#signals = new Effect();
		this.typing = new Signal(false);
		this.chatting = new Signal(false);
		this.user = userFields(props.user);

		const origin = this.in.origin;
		const bandwidth = this.in.bandwidth;

		const webcam = new Publish.Source.Camera({
			enabled: cameraEnabled,
			constraints: {
				width: { ideal: 1280 },
				height: { ideal: 720 },
				frameRate: { ideal: 30 },
				facingMode: { ideal: "user" },
			},
		});
		this.#signals.cleanup(() => webcam.close());

		const mic = new Publish.Source.Microphone({
			enabled: microphoneEnabled,
			constraints: {
				channelCount: { ideal: 1, max: 2 },
				autoGainControl: { ideal: true },
				noiseSuppression: { ideal: true },
				echoCancellation: { ideal: true },
			},
		});
		this.#signals.cleanup(() => mic.close());

		const share = new Publish.Source.Screen({
			enabled: screenEnabled,
			video: props.screen?.video?.constraints ?? {
				frameRate: { ideal: 30 },
				width: { max: 1920 },
				height: { max: 1080 },
			},
			audio: {
				channelCount: { ideal: 2, max: 2 },
				autoGainControl: { ideal: false },
				echoCancellation: { ideal: false },
				noiseSuppression: { ideal: false },
			},
		});
		this.#signals.cleanup(() => share.close());
		this.#signals.run((effect) => {
			effect.set(this.#cameraVideo, effect.get(webcam.out.source)?.video);
			effect.set(this.#cameraAudio, effect.get(mic.out.source)?.audio);
		});

		const cameraCapture = new Publish.Video.Capture({
			source: this.#cameraVideo,
			orientation: webcam.out.orientation,
		});
		this.#signals.cleanup(() => cameraCapture.close());

		const screenCapture = new Publish.Video.Capture({ source: this.#screenVideo });
		this.#signals.cleanup(() => screenCapture.close());

		const cameraName = new Signal(broadcastPath(this.in.identity.peek(), KIND.camera));
		const screenName = new Signal(broadcastPath(this.in.identity.peek(), KIND.screen));
		this.#signals.run((effect) => {
			const identity = effect.get(this.in.identity);
			cameraName.set(broadcastPath(identity, KIND.camera));
			screenName.set(broadcastPath(identity, KIND.screen));
		});

		const cameraBroadcast = new Publish.Broadcast({
			origin,
			enabled: this.enabled,
			name: cameraName,
			display: cameraCapture.out.display,
			rotation: cameraCapture.out.rotation,
			stats: this.in.stats,
			probe: this.in.probe,
			sample: this.in.sample,
			transport: this.in.transport,
			echoPath: this.in.echoPath,
			onDemand: props.camera?.onDemand !== undefined ? getter(props.camera.onDemand) : this.in.onDemand,
		});
		this.#signals.cleanup(() => cameraBroadcast.close());

		this.#signals.run((effect) => {
			this.#screenPublished.set(publishScreen(effect.get(this.enabled), () => effect.get(this.#screenLive)));
		});

		const screenBroadcast = new Publish.Broadcast({
			origin,
			enabled: this.#screenPublished,
			name: screenName,
			display: screenCapture.out.display,
			stats: this.in.stats,
			probe: this.in.probe,
			sample: this.in.sample,
			transport: this.in.transport,
			echoPath: this.in.echoPath,
			onDemand: props.screen?.onDemand !== undefined ? getter(props.screen.onDemand) : this.in.onDemand,
		});
		this.#signals.cleanup(() => screenBroadcast.close());

		const cameraHd = new Publish.Video.Encoder("video/hd", {
			broadcast: cameraBroadcast,
			capture: cameraCapture,
			enabled: cameraEnabled,
			bandwidth,
			config: { maxPixels: 1280 * 720 },
		});
		this.#signals.cleanup(() => cameraHd.close());

		const cameraSd = new Publish.Video.Encoder("video/sd", {
			broadcast: cameraBroadcast,
			capture: cameraCapture,
			enabled: cameraEnabled,
			bandwidth,
			config: { maxPixels: 640 * 360 },
		});
		this.#signals.cleanup(() => cameraSd.close());

		const microphoneCapture = new Publish.Audio.Capture({
			source: this.#cameraAudio,
			enabled: microphoneEnabled,
		});
		this.#signals.cleanup(() => microphoneCapture.close());

		// A muted microphone stays in the catalog and its listeners stay subscribed, so the next word
		// reaches them at once; its capture is still released.
		const microphoneMuted = new Signal(!microphoneEnabled.peek());
		this.#signals.run((effect) => microphoneMuted.set(!effect.get(microphoneEnabled)));
		const microphoneAudio = new Publish.Audio.Encoder("audio", {
			broadcast: cameraBroadcast,
			capture: microphoneCapture,
			muted: microphoneMuted,
			bandwidth,
			config: props.microphone?.config,
		});
		this.#signals.cleanup(() => microphoneAudio.close());

		const screenEncoders = screenRenditions.map(([name, config]) => {
			const encoder = new Publish.Video.Encoder(name, {
				broadcast: screenBroadcast,
				capture: screenCapture,
				enabled: this.#screenPublished,
				bandwidth,
				config,
			});
			this.#signals.cleanup(() => encoder.close());
			return encoder;
		});

		const screenAudioCapture = new Publish.Audio.Capture({
			source: this.#screenAudioSource,
			enabled: this.#screenLive,
		});
		this.#signals.cleanup(() => screenAudioCapture.close());

		const screenAudio = new Publish.Audio.Encoder("audio", {
			broadcast: screenBroadcast,
			capture: screenAudioCapture,
			enabled: this.#screenPublished,
			bandwidth,
			config: props.screen?.audio?.config,
		});
		this.#signals.cleanup(() => screenAudio.close());

		this.camera = {
			enabled: cameraEnabled,
			source: webcam,
			capture: cameraCapture,
			broadcast: cameraBroadcast,
			...recovery([cameraHd, cameraSd]),
		};
		this.microphone = {
			enabled: microphoneEnabled,
			source: mic,
			volume: microphoneAudio.volume,
			config: microphoneAudio.config,
			root: microphoneCapture.out.root,
			...recovery([microphoneAudio]),
			blocked: gestureBlocked(microphoneCapture),
		};
		this.screen = {
			enabled: screenEnabled,
			source: share,
			capture: screenCapture,
			broadcast: screenBroadcast,
			audio: {
				root: screenAudioCapture.out.root,
				config: screenAudio.config,
				...recovery([screenAudio]),
				blocked: gestureBlocked(screenAudioCapture),
			},
			...recovery(screenEncoders),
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

		const metadata = serve(cameraBroadcast, { user: this.user, preview: this.#out.preview });
		this.#signals.cleanup(() => metadata.close());
	}

	/** Release this participant's subscriptions and media resources. */
	close() {
		this.#signals.close();
	}
}

// The first failure across a source's renditions, and a retry that leaves the healthy ones alone.
function recovery(encoders: readonly (Publish.Video.Encoder | Publish.Audio.Encoder)[]) {
	const sources = encoders.map((encoder) => encoder.out.error);
	return {
		error: new Derived(sources, (...errors) => errors.find((error) => error !== undefined)),
		retry: () => {
			for (const encoder of encoders) encoder.retry();
		},
	};
}

// Whether a gesture would start the capture, which one can't once its graph failed.
function gestureBlocked(capture: Publish.Audio.Capture): Getter<boolean> {
	return new Derived([capture.blocked], (blocked) => blocked === "gesture");
}

// A switch as a writable Signal. A read-only readable, as this once accepted, would be stored as the
// value and read as truthy, so it is refused before anything captures or announces.
function knob(name: string, value: boolean | Signal<boolean> | undefined): Signal<boolean> {
	const signal = Signal.from(value ?? false);
	if (typeof signal.peek() !== "boolean") throw new TypeError(`Local ${name} takes a boolean or a Signal<boolean>`);
	return signal;
}

/** Types on {@link Local}: one per device, each holding that device's switch and what it feeds. */
export namespace Local {
	/** The camera: its switch, device, capture, and broadcast. */
	export interface Camera {
		/** Capture the camera. */
		readonly enabled: Signal<boolean>;
		/** The camera device. */
		readonly source: Publish.Source.Camera;
		/** Shared capture feeding the hd and sd renditions. */
		readonly capture: Publish.Video.Capture;
		/** Camera+mic broadcast at `{identity}/camera.hang`. */
		readonly broadcast: Publish.Broadcast;
		/**
		 * The first failure among the camera renditions, which can stop encoding while the device stays live.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		readonly error?: Getter<Error | undefined>;
		/**
		 * Retry the failed camera renditions on the same device, leaving healthy ones alone.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		retry?(): void;
	}

	/** The microphone: its switch, device, and gain. It publishes on the camera's broadcast. */
	export interface Microphone {
		/** Capture the microphone. Off mutes the rendition rather than removing it. */
		readonly enabled: Signal<boolean>;
		/** The microphone device. */
		readonly source: Publish.Source.Microphone;
		/** Linear gain applied before encoding, where 1 is unity. */
		readonly volume: Signal<number>;
		/** The microphone encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
		readonly config: Signal<Publish.Audio.Config | undefined>;
		/** Raw microphone graph while capture is running; its context may render silently. */
		readonly root: Getter<AudioNode | undefined>;
		/**
		 * Why the microphone isn't encoding while its device stays live; `source.out.state` reports the device.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		readonly error?: Getter<Error | undefined>;
		/**
		 * Retry the failed microphone encoder or its capture graph on the same device.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		retry?(): void;
		/**
		 * True only while capture waits for the page's first click or keypress, which starts it; a failure is
		 * reported by `error` instead.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		readonly blocked?: Getter<boolean>;
	}

	/** The screen share: its switch, picker, capture, broadcast, and audio. */
	export interface Screen {
		/** Prompt for and capture a screen. Turns off when the share ends, and `source.out.state` says why. */
		readonly enabled: Signal<boolean>;
		/** The screen picker and its share. */
		readonly source: Publish.Source.Screen;
		/** Shared capture feeding the screen renditions. */
		readonly capture: Publish.Video.Capture;
		/** Screenshare broadcast at `{identity}/screen.hang`. */
		readonly broadcast: Publish.Broadcast;
		/** The share's audio. */
		readonly audio: {
			/** Raw screen audio graph while capture is running; its context may render silently. */
			readonly root: Getter<AudioNode | undefined>;
			/** The share audio encoder's codec and join; see {@link Publish.Audio.Encoder.config}. */
			readonly config: Signal<Publish.Audio.Config | undefined>;
			/**
			 * Why the share's audio isn't encoding while the share stays live.
			 * Always set on {@link Local}; optional for existing implementations.
			 */
			readonly error?: Getter<Error | undefined>;
			/**
			 * Retry the share's failed audio encoder or its capture graph on the same share.
			 * Always set on {@link Local}; optional for existing implementations.
			 */
			retry?(): void;
			/**
			 * True only while capture waits for the page's first click or keypress, which starts it; a failure is
			 * reported by `error` instead.
			 * Always set on {@link Local}; optional for existing implementations.
			 */
			readonly blocked?: Getter<boolean>;
		};
		/**
		 * The first failure among the screen renditions, which can stop encoding while the share stays live.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		readonly error?: Getter<Error | undefined>;
		/**
		 * Retry the failed screen renditions on the same share, leaving healthy ones alone.
		 * Always set on {@link Local}; optional for existing implementations.
		 */
		retry?(): void;
	}
}
