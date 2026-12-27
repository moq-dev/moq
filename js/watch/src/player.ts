import { Duration, type Wall } from "@moq/clock";
import type { Echo } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { Rewind } from "./archive.ts";
import * as Audio from "./audio/index.ts";
import type { Broadcast, CatalogFormat } from "./broadcast.ts";
import { collect } from "./feedback.ts";
import { hasTail, videoEnabled } from "./flow.ts";
import { type Delay, type Mode, STRETCH, Sync } from "./sync.ts";
import * as Text from "./text/index.ts";
import * as Video from "./video/index.ts";
import { holdViewer } from "./viewer.ts";

/** Inputs for a complete broadcast playback pipeline. */
export type PlayerInput = {
	/** Read-side origin that supplies the broadcast, borrowed without its lifecycle. */
	origin: Getter<Moq.Origin.Reader | undefined>;
	/** Broadcast path relative to the origin. */
	name: Getter<Moq.Path.Valid>;
	/** Whether the pipeline may subscribe. */
	enabled: Getter<boolean>;
	/** Follow the broadcast's announcements, waiting for one before subscribing. */
	follow: Getter<boolean>;
	/** Catalog format override, or automatic detection when absent. */
	catalogFormat: Getter<CatalogFormat | undefined>;
	/** Catalog supplied when the format is `manual`. */
	catalog: Getter<Catalog.Root | undefined>;
	/** Pause media and captions. */
	paused: Getter<boolean>;
	/** Start at the live edge (default) or the oldest retained media on timed tracks. */
	mode?: Getter<Mode>;
	/**
	 * Path of a broadcast holding this one's history past the live broadcast's max age, relative to the
	 * origin. DVR playback reads it for the times the live broadcast's cache let go of.
	 */
	archive?: Getter<Moq.Path.Valid | undefined>;
	/** Playback distance from the live edge. */
	delay: Getter<Delay>;
	/** Future-dated media held beyond the live edge. */
	lookahead: Getter<Duration>;
	/** How far audio may trail the clock before it skips onto it; zero turns the time stretch off. */
	stretch: Getter<Duration>;
	/** Video rendition and canvas output. */
	video: {
		/** Desired video rendition or quality limits. */
		target: Getter<Video.Target | undefined>;
		/** Canvas to paint video into. */
		canvas: Getter<Video.Canvas | undefined>;
		/** Canvas visibility policy for video downloads. */
		visible: Getter<Video.Visible>;
		/** Which graphics API paints the canvas. */
		backend: Getter<Video.Backend>;
		/**
		 * Delivery priority of the video track against the connection's other subscriptions, in
		 * `-128..=127` with higher sent first.
		 */
		priority: Getter<number>;
	};
	/** Audio rendition and speaker output. */
	audio: {
		/** Desired audio rendition, or automatic selection when absent. */
		target: Getter<Audio.Target | undefined>;
		/** Speaker volume from zero to one. */
		volume: Getter<number>;
		/** Silence audio and stop its download. */
		muted: Getter<boolean>;
		/**
		 * Delivery priority of the audio track against the connection's other subscriptions, in
		 * `-128..=127` with higher sent first.
		 */
		priority: Getter<number>;
	};
	/**
	 * The claim this player holds on its connection's receive estimate while it downloads. Video
	 * selects from the claim's grant less the audio it covers, so without a claim it ranks alone.
	 */
	viewer: {
		/** Where to claim, normally the connection's `viewers`; absent claims nothing. */
		viewers: Getter<Pick<Moq.Bandwidth.Viewers, "watch"> | undefined>;
		/**
		 * The ceiling in bits per second, or absent to follow the catalog: the receive rate that
		 * selects the best enabled video rendition, plus the selected audio rendition's bitrate.
		 * Either applies only while something downloads, and `0` claims nothing.
		 */
		max: Getter<number | undefined>;
	};
	/** Caption track and overlay. */
	text: {
		/** Selected caption track, or undefined for off. */
		target: Getter<string | undefined>;
		/** Container to render captions into. */
		container: Getter<HTMLElement | undefined>;
	};
};

/**
 * Constructor options for {@link Player}; omitted controls use the element defaults. The inputs of
 * each media kind nest under its own key.
 */
export type PlayerProps = Inputs<Omit<PlayerInput, "video" | "audio" | "text" | "viewer">> & {
	[K in "video" | "audio" | "text" | "viewer"]?: Inputs<PlayerInput[K]>;
};

/** Signals the player derives. */
export type PlayerOutput = {
	/**
	 * The viewer claim's grant in bits per second: this player's slice of the connection's receive
	 * estimate, which video selects from after the audio it covers. Undefined without a claim or an
	 * estimate.
	 */
	grant: Getter<number | undefined>;
	/** The broadcast being played: {@link Player.broadcast}, or the archive once DVR playback reads it. */
	broadcast?: Getter<Broadcast>;
};

/**
 * Owns the broadcast, synchronized media pipelines, and their download policy.
 *
 * @example
 * ```ts
 * import { Player } from "@moq/watch";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection, canvas: HTMLCanvasElement;
 * const player = new Player({
 *     origin: connection.origin, name: Path.from("alice.hang"), video: { canvas },
 *     viewer: { viewers: connection.viewers },
 * });
 * // Call player.close() when playback ends.
 * ```
 */
export class Player {
	/** Inputs wired into the pipeline. Pass signals to change them after construction. */
	readonly in: Readonlys<Omit<PlayerInput, "video" | "audio" | "text" | "viewer">> & {
		readonly [K in "video" | "audio" | "text" | "viewer"]: Readonlys<PlayerInput[K]>;
	};
	/**
	 * The live broadcast's subscription and effective catalog. Playback may read the archive instead;
	 * see `out.broadcast`.
	 */
	readonly broadcast: Broadcast;
	/** Shared audio, video, and caption clock. */
	readonly sync: Sync;
	/** Selected caption rendition. */
	readonly text: Text.Source;
	/** Video decoder; `video.source` selects its rendition. */
	readonly video: Video.Decoder;
	/** Audio decoder; `audio.source` selects its rendition. */
	readonly audio: Audio.Decoder;
	/** Canvas video output. */
	readonly renderer: Video.Renderer;
	/** Speaker audio output. */
	readonly emitter: Audio.Emitter;
	/** Caption overlay output. */
	readonly textRenderer: Text.Renderer;
	/** The derived outputs, read-only. */
	readonly out: Readonlys<PlayerOutput>;

	#videoEnabled = new Signal(false);
	#videoRate = new Signal<number | undefined>(undefined);
	#audioEnabled = new Signal(false);
	#captionsEnabled = new Signal(false);
	#tail = new Signal(false);
	#starved = new Signal(false);
	// Whether media being played reached its end and none of it is left, unlike a tail that is only paused
	// by hiding or muting.
	#ended = new Signal(false);
	#rewind: Rewind;
	#signals = new Effect();

	constructor(props: PlayerProps = {}) {
		const mode = getter<Mode>(props.mode ?? "live");
		const archive = getter<Moq.Path.Valid | undefined>(props.archive);
		this.in = {
			origin: getter(props.origin),
			name: getter(props.name ?? Path.empty()),
			enabled: getter(props.enabled ?? true),
			follow: getter(props.follow ?? true),
			catalogFormat: getter<CatalogFormat | undefined>(props.catalogFormat),
			catalog: getter(props.catalog),
			paused: getter(props.paused ?? false),
			mode,
			archive,
			delay: getter(props.delay ?? "auto"),
			lookahead: getter(props.lookahead ?? Duration.ZERO),
			stretch: getter(props.stretch ?? STRETCH),
			video: {
				target: getter<Video.Target | undefined>(props.video?.target),
				canvas: getter(props.video?.canvas),
				visible: getter(props.video?.visible ?? "20%"),
				backend: getter<Video.Backend>(props.video?.backend ?? "auto"),
				priority: getter(props.video?.priority ?? Catalog.PRIORITY.video),
			},
			audio: {
				target: getter<Audio.Target | undefined>(props.audio?.target),
				volume: getter(props.audio?.volume ?? 0.5),
				muted: getter(props.audio?.muted ?? false),
				priority: getter(props.audio?.priority ?? Catalog.PRIORITY.audio),
			},
			viewer: {
				viewers: getter(props.viewer?.viewers),
				max: getter<number | undefined>(props.viewer?.max),
			},
			text: {
				target: getter<string | undefined>(props.text?.target),
				container: getter(props.text?.container),
			},
		};

		this.sync = new Sync({ mode, delay: this.in.delay, lookahead: this.in.lookahead, stretch: this.in.stretch });
		this.#signals.cleanup(() => this.sync.close());

		this.#rewind = new Rewind({
			...this.in,
			mode,
			archive,
			tail: this.#tail,
			sync: this.sync,
			starved: this.#starved,
			media: { video: this.#videoEnabled, audio: this.#audioEnabled },
			ended: this.#ended,
		});
		this.#signals.cleanup(() => this.#rewind.close());
		this.broadcast = this.#rewind.live;
		const playing = this.#rewind.playing;

		const videoSource = new Video.Source({
			broadcast: playing,
			target: this.in.video.target,
			rate: this.#videoRate,
		});
		const audioSource = new Audio.Source({
			broadcast: playing,
			target: this.in.audio.target,
		});
		this.#signals.cleanup(() => {
			videoSource.close();
			audioSource.close();
		});

		this.text = new Text.Source({ broadcast: playing, target: this.in.text.target });
		this.#signals.cleanup(() => this.text.close());

		this.#signals.run((effect) => {
			const paused = effect.get(mode) === "dvr" && effect.get(this.in.paused);
			const resumed = !paused && this.sync.paused.peek() !== undefined;
			this.sync.pause(paused);
			if (resumed) this.#rewind.resume();
		});
		const identity = this.#signals.computed((effect) => effect.get(effect.get(playing).out.active)?.closed);
		this.#signals.run((effect) => {
			if (effect.get(mode) === "dvr" && effect.get(identity)) this.sync.reset();
		});

		this.video = new Video.Decoder({
			source: videoSource,
			sync: this.sync,
			enabled: this.#videoEnabled,
			priority: this.in.video.priority,
		});
		this.audio = new Audio.Decoder({
			source: audioSource,
			sync: this.sync,
			enabled: this.#audioEnabled,
			priority: this.in.audio.priority,
		});
		this.#signals.cleanup(() => {
			this.video.close();
			this.audio.close();
		});

		this.emitter = new Audio.Emitter({
			decoder: this.audio,
			volume: this.in.audio.volume,
			muted: this.in.audio.muted,
			paused: this.in.paused,
		});
		this.renderer = new Video.Renderer({
			decoder: this.video,
			canvas: this.in.video.canvas,
			visible: this.in.video.visible,
			backend: this.in.video.backend,
		});
		this.#signals.cleanup(() => {
			this.emitter.close();
			this.renderer.close();
		});

		this.textRenderer = new Text.Renderer({
			source: this.text,
			sync: this.sync,
			container: this.in.text.container,
			enabled: this.#captionsEnabled,
		});
		this.#signals.cleanup(() => this.textRenderer.close());

		// Claim only for the media being downloaded, so a hidden or muted player asks for less.
		const audioBitrate = this.#signals.computed((effect) =>
			effect.get(this.#audioEnabled) && !effect.get(this.audio.out.error)
				? (effect.get(audioSource.out.config)?.bitrate ?? 0)
				: 0,
		);
		const max = this.#signals.computed((effect) => {
			const video = effect.get(this.#videoEnabled);
			if (!video && !effect.get(this.#audioEnabled)) return 0;
			const override = effect.get(this.in.viewer.max);
			if (override !== undefined) return override;
			const audio = effect.get(audioBitrate) ?? 0;
			return video ? (effect.get(videoSource.out.ceiling) ?? 0) + audio : audio;
		});
		const grant = holdViewer(this.#signals, this.in.viewer.viewers, max);
		this.out = { grant, broadcast: playing };

		// Video spends what the grant leaves after the audio it covers. A grant that excludes video,
		// while video isn't downloading, says nothing about it, so selection holds its last rate.
		this.#signals.run((effect) => {
			const rate = effect.get(this.#videoEnabled) ? effect.get(grant) : undefined;
			effect.set(
				this.#videoRate,
				rate === undefined ? undefined : Math.max(0, rate - (effect.get(audioBitrate) ?? 0)),
			);
		});

		// History that nothing at its origin can start: startup released nothing (a packet's arrival, as
		// an audio warmup's, only anchors the clock provisionally), and each
		// enabled decoder judged the catalog snapshot it plays empty, as when it names only disabled
		// renditions or tracks that ended before the origin. Its catalog moves on once both judged it,
		// or once an enabled one's rendition ended there: a lone selection that is hidden or muted
		// keeps its session, since it may still play.
		this.#signals.run((effect) => {
			if (effect.get(this.sync.mode) !== "dvr" || effect.get(this.sync.anchored)) return;
			const read = effect.get(effect.get(playing).snapshot);
			if (read === undefined) return;
			const judged = [
				{ enabled: effect.get(this.#videoEnabled), exhausted: effect.get(this.video.exhausted) },
				{ enabled: effect.get(this.#audioEnabled), exhausted: effect.get(this.audio.exhausted) },
			].map(({ enabled, exhausted }) => ({
				enabled,
				exhausted: exhausted?.snapshot === read ? exhausted : undefined,
			}));
			if (!judged.some(({ enabled }) => enabled)) return;
			if (judged.some(({ enabled, exhausted }) => enabled && !exhausted)) return;
			const finished = judged.some(({ enabled, exhausted }) => enabled && exhausted?.finished);
			if (!finished && judged.some(({ exhausted }) => !exhausted)) return;
			effect.set(this.#starved, true, false);
		});

		// A finished broadcast stays live while the media being played has some of it left, so it reads
		// offline only once playback reached the end. Media not downloading, or audio that failed, has nothing to play.
		this.#signals.run((effect) => {
			const video = effect.get(this.#videoEnabled) && effect.get(videoSource.out.config) !== undefined;
			const audio =
				effect.get(this.#audioEnabled) &&
				!effect.get(this.sync.out.instant) &&
				!effect.get(this.audio.out.error) &&
				effect.get(audioSource.out.config) !== undefined;
			const tail = hasTail(
				video && !effect.get(this.video.out.ended),
				audio && !effect.get(this.audio.out.ended),
			);
			this.#tail.set(tail);
			this.#ended.set((video || audio) && !tail);
		});

		this.#signals.run((effect) => {
			this.#captionsEnabled.set(
				effect.get(this.in.enabled) && (effect.get(mode) === "dvr" || !effect.get(this.in.paused)),
			);
		});
		this.#signals.run((effect) => {
			// Pausing history parks the ring and the subscriptions at the same playhead.
			const audio =
				effect.get(mode) === "dvr" ? !effect.get(this.in.audio.muted) : effect.get(this.emitter.out.enabled);
			this.#audioEnabled.set(effect.get(this.in.enabled) && audio);
		});
		this.#signals.run((effect) => {
			const visible = effect.get(this.renderer.out.visible);
			const enabled = effect.get(this.in.enabled);
			const paused = enabled && effect.get(mode) === "live" && effect.get(this.in.paused);
			// A custom compositor has no canvas paint to wait for. Its stream starts with
			// the first paced picture, which can come after the built-in startup poster.
			const ready =
				paused &&
				visible &&
				(effect.get(this.in.video.canvas)
					? !!effect.get(this.renderer.painted)
					: effect.get(this.video.out.paced));
			this.#videoEnabled.set(videoEnabled(enabled, visible, paused, ready));
		});
	}

	/**
	 * What this player received and played of each rendition in the catalog of the broadcast being played,
	 * keyed by rendition ID: the cumulative counters its feedback report carries. Parse them with the
	 * connection's transport counters through `Hang.Echo.SnapshotSchema`, and grade two consecutive
	 * snapshots with `Hang.Health.viewer`.
	 */
	feedback(): Record<string, Echo.RenditionInput> {
		return collect([this.video, this.audio], this.#rewind.playing.peek().in.name.peek());
	}

	/** Re-anchor buffered playback at a content boundary. */
	reset(): void {
		this.sync.reset();
		this.audio.reset();
	}

	/**
	 * Play from `timestamp` in DVR mode; throws in live mode. A `Duration` is a media time on the
	 * timeline `sync.now()` reports, and a `Wall` is a wall-clock time, which the catalog's `sync.clock`
	 * places on it.
	 *
	 * Each track reads from the group containing `timestamp` and plays from `timestamp` itself, the
	 * earlier part only priming its decoder, except the picture showing at `timestamp`. A `timestamp` in a gap between groups or before the oldest
	 * retained one plays from the next group instead; read where playback started from `sync.now()`.
	 * The catalog in effect at that time selects the renditions, and later catalog updates apply as
	 * playback reaches them. The picture holds until the new position replaces it, and a paused player
	 * paints that picture and waits. Each call supersedes the last.
	 *
	 * With an `archive`, a time past the live broadcast's max age plays from the archive instead. Both
	 * broadcasts' `sync.clock` line their timelines up, which are taken as one if either has none, so
	 * `sync.now()` reports the archive's own timeline while it plays; see `out.broadcast`. A later seek
	 * the live broadcast still holds moves back to it, as does reaching the archive's end. While either
	 * is looked up, `sync.now()` is undefined.
	 *
	 * Switch `mode` back to `"live"` to
	 * rejoin the live edge, which needs `mode` passed as a signal the caller can write.
	 */
	seek(timestamp: Duration | Wall): void {
		this.#rewind.seek(timestamp);
	}

	/** Release all subscriptions and media resources. */
	close(): void {
		this.#signals.close();
	}
}
