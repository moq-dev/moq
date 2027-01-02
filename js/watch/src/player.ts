import { Duration, now, type Wall } from "@moq/clock";
import type { Echo } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import {
	Derived,
	Effect,
	type Getter,
	type GetterInit,
	getter,
	type Readonlys,
	Signal,
	type SignalInputs,
} from "@moq/signals";
import { Rewind } from "./archive.ts";
import * as Audio from "./audio/index.ts";
import type { Broadcast, BroadcastReader, CatalogFormat } from "./broadcast.ts";
import { type Edge, watchEdge } from "./edge.ts";
import { collect } from "./feedback.ts";
import { hasTail, videoEnabled } from "./flow.ts";
import { type FromBroadcast, type FromConnection, type FromOrigin, resolveFrom, type Viewers } from "./from.ts";
import { observeQuality, type PlayerQuality } from "./quality.ts";
import { observeState, type PlayerState } from "./state.ts";
import { checkSpeed, type Delay, type Mode, STRETCH, Sync, validateDelay, WHOLE_GROUP_SPEED } from "./sync.ts";
import * as Text from "./text/index.ts";
import * as Thumbnail from "./thumbnail.ts";
import type { Timeline } from "./timeline.ts";
import * as Video from "./video/index.ts";
import { Skimmer } from "./video/skim.ts";
import { holdViewer } from "./viewer.ts";
import { Tracker } from "./window.ts";

/** Where a player reads from, whichever source it was given. */
export type PlayerInput = {
	/** The connection given to play over. */
	connection: Getter<Moq.Connection | undefined>;
	/** The origin that supplies the broadcast by name: the connection's, or the one given. */
	origin: Getter<Moq.Origin.Reader | undefined>;
	/** The broadcast given to play, or undefined when it is resolved by name. */
	broadcast: Getter<Moq.Broadcast.Consumer | undefined>;
	/** Where the player claims its slice of the receive estimate: the connection's, or the ones given. */
	viewers: Getter<Viewers | undefined>;
	/** Shared live playhead, aligned through each broadcast's catalog `sync.clock`. */
	timeline: Getter<Timeline | undefined>;
};

/** The player's writable settings: set one any time, or pass a Signal to share it. */
export type PlayerControls = {
	/** Broadcast path relative to the origin. Unused when playing a broadcast you hold. */
	name: Signal<Moq.Path.Valid>;
	/** Whether the pipeline may subscribe. */
	enabled: Signal<boolean>;
	/**
	 * Follow the broadcast's announcements, waiting for one before subscribing. Unused when playing a
	 * broadcast you hold.
	 */
	follow: Signal<boolean>;
	/** Catalog format override, or automatic detection when absent. */
	catalogFormat: Signal<CatalogFormat | undefined>;
	/** Manual catalog. Use `catalog.set(parsed, true)` to notify even when only skipped entries change. */
	catalog: Signal<Catalog.Root | undefined>;
	/** Pause media and captions. */
	paused: Signal<boolean>;
	/** Start at the live edge (default) or the oldest retained media on timed tracks. */
	mode: Signal<Mode>;
	/**
	 * How fast DVR playback advances, positive and finite (default: 1). Live playback ignores it.
	 *
	 * Audio stops at any speed but 1. Video plays whole up to 4x, on a lighter rendition when the link
	 * or decoder can't keep up; past that, or when no rendition can, it shows the catalog's thumbnail
	 * stills along the playhead, or a keyframe of the smallest rendition where no still covers it.
	 * Faster playback that catches up with the live edge or the end plays on at 1 until this changes,
	 * or a seek, mode change or another broadcast moves the playhead.
	 */
	speed: Signal<number>;
	/**
	 * Path of a broadcast holding this one's history past the live broadcast's max age, relative to the
	 * origin. DVR playback reads it for the times the live broadcast's cache let go of. Unused when
	 * playing a broadcast you hold.
	 */
	archive: Signal<Moq.Path.Valid | undefined>;
	/** Playback distance from the live edge. */
	delay: Signal<Delay>;
	/** Future-dated media held beyond the live edge. */
	lookahead: Signal<Duration>;
	/** How far audio may trail the clock before it skips onto it; zero turns the time stretch off. */
	stretch: Signal<Duration>;
	/** Video rendition and canvas output. */
	video: Readonly<PlayerVideo>;
	/** Audio rendition and speaker output. */
	audio: Readonly<PlayerAudio>;
	/** The claim this player holds on its connection's receive estimate. */
	viewer: Readonly<PlayerViewer>;
	/** Caption track and overlay. */
	text: Readonly<PlayerText>;
};

/** {@link PlayerControls.video}. */
export type PlayerVideo = {
	/** Desired video rendition or quality limits. */
	target: Signal<Video.Target | undefined>;
	/** Canvas to paint video into. */
	canvas: Signal<Video.Canvas | undefined>;
	/** Canvas visibility policy for video downloads. */
	visible: Signal<Video.Visible>;
	/** Which graphics API paints the canvas. */
	backend: Signal<Video.Backend>;
	/**
	 * Delivery priority of the video track against the connection's other subscriptions, in
	 * `-128..=127` with higher sent first.
	 */
	priority: Signal<number>;
};

/** {@link PlayerControls.audio}. */
export type PlayerAudio = {
	/** Desired audio rendition, or automatic selection when absent. */
	target: Signal<Audio.Target | undefined>;
	/** Speaker volume from zero to one. */
	volume: Signal<number>;
	/** Silence audio and stop its download. */
	muted: Signal<boolean>;
	/** Stereo position from `-1` (left) to `1` (right); undefined plays the source's own channels. */
	pan: Signal<number | undefined>;
	/**
	 * Delivery priority of the audio track against the connection's other subscriptions, in
	 * `-128..=127` with higher sent first.
	 */
	priority: Signal<number>;
};

/**
 * {@link PlayerControls.viewer}: the claim held while the player downloads. Video selects from the
 * claim's grant less the audio it covers, so without a claim it ranks alone.
 */
export type PlayerViewer = {
	/**
	 * The ceiling in bits per second, or absent to follow the catalog: the receive rate that
	 * selects the best enabled video rendition, plus the selected audio rendition's bitrate.
	 * Either applies only while something downloads, and `0` claims nothing.
	 */
	max: Signal<number | undefined>;
};

/** {@link PlayerControls.text}. */
export type PlayerText = {
	/** Selected caption track, or undefined for off. */
	target: Signal<string | undefined>;
	/** Container to render captions into. */
	container: Signal<HTMLElement | undefined>;
};

/**
 * A player's settings as it is constructed; omitted ones use the element's defaults. The settings of
 * each media kind nest under its own key.
 */
export type PlayerSettings = SignalInputs<Omit<PlayerControls, "video" | "audio" | "viewer" | "text">> & {
	[K in "video" | "audio" | "viewer" | "text"]?: SignalInputs<PlayerControls[K]>;
} & {
	/** Link players by passing the same timeline to each. Omit it to play independently. */
	timeline?: GetterInit<Timeline | undefined>;
};

/** Constructor options for {@link Player}: one source, and its settings. */
export type PlayerProps =
	| (FromConnection & {
			/** A connection supplies its own viewers. */
			viewers?: never;
	  } & PlayerSettings)
	| (FromOrigin & {
			/** The viewers of the connection feeding the origin, to claim from. */
			viewers?: GetterInit<Viewers | undefined>;
	  } & PlayerSettings)
	| (FromBroadcast & {
			/** The viewers of the connection the broadcast came over, to claim from. */
			viewers?: GetterInit<Viewers | undefined>;
			/** The broadcast's own path names it. */
			name?: never;
			/** The broadcast is already resolved. */
			follow?: never;
			/** An archive is named in an origin. */
			archive?: never;
	  } & Omit<PlayerSettings, "name" | "follow" | "archive">);

/** Signals the player derives. */
export type PlayerOutput = {
	/**
	 * The viewer claim's grant in bits per second: this player's slice of the connection's receive
	 * estimate, which video selects from after the audio it covers. Undefined without a claim or an
	 * estimate.
	 */
	grant: Getter<number | undefined>;
	/** The broadcast being played: {@link Player.broadcast}, or the archive once DVR playback reads it. */
	broadcast: Getter<BroadcastReader>;
	/**
	 * What the player is doing, as one plain value that survives `JSON.stringify` and `postMessage`:
	 * enough to draw a player's whole status from. The component signals carry the detail behind it.
	 */
	state: Getter<PlayerState>;
	/** A demand-driven, plain snapshot of playback quality and viewer health. */
	quality: Getter<PlayerQuality>;
};

export type { PlayerSecondaryError, PlayerState } from "./state.ts";

// The live edge or end playback caught up with: the speed asked for then, and the timeline it played.
type Caught = { speed: number; origin: number };

/**
 * Owns the broadcast, synchronized media pipelines, and their download policy.
 *
 * It plays over a `connection`, which also supplies its bandwidth claim, or from an `origin` or a
 * `broadcast` of your own. Every setting is a Signal under `controls`.
 *
 * @example
 * ```ts
 * import { Player } from "@moq/watch";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection, canvas: HTMLCanvasElement;
 * const player = new Player({ connection, name: Path.from("alice.hang"), video: { canvas } });
 * player.controls.audio.muted.set(true);
 * // Call player.close() when playback ends.
 * ```
 */
export class Player {
	/** Where it plays from, read-only. */
	readonly in: Readonlys<PlayerInput>;
	/** The settings: write one any time. A Signal passed in is the one held here. */
	readonly controls: Readonly<PlayerControls>;
	/**
	 * The live broadcast's subscription and effective catalog. Playback may read the archive instead;
	 * see `out.broadcast`.
	 */
	readonly broadcast: Broadcast;
	/** This player's audio, video, and caption clock, which links to the `timeline` input when set. */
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

	// Whether to show video, which skimming does without downloading it whole.
	#videoWanted = new Signal(false);
	#videoTarget = new Signal<Video.Target | undefined>(undefined);
	#videoRate = new Signal<number | undefined>(undefined);
	#audioEnabled = new Signal(false);
	#speed = new Signal(1);
	#caught = new Signal<Caught | undefined>(undefined);
	#skimming = new Signal(false);
	// Whether media is left past the playhead while a speed other than 1 leaves some of it undownloaded.
	#rest = new Signal<"ahead" | "over" | undefined>(undefined);
	#videoEnabled = new Derived([this.#videoWanted, this.#skimming], (wanted, skimming) => wanted && !skimming);
	#captionsEnabled = new Signal(false);
	#tail = new Signal(false);
	#starved = new Signal(false);
	// Whether media being played reached its end and none of it is left, unlike a tail that is only paused
	// by hiding or muting.
	#ended = new Signal(false);
	// Where playback is among the renditions' presentation windows.
	#windows = new Tracker();
	#rewind: Rewind;
	#signals: Effect;

	constructor(props: PlayerProps) {
		const { held, ...source } = resolveFrom(props);
		this.in = { ...source, timeline: getter(props.timeline) };
		const delay = Signal.from(props.delay ?? "auto");
		validateDelay(delay.peek());
		const speed = Signal.from(props.speed ?? 1);
		checkSpeed(speed.peek());
		const controls: PlayerControls = {
			name: Signal.from(props.name ?? Path.empty()),
			enabled: Signal.from(props.enabled ?? true),
			follow: Signal.from(props.follow ?? true),
			catalogFormat: Signal.from(props.catalogFormat),
			catalog: Signal.from(props.catalog),
			paused: Signal.from(props.paused ?? false),
			mode: Signal.from(props.mode ?? "live"),
			speed,
			archive: Signal.from(props.archive),
			delay,
			lookahead: Signal.from(props.lookahead ?? Duration.ZERO),
			stretch: Signal.from(props.stretch ?? STRETCH),
			video: {
				target: Signal.from(props.video?.target),
				canvas: Signal.from(props.video?.canvas),
				visible: Signal.from(props.video?.visible ?? "20%"),
				backend: Signal.from(props.video?.backend ?? "auto"),
				priority: Signal.from(props.video?.priority ?? Catalog.PRIORITY.video),
			},
			audio: {
				target: Signal.from(props.audio?.target),
				volume: Signal.from(props.audio?.volume ?? 0.5),
				muted: Signal.from(props.audio?.muted ?? false),
				pan: Signal.from(props.audio?.pan),
				priority: Signal.from(props.audio?.priority ?? Catalog.PRIORITY.audio),
			},
			viewer: { max: Signal.from(props.viewer?.max) },
			text: {
				target: Signal.from(props.text?.target),
				container: Signal.from(props.text?.container),
			},
		};
		this.controls = controls;
		const { name, enabled, follow, catalogFormat, catalog, paused, mode, archive } = controls;
		// Nothing to close when the props are refused above.
		this.#signals = new Effect();

		this.sync = new Sync({
			mode,
			speed: this.#speed,
			delay: controls.delay,
			lookahead: controls.lookahead,
			stretch: controls.stretch,
			timeline: this.in.timeline,
			// The live root catalog places every rendition, including those from includes.
			// Distinguish a known missing clock from a catalog still on the way.
			clock: this.#signals.computed((effect) => {
				const catalog = effect.get(this.broadcast.out.catalog);
				return catalog === undefined ? undefined : (catalog.sync?.clock ?? null);
			}),
		});
		this.#signals.cleanup(() => this.sync.close());
		this.#signals.run((effect) => {
			const requested = checkSpeed(effect.get(speed));
			const caught = effect.get(this.#caught);
			const dvr = effect.get(mode) === "dvr";
			const held = caught?.speed === requested && caught.origin === effect.get(this.sync.origin).id;
			if (!held) this.#caught.set(undefined);
			this.#speed.set(dvr && !held ? requested : 1);
		});

		this.#rewind = new Rewind({
			origin: source.origin,
			broadcast: held ? source.broadcast : undefined,
			settings: { name, enabled, follow, catalogFormat, catalog },
			mode,
			// Only the broadcast the caller holds is reachable.
			archive: held ? new Signal(undefined) : archive,
			tail: this.#tail,
			sync: this.sync,
			starved: this.#starved,
			media: { video: this.#videoWanted, audio: this.#audioEnabled, audioTarget: controls.audio.target },
			ended: this.#ended,
		});
		this.#signals.cleanup(() => this.#rewind.close());
		this.broadcast = this.#rewind.live;
		const playing = this.#rewind.playing;

		this.#videoTarget.set(controls.video.target.peek());
		const videoSource = new Video.Source({
			broadcast: playing,
			target: this.#videoTarget,
			playhead: this.#windows.playhead,
			rate: this.#videoRate,
		});
		const audioSource = new Audio.Source({
			broadcast: playing,
			target: controls.audio.target,
			playhead: this.#windows.playhead,
		});
		this.#signals.cleanup(() => {
			videoSource.close();
			audioSource.close();
		});

		this.text = new Text.Source({ broadcast: playing, target: controls.text.target });
		this.#signals.cleanup(() => this.text.close());
		this.#signals.run((effect) => {
			const active = effect.get(effect.get(playing).out.active);
			this.#windows.run(effect, this.sync, active?.identity ?? active?.closed, [
				effect.get(videoSource.out.available),
				effect.get(audioSource.out.available),
			]);
		});

		this.#signals.run((effect) => {
			const parked = effect.get(mode) === "dvr" && effect.get(paused);
			const resumed = !parked && this.sync.paused.peek() !== undefined;
			this.sync.pause(parked);
			if (resumed) this.#rewind.resume();
		});
		const identity = this.#signals.computed((effect) => {
			const active = effect.get(effect.get(playing).out.active);
			return active?.identity ?? active?.closed;
		});
		let dvrIdentity: unknown;
		this.#signals.run((effect) => {
			if (effect.get(mode) !== "dvr") {
				dvrIdentity = undefined;
				return;
			}
			const current = effect.get(identity);
			if (!current || dvrIdentity === current) return;
			dvrIdentity = current;
			this.sync.reset();
			this.#caught.set(undefined);
		});

		this.video = new Video.Decoder({
			source: videoSource,
			sync: this.sync,
			enabled: this.#videoEnabled,
			priority: controls.video.priority,
		});
		this.audio = new Audio.Decoder({
			source: audioSource,
			sync: this.sync,
			enabled: this.#audioEnabled,
			priority: controls.audio.priority,
		});
		this.#signals.cleanup(() => {
			this.video.close();
			this.audio.close();
		});

		this.#signals.run((effect) => this.#runEdge(effect, effect.get(playing), videoSource, audioSource));

		// Video that can't keep up with a fast playhead gives way to a smaller rendition, then to skimming.
		const strain = this.#signals.computed((effect) => {
			const strained = effect.get(this.video.strained);
			if (strained === undefined) return undefined;
			// A later catalog may not offer it any more.
			if (!Object.hasOwn(effect.get(videoSource.out.available), strained)) return undefined;
			return { pixels: videoSource.under(effect, strained, effect.get(controls.video.target)) };
		});
		this.#signals.run((effect) => {
			const target = effect.get(controls.video.target);
			const pixels = effect.get(strain)?.pixels;
			this.#videoTarget.set(
				pixels === undefined ? target : { ...target, pixels: Math.min(target?.pixels ?? pixels, pixels) },
				// The caller may have changed the same object in place.
				true,
			);
		});

		const stills = new Thumbnail.Source({ broadcast: playing, target: this.video.out.display });
		this.#signals.cleanup(() => stills.close());
		this.#signals.run((effect) => {
			const strained = effect.get(strain);
			const fast =
				effect.get(this.#speed) > WHOLE_GROUP_SPEED ||
				(strained !== undefined && strained.pixels === undefined);
			// Playback starts, and restarts after a seek, on video, which anchors the clock.
			const skimming =
				fast &&
				effect.get(this.sync.mode) === "dvr" &&
				effect.get(this.sync.anchored) &&
				effect.get(this.#videoWanted) &&
				(effect.get(stills.out.track) !== undefined || effect.get(videoSource.lightest) !== undefined);
			this.#skimming.set(skimming);
		});
		const skimmer = new Skimmer({
			source: videoSource,
			stills,
			sync: this.sync,
			decoder: this.video,
			enabled: this.#skimming,
			priority: controls.video.priority,
		});
		this.#signals.cleanup(() => skimmer.close());

		this.emitter = new Audio.Emitter({
			decoder: this.audio,
			volume: controls.audio.volume,
			// What the ring still holds when the speed leaves 1 would chase a playhead it can't follow.
			muted: new Derived([controls.audio.muted, this.#speed], (muted, speed) => muted || speed !== 1),
			pan: controls.audio.pan,
			paused,
		});
		this.renderer = new Video.Renderer({
			decoder: this.video,
			canvas: controls.video.canvas,
			visible: controls.video.visible,
			backend: controls.video.backend,
		});
		this.#signals.cleanup(() => {
			this.emitter.close();
			this.renderer.close();
		});

		this.textRenderer = new Text.Renderer({
			source: this.text,
			sync: this.sync,
			container: controls.text.container,
			enabled: this.#captionsEnabled,
		});
		this.#signals.cleanup(() => this.textRenderer.close());

		// Claim only for the media being downloaded, so a hidden or muted player asks for less.
		const audioBitrate = this.#signals.computed((effect) =>
			effect.get(this.#audioEnabled) && !effect.get(this.audio.out.error)
				? (effect.get(audioSource.out.config)?.bitrate ?? 0)
				: 0,
		);
		// How many times over each second downloads the media's rate.
		const pace = this.#signals.computed((effect) =>
			Math.min(Math.max(effect.get(this.#speed), 1), WHOLE_GROUP_SPEED),
		);
		const max = this.#signals.computed((effect) => {
			// A skim returns to video, so it keeps the claim rather than probing its way back up.
			const video = effect.get(this.#videoWanted);
			if (!video && !effect.get(this.#audioEnabled)) return 0;
			const override = effect.get(controls.viewer.max);
			if (override !== undefined) return override;
			const audio = effect.get(audioBitrate) ?? 0;
			return video ? (effect.get(videoSource.out.ceiling) ?? 0) * (effect.get(pace) ?? 1) + audio : audio;
		});
		const grant = holdViewer(this.#signals, source.viewers, max);
		const { video, audio, renderer } = this;
		let qualityBroadcast = playing.peek().out.active.peek();
		const qualityStarted = new Signal<ReturnType<typeof now> | undefined>(undefined);
		const qualityFirst = new Signal<ReturnType<typeof now> | undefined>(undefined);
		let qualityStartFrame: object | undefined;
		const state = observeState(this.#signals, {
			video,
			audio,
			renderer,
			controls,
			connection: source.connection,
			broadcast: playing,
		});
		this.#signals.run((effect) => {
			const enabled = effect.get(controls.enabled);
			const paused = effect.get(controls.paused);
			const connection = effect.get(source.connection);
			// A connection with nothing to dial leaves the player idle, which is no part of startup.
			const undialed =
				connection !== undefined &&
				(effect.get(connection.url) === undefined ||
					!effect.get(connection.enabled) ||
					effect.get(connection.closed) !== undefined);
			if (!enabled || paused || undialed) {
				qualityStarted.set(undefined);
				qualityFirst.set(undefined);
				qualityStartFrame = undefined;
				return;
			}
			const active = effect.get(effect.get(playing).out.active);
			if (active !== qualityBroadcast) {
				const previous = qualityBroadcast;
				qualityBroadcast = active;
				if (previous !== undefined) {
					qualityStarted.set(active === undefined ? undefined : now());
					qualityStartFrame = effect.get(renderer.painted);
				}
				qualityFirst.set(undefined);
			}
			if (qualityStarted.peek() === undefined) {
				qualityStarted.set(now());
				qualityStartFrame = effect.get(renderer.painted);
			}
			if (active === undefined) return;
			if (qualityFirst.peek() !== undefined) return;
			const playback = effect.get(state);
			if (playback.kind !== "playing" && playback.kind !== "buffering") return;
			const audioTimestamp = effect.get(audio.out.timestamp);
			const audible =
				audioTimestamp !== undefined &&
				!effect.get(audio.out.blocked) &&
				!effect.get(audio.out.stalled) &&
				!playback.audioBlocked;
			const frame = effect.get(renderer.painted);
			const painted = !playback.videoHidden && frame !== undefined && frame !== qualityStartFrame;
			const videoConfigured = effect.get(video.source.out.config) !== undefined;
			const catalog = effect.get(effect.get(playing).out.catalog);
			const hasVideo = videoConfigured || catalog?.video !== undefined;
			const primaryVideo = effect.get(this.#videoWanted) && hasVideo && !playback.videoHidden;
			const audioCanStart = catalog !== undefined && !primaryVideo && audible;
			if (qualityFirst.peek() === undefined && (painted || audioCanStart)) qualityFirst.set(now());
		});
		const quality = observeQuality(this.#signals, {
			started: qualityStarted,
			first: qualityFirst,
			state,
			grant,
			connection: source.connection,
			broadcast: playing,
			sync: this.sync,
			video: this.video,
			audio: this.audio,
			renderer: this.renderer,
		});
		this.out = { grant, broadcast: playing, state, quality };

		// Video spends what the grant leaves after the audio it covers. A grant that excludes video,
		// while video isn't downloading, says nothing about it, so selection holds its last rate.
		this.#signals.run((effect) => {
			const rate = effect.get(this.#videoWanted) ? effect.get(grant) : undefined;
			effect.set(
				this.#videoRate,
				rate === undefined
					? undefined
					: Math.max(0, rate - (effect.get(audioBitrate) ?? 0)) / (effect.get(pace) ?? 1),
			);
		});

		// Whether audio starts history's clock at a speed it is otherwise off at: there is no video to, or
		// what there is ended before the origin.
		const opens = (effect: Effect) => {
			if (effect.get(mode) !== "dvr" || !effect.get(enabled) || effect.get(controls.audio.muted)) return false;
			if (effect.get(this.sync.anchored) || effect.get(audioSource.out.track) === undefined) return false;
			if (!effect.get(this.#videoEnabled) || effect.get(videoSource.out.track) === undefined) return true;
			const exhausted = effect.get(this.video.exhausted);
			return !!exhausted?.finished && exhausted.snapshot === effect.get(effect.get(playing).snapshot);
		};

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
				{
					enabled: effect.get(this.#audioEnabled) || opens(effect),
					exhausted: effect.get(this.audio.exhausted),
				},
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
			// Another speed than 1 plays silently past audio, and skims past video, that is still to come.
			const rest = effect.get(this.#rest);
			const tail =
				effect.get(this.#skimming) ||
				rest === "ahead" ||
				hasTail(video && !effect.get(this.video.out.ended), audio && !effect.get(this.audio.out.ended));
			this.#tail.set(tail);
			this.#ended.set((video || audio || rest === "over") && !tail);
		});

		this.#signals.run((effect) => {
			this.#captionsEnabled.set(effect.get(enabled) && (effect.get(mode) === "dvr" || !effect.get(paused)));
		});
		this.#signals.run((effect) => {
			// Pausing history parks the ring and the subscriptions at the same playhead.
			const audio =
				effect.get(mode) === "dvr"
					? (!effect.get(controls.audio.muted) && effect.get(this.#speed) === 1) || opens(effect)
					: effect.get(this.emitter.out.enabled);
			this.#audioEnabled.set(effect.get(enabled) && audio);
		});
		this.#signals.run((effect) => {
			const visible = effect.get(this.renderer.out.visible);
			const active = effect.get(enabled);
			const frozen = active && effect.get(mode) === "live" && effect.get(paused);
			// A custom compositor has no canvas paint to wait for. Its stream starts with
			// the first paced picture, which can come after the built-in startup poster.
			const ready =
				frozen &&
				visible &&
				(effect.get(controls.video.canvas)
					? !!effect.get(this.renderer.painted)
					: effect.get(this.video.out.paced));
			this.#videoWanted.set(videoEnabled(active, visible, frozen, ready));
		});
	}

	// Follow where the media being played ends while history plays at another speed than 1, which stops
	// some of its downloads. A faster playhead plays on at normal speed once it catches up with the media
	// still being published, staying as far behind it as live playback would, or with the end.
	#runEdge(effect: Effect, playing: BroadcastReader, video: Video.Source, audio: Audio.Source): void {
		const speed = effect.get(this.#speed);
		if (speed === 1 || !effect.get(this.sync.anchored)) return;
		const origin = effect.get(this.sync.origin).id;
		const wanted = {
			video: effect.get(this.#videoWanted),
			audio: effect.get(this.controls.enabled) && !effect.get(this.controls.audio.muted),
		};
		const follow = (id: string | undefined, config: Catalog.VideoConfig | Catalog.AudioConfig | undefined) => {
			const active = config && playing.relativeBroadcast(effect, config.broadcast);
			if (id === undefined || !active) return [];
			const edge = new Signal<Edge>({ final: false });
			watchEdge(effect, active.meta(Catalog.track(config, id)), this.controls.video.priority.peek(), edge);
			return [edge];
		};
		// Hidden and muted media still paces the playhead, though nothing of it is left to play.
		const every = !wanted.video && !wanted.audio;
		const edges = [
			...(wanted.video || every ? follow(effect.get(video.out.track), effect.get(video.out.config)) : []),
			...(wanted.audio || every ? follow(effect.get(audio.out.track), effect.get(audio.out.config)) : []),
		];
		if (edges.length === 0) return;
		if (!every) effect.set(this.#rest, "ahead", undefined);

		// The furthest any of it reaches, since one kind can stop while another plays on. It is only the
		// end once no later catalog can name more.
		const reach = (): { at: Duration; final: boolean } | undefined => {
			const known = edges.map((edge) => edge.peek());
			const at = known.reduce<Duration | undefined>(
				(far, { at }) => (far && at ? far.max(at) : (far ?? at)),
				undefined,
			);
			const final = known.every((edge) => edge.final);
			// One that finished says nothing of how far another still goes.
			const open = known.some((edge) => !edge.final && edge.at);
			if (at === undefined || (final ? !playing.settled.peek() : !open)) return undefined;
			return { at, final };
		};
		const signal = effect.abort;
		effect.spawn(async () => {
			while (!signal.aborted) {
				const known = reach();
				// Slower playback never gains on the publisher.
				if (!known || (speed < 1 && !known.final)) {
					await effect.race([Signal.race(playing.settled, ...edges)]);
					continue;
				}
				const at = known.final ? known.at : known.at.saturatingSub(this.sync.out.delay.peek());
				if (!(await this.sync.waitForWindow(at, signal))) return;
				// The publisher moved on meanwhile.
				const latest = reach();
				if (!latest || latest.at.gt(known.at) || latest.final !== known.final) continue;
				if (known.final && !every) this.#rest.set("over");
				if (speed < 1) return;
				// The playhead overran it while the publisher stalled, or before it was known.
				this.sync.clamp(at);
				this.#caught.set({ speed, origin });
				return;
			}
		});
	}

	/**
	 * What this player received and played of each rendition in the catalog of the broadcast being played,
	 * keyed by rendition ID: the cumulative counters its feedback report carries. Parse them with the
	 * connection's transport counters through `Hang.Echo.SnapshotSchema`, and grade two consecutive
	 * snapshots with `Hang.Health.viewer`. For a ready-to-use local snapshot, observe `out.quality`.
	 */
	feedback(): Record<string, Echo.RenditionInput> {
		return collect([this.video, this.audio], this.#rewind.playing.peek().path.peek());
	}

	/**
	 * Interrupt playback, as on a user barge-in: re-anchor the clock and, in live mode, drop all audio
	 * already received. See `Audio.Decoder.reset`.
	 */
	reset(): void {
		this.sync.reset();
		if (this.sync.mode.peek() === "live") this.#windows.interrupt(this.audio.cut());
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
	 * Rejoin the live edge with `controls.mode.set("live")`.
	 */
	seek(timestamp: Duration | Wall): void {
		this.#rewind.seek(timestamp);
	}

	/** Release all subscriptions and media resources. */
	close(): void {
		this.#signals.close();
	}
}
