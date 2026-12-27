import { Duration, type Wall } from "@moq/clock";
import type { Echo } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Rewind } from "./archive.ts";
import * as Audio from "./audio/index.ts";
import { Broadcast, type CatalogFormat } from "./broadcast.ts";
import { collect, type Feedback } from "./feedback.ts";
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
		/** Stereo position from -1 (left) to 1 (right). `undefined` bypasses the panner. */
		pan?: Getter<number | undefined>;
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
	get text(): Text.Source {
		this.#text ??= this.#own(new Text.Source({ broadcast: this.#playing, target: this.in.text.target }));
		return this.#text;
	}
	/** Video decoder; `video.source` selects its rendition. */
	get video(): Video.Decoder {
		if (this.#video) return this.#video;
		const source = this.#own(
			new Video.Source({
				broadcast: this.#playing,
				target: this.in.video.target,
				rate: this.#videoRate,
			}),
		);
		this.#video = this.#own(
			new Video.Decoder({
				source,
				sync: this.sync,
				enabled: this.#videoEnabled,
				priority: this.in.video.priority,
			}),
		);
		this.feedbackSources.unshift(this.#video);
		return this.#video;
	}
	/** Audio decoder; `audio.source` selects its rendition. */
	readonly audio: Audio.Decoder;
	/** Canvas video output. */
	get renderer(): Video.Renderer {
		this.#renderer ??= this.#own(
			new Video.Renderer({
				decoder: this.video,
				canvas: this.in.video.canvas,
				visible: this.in.video.visible,
				backend: this.in.video.backend,
			}),
		);
		return this.#renderer;
	}
	/** Speaker audio output. */
	readonly emitter: Audio.Emitter;
	/** Caption overlay output. */
	get textRenderer(): Text.Renderer {
		this.#textRenderer ??= this.#own(
			new Text.Renderer({
				source: this.text,
				sync: this.sync,
				container: this.in.text.container,
				enabled: this.#captionsEnabled,
			}),
		);
		return this.#textRenderer;
	}
	/** The derived outputs, read-only. */
	readonly out: Readonlys<PlayerOutput>;

	/** The decoders that have started, shared with the element's echo reporter. @internal */
	readonly feedbackSources: Feedback[] = [];

	#videoEnabled = new Signal(false);
	#videoRate = new Signal<number | undefined>(undefined);
	#audioEnabled = new Signal(false);
	#captionsEnabled = new Signal(false);
	#tail = new Signal(false);
	#starved = new Signal(false);
	// Whether media being played reached its end and none of it is left, unlike a tail that is only paused
	// by hiding or muting.
	#ended = new Signal(false);
	#video?: Video.Decoder;
	#renderer?: Video.Renderer;
	#text?: Text.Source;
	#textRenderer?: Text.Renderer;
	#playing: Getter<Broadcast>;
	#archived = new Signal<Broadcast | undefined>(undefined);
	#rewind?: Rewind;
	#pending = new Signal<{ name: Path.Valid; seek?: { target: Duration | Wall; from: Duration } } | undefined>(
		undefined,
	);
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
				pan: getter<number | undefined>(props.audio?.pan),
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

		this.sync = this.#own(
			new Sync({ mode, delay: this.in.delay, lookahead: this.in.lookahead, stretch: this.in.stretch }),
		);

		// The unused broadcast follows its latest catalog, without holding the clock or the tail.
		const archived = new Derived([mode, this.#archived], (mode, archive) => (mode === "dvr" ? archive : undefined));
		this.broadcast = this.#own(
			new Broadcast({
				...this.in,
				starved: this.#starved,
				tail: new Derived([archived, this.#tail], (archive, tail) => !archive && tail),
				sync: new Derived([archived], (archive) => (archive ? undefined : this.sync)),
			}),
		);
		const playing = new Derived([archived], (archive) => archive ?? this.broadcast);
		this.#playing = playing;

		// A duration on the live broadcast needs no lookup. Only load archive support for a
		// wall-clock seek, a seek with an archive, or a resume that may have aged out.
		this.#signals.run((effect) => {
			const pending = effect.get(this.#pending);
			if (!pending) return;
			if (effect.get(mode) !== "dvr" || effect.get(this.in.name) !== pending.name) {
				this.#pending.set(undefined);
				if (pending.seek && mode.peek() === "dvr") this.sync.seek(Duration.ZERO);
				return;
			}
			effect.spawn(async () => {
				const module = await effect.race([import("./archive.ts")]).catch((error) => {
					if (!effect.abort.aborted && pending === this.#pending.peek()) {
						console.error("Failed to load DVR support", error);
						this.#pending.set(undefined);
						if (pending.seek && mode.peek() === "dvr") this.sync.seek(pending.seek.from);
					}
				});
				if (
					!module ||
					effect.abort.aborted ||
					pending !== this.#pending.peek() ||
					mode.peek() !== "dvr" ||
					this.in.name.peek() !== pending.name
				)
					return;
				this.#pending.set(undefined);
				const rewind = new module.Rewind(
					{
						...this.in,
						mode,
						archive,
						archived: this.#archived,
						tail: this.#tail,
						sync: this.sync,
						starved: this.#starved,
						media: { video: this.#videoEnabled, audio: this.#audioEnabled },
						ended: this.#ended,
					},
					(props) => new Broadcast(props),
				);
				this.#rewind = rewind;
				this.#signals.cleanup(() => rewind.close());
				if (pending.seek) rewind.seek(pending.seek.target, pending.seek.from);
				else rewind.resume();
			});
		});

		const audioSource = this.#own(new Audio.Source({ broadcast: playing, target: this.in.audio.target }));

		this.#signals.run((effect) => {
			const paused = effect.get(mode) === "dvr" && effect.get(this.in.paused);
			const resumed = !paused && this.sync.paused.peek() !== undefined;
			this.sync.pause(paused);
			if (!resumed || mode.peek() !== "dvr" || archive.peek() === undefined) return;
			if (this.#rewind) this.#rewind.resume();
			else if (!this.#pending.peek()) this.#pending.set({ name: this.in.name.peek() });
		});
		const identity = this.#signals.computed((effect) => effect.get(effect.get(playing).out.active)?.closed);
		this.#signals.run((effect) => {
			if (effect.get(mode) === "dvr" && effect.get(identity)) this.sync.reset();
		});

		this.audio = this.#own(
			new Audio.Decoder({
				source: audioSource,
				sync: this.sync,
				enabled: this.#audioEnabled,
				priority: this.in.audio.priority,
			}),
		);
		this.feedbackSources.push(this.audio);

		this.emitter = this.#own(
			new Audio.Emitter({
				decoder: this.audio,
				volume: this.in.audio.volume,
				muted: this.in.audio.muted,
				pan: this.in.audio.pan,
				paused: this.in.paused,
			}),
		);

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
			return video ? (effect.get(this.video.source.out.ceiling) ?? 0) + audio : audio;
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
			const broadcast = effect.get(playing);
			const read = effect.get(broadcast.snapshot);
			if (read === undefined) return;
			// Even a hidden video rendition can hold a session for later. Without a video
			// section there is nothing to probe, so this snapshot is already judged.
			const video = effect.get(broadcast.out.catalog)?.video
				? effect.get(this.video.exhausted)
				: { snapshot: read, finished: false };
			const judged = [
				{ enabled: effect.get(this.#videoEnabled), exhausted: video },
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
			const video = effect.get(this.#videoEnabled) && effect.get(this.video.source.out.config) !== undefined;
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
			if (effect.get(this.in.text.target) !== undefined && effect.get(this.in.text.container))
				void this.textRenderer;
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
			const policy = effect.get(this.in.video.visible);
			const canvas = effect.get(this.in.video.canvas);
			const renderer = canvas ? this.renderer : undefined;
			// An always-visible decoder is already running when its first canvas arrives.
			const visible = policy === "always" || (!!renderer && effect.get(renderer.out.visible));
			const enabled = effect.get(this.in.enabled);
			const paused = enabled && effect.get(mode) === "live" && effect.get(this.in.paused);
			// A custom compositor has no canvas paint to wait for. Its stream starts with
			// the first paced picture, which can come after the built-in startup poster.
			const ready =
				paused && visible && (renderer ? !!effect.get(renderer.painted) : effect.get(this.video.out.paced));
			if (enabled && visible) void this.video;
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
		return collect(this.feedbackSources, this.#playing.peek().in.name.peek());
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
		if (this.#rewind) {
			this.#rewind.seek(timestamp);
			return;
		}
		if (this.sync.mode.peek() !== "dvr") throw new Error("seeking requires DVR mode");
		if (Duration.is(timestamp) && this.in.archive?.peek() === undefined) {
			this.#pending.set(undefined);
			this.sync.seek(timestamp);
			return;
		}
		const from = this.#pending.peek()?.seek?.from ?? this.sync.now() ?? this.sync.origin.peek().start;
		this.sync.hold();
		this.#pending.set({ name: this.in.name.peek(), seek: { target: timestamp, from } }, true);
	}

	#own<T extends { close(): void }>(resource: T): T {
		this.#signals.cleanup(() => resource.close());
		return resource;
	}

	/** Release all subscriptions and media resources. */
	close(): void {
		this.#signals.close();
	}
}
