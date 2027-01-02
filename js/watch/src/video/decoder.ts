import { Distributor, type Fanout, rotateDimensions } from "@moq/browser/video";
import { Duration, type Instant, now, type Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Derived, Effect, type Getter, getter, type Inputs, Once, type Readonlys, Signal } from "@moq/signals";
import type { BroadcastReader } from "../broadcast.ts";
import { resolveContainer } from "../container.ts";
import { arrivedAt, type Counter, type Key, type Received, Tally } from "../feedback.ts";
import { BUFFERING, type Cause, PlaybackHealth, videoBuffering } from "../flow.ts";
import {
	type Exhausted,
	type Failure,
	failureMoved,
	type MediaRead,
	mediaOrder,
	nextMedia,
	resolving,
	subscribeDvr,
	subscribeMedia,
} from "../media.ts";
import type { Sync, Track, TrackDelay } from "../sync.ts";
import { type DecoderConfig, displayAspect, hardwareAcceleration } from "./config.ts";
import { Meter } from "./meter.ts";
import { caughtUp, renditionDelay, switchDelay } from "./playhead.ts";
import { Recovery } from "./recovery.ts";
import type { Source } from "./source.ts";

// How long fast playback has to catch up before it counts as unsustainable.
const SUSTAINED = Duration.secs(1);

// Maximum decoded VideoFrames parked awaiting presentation plus chunks queued in the codec.
// Leaves remaining playout delay or lookahead encoded so a high shared delay (e.g. audio NetEQ +
// device output latency) cannot exhaust hardware WebCodecs surface pools (~8-16 surfaces).
const MAX_DECODED = 4;
// Allow a full delay window of burst headroom at 120 fps. A long GOP may use the full
// two windows even if the current delay is small. Neither limit depends on a keyframe arriving.
const QUEUE_FPS = 120;
const QUEUE_ITEMS = 2 * Container.DELAY_MAX.asSecs() * QUEUE_FPS;
// Catalog.Video.typicalBitrate approaches 15 Mbps for 60 fps H.264. Ten seconds at that
// rate costs 18.75 MB, leaving room for queue metadata and keyframe bursts within 24 MiB.
const QUEUE_BYTES = 24 * 1024 * 1024;
// Payload bytes dominate ordinary frames, but every retained frame also owns queue metadata.
// Charge a fixed overhead so a peer cannot retain an unbounded number of tiny deltas.
const QUEUE_FRAME_OVERHEAD = 1024;

// The startup floor counts received media across holes, without counting the missing spans.
function startupSpan(ranges: Container.BufferedRanges, first: Duration): { start: Duration; end: Duration } {
	let duration = Duration.ZERO;
	for (const range of ranges) duration = duration.add(range.end.saturatingSub(range.start.max(first)));
	return { start: first, end: first.add(duration) };
}

// One timeline: renditions sharing it can be compared by timestamp.
type Stream = {
	broadcast?: BroadcastReader;
	requestedPath?: Moq.Path.Valid;
	requestedOrigin?: Moq.Origin.Reader;
	origin?: number;
	path: Moq.Path.Valid;
	routeIdentity?: Moq.Identity.Valid;
	catalogIdentity?: Moq.Identity.Valid;
	closed?: Moq.Broadcast.Consumer["closed"];
	identity: Moq.Identity.Valid | Moq.Broadcast.Consumer["closed"];
};

function sameStream(a: Stream, b: Stream): boolean {
	return a.path === b.path && a.identity === b.identity && a.origin === b.origin;
}

// The rendition #runPending chose, or the failure that stopped its source until another is selected.
// A selected rendition is pending until it replaces the active one, and stays selected on screen.
type Selection =
	| { kind: "none" }
	| { kind: "selected"; rendition: Rendition }
	| { kind: "failed"; failure: Failure; error: Error; attempt: number };

// What ended a rendition. Any failure of a codec after its first configure is worth another rendition.
// A setup or read one says nothing about whether this browser can decode the media.
type Fault = { kind: "codec" | "read"; error: Error };

// One run of the active rendition's playback. A poster may show while it starts, and only a picture
// that played and then froze is a stall.
// A picture held through the publisher's declared end is no stall either.
type Playback = "starting" | "playing" | "ended" | "stalled";

// A finished track: every frame read, then its last picture due on the clock.
type Finish = "read" | "played";

/** Signals the decoder reads. */
export type DecoderInput = {
	/** Whether to download the video track. Defaults to true; the parent may wire it from the renderer's output. */
	enabled: Getter<boolean>;
	/**
	 * Delivery priority of the video track against the connection's other subscriptions, in
	 * `-128..=127` with higher sent first. Defaults to `Catalog.PRIORITY.video`.
	 */
	priority: Getter<number>;
};

/** Constructor properties for {@link Decoder}. */
export type DecoderProps = Inputs<DecoderInput> & {
	/** Rendition selector supplying encoded video. */
	source: Source;
	/** Shared playback clock. */
	sync: Sync;
};

/** Cumulative video statistics since the decoder started. */
export interface Stats {
	/** Number of decoded frames. */
	frames: number;

	/** Number of encoded bytes received. */
	bytes: number;

	/** Frames that arrived after their playout time. */
	late: number;

	/** Decoder errors, including the ones a restart recovered from, and renditions that failed to read. */
	errors: number;

	/** Times playback stalled: no new picture for half a second once one had played. */
	stalls: number;

	/** Total time spent in finished stalls. */
	stalled: Duration;

	/** The newest received media timestamp and the wall time it arrived. */
	arrival?: {
		/** The newest received media timestamp. */
		timestamp: Duration;
		/** The wall time it arrived. */
		wall: Wall;
	};
}

// The running totals before anything is counted.
const EMPTY: Stats = { frames: 0, bytes: 0, late: 0, errors: 0, stalls: 0, stalled: Duration.ZERO };

/** Signals the decoder derives. */
export type DecoderOutput = {
	/**
	 * Fatal decode failure, cleared when another source is selected. A decoder error only gets here
	 * once a restart failed too and no other rendition is left to try, or the selected one is pinned.
	 */
	error: Getter<Error | undefined>;
	/**
	 * The current frame to render.
	 *
	 * @internal Borrowed by the built-in renderer on the decoding thread.
	 */
	frame: Getter<VideoFrame | undefined>;
	/** @internal A canvas-free player can pause after delivering its first paced picture. */
	paced: Getter<boolean>;

	/**
	 * Whether the current frame weaves two fields, per the rendition that decoded it.
	 *
	 * @internal Feeds the renderer.
	 */
	interlaced: Getter<boolean>;

	/** The timestamp of the current frame. */
	timestamp: Getter<Duration | undefined>;

	/** The display size of the video in pixels, ideally sourced from the catalog. */
	display: Getter<
		| {
				/** The width in pixels. */
				width: number;
				/** The height in pixels. */
				height: number;
		  }
		| undefined
	>;

	/** Whether playback is waiting on a picture: true until the first one paints, and again after half a second without a new one. */
	stalled: Getter<boolean>;

	/** Whether the publisher finished the selected rendition and the clock reached its last picture. */
	ended: Getter<boolean>;

	/** Cumulative decode counters, or undefined before any. */
	stats: Getter<Stats | undefined>;

	/**
	 * The rendition delay Sync must cover while switching tracks.
	 *
	 * @internal Feeds the decoder's playout target.
	 */
	jitter: Getter<Duration | undefined>;

	/** Combined buffered ranges (network jitter + decode buffer) */
	buffered: Getter<Container.BufferedRanges>;
};

/** Downloads video from a track and decodes it into {@link VideoFrame}s with WebCodecs. */
export class Decoder {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<DecoderInput>;
	/** The source picking the rendition to decode. */
	readonly source: Source;
	/** The clock that schedules playback. */
	readonly sync: Sync;
	readonly #frames = new Distributor<VideoFrame>(undefined, {
		clone: (frame) => frame.clone(),
		release: (frame) => frame.close(),
	});
	/**
	 * Paced pictures from the active rendition, starting with the next frame. Subscriptions
	 * survive rendition changes and end on decoder close. Each reader must close its own
	 * frames. Use `latestFrame(effect, decoder.frames)` to borrow just the newest picture.
	 */
	readonly frames: Fanout<VideoFrame> = this.#frames;

	// Video's hold on the clock: its target, startup span, arrivals, and paced frames.
	readonly #clock: Track;

	readonly #out = {
		error: new Signal<Error | undefined>(undefined),
		frame: new Signal<VideoFrame | undefined>(undefined),
		paced: new Signal(false),
		interlaced: new Signal<boolean>(false),
		timestamp: new Signal<Duration | undefined>(undefined),
		display: new Signal<{ width: number; height: number } | undefined>(undefined),
		stalled: new Signal<boolean>(false),
		ended: new Signal<boolean>(false),
		stats: new Signal<Stats | undefined>(undefined),
		jitter: new Signal<Duration | undefined>(undefined),
		buffered: new Signal<Container.BufferedRanges>([]),
	};
	readonly #delay = new Signal<TrackDelay | undefined>(undefined);

	/**
	 * How long before its turn to release each picture, for the display to show it on time. Zero
	 * unless a renderer sets it.
	 *
	 * @internal Written by the built-in renderer.
	 */
	readonly lead = new Signal<Duration>(Duration.ZERO);
	/** The derived outputs, read-only. */
	readonly out: Readonlys<DecoderOutput> = this.#out;

	// The rendition on screen, held so we can cancel it when the selected one is ready.
	#active = new Signal<Rendition | undefined>(undefined);
	#selection = new Signal<Selection>({ kind: "none" });
	// A routed stream can return through a new session after its old handle closes.
	// Standalone broadcasts have no route identity, but their clones share closed.
	#stream?: Stream;
	// The size video was last shown at, when the catalog names none.
	#size?: { width: number; height: number };
	// The newest picture shown, kept as history after the canvas clears. `holder` is the rendition that
	// showed it while it is still on screen.
	#picture?: { stream: Stream; timestamp: Duration; holder?: Rendition };
	// The consumer the last released rendition read, and its path, so a rendition resumed after a pause
	// or a hidden tab continues its arrival estimate: the viewer's stop says nothing about the path.
	#retired?: { path: Moq.Path.Valid; consumer: Container.Consumer };

	#signals = new Effect();

	readonly #exhausted = new Signal<Exhausted | undefined>(undefined);
	/**
	 * The catalog snapshot this decoder has nothing to start from: its source selected nothing there
	 * (absent), or the rendition it selected finished without a picture (finished). A disabled decoder
	 * holding a selection judges nothing, since it may still play once enabled. @internal
	 */
	readonly exhausted: Getter<Exhausted | undefined> = this.#exhausted;

	readonly #cause = new Signal<Cause>("network");
	/** What the next picture waits on, which explains a stall while there is one. @internal */
	readonly cause: Getter<Cause> = this.#cause;
	readonly #still = new Signal(false);
	/** Whether the current picture is a catalog still, which is upright already. @internal */
	readonly still: Getter<boolean> = this.#still;
	readonly #strained = new Signal<string | undefined>(undefined);
	/**
	 * The rendition whose pictures keep falling further behind a playhead faster than normal, for want
	 * of bandwidth or decode rate, until the speed changes. @internal
	 */
	readonly strained: Getter<string | undefined> = this.#strained;
	/**
	 * Whether the picture due while this is disabled has not arrived, which stalls playback like a missing
	 * frame does. @internal Written by the skimmer.
	 */
	readonly overdue = new Signal(false);
	// The first late picture of the current run of them: when it showed, and how late.
	#late?: { rendition: Rendition; at: Instant; by: Duration };

	// What each rendition delivered, for the feedback a viewer reports.
	#tally = new Tally();

	// Whether showing `timestamp` from `rendition` would step back from another rendition's picture of the
	// same stream. A promoted rendition holds the outgoing picture until it has a newer one.
	#behind(rendition: Rendition, timestamp: Duration): boolean {
		const picture = this.#picture;
		if (!picture?.holder || picture.holder === rendition) return false;
		return sameStream(picture.stream, rendition.stream) && timestamp.le(picture.timestamp);
	}

	#publish(rendition: Rendition, frame: VideoFrame): void {
		const timestamp = Duration.micros(frame.timestamp);
		if (this.#behind(rendition, timestamp)) return;
		// Recorded now, not once #runActive runs, so a promotion queued behind this frame sees it.
		this.#picture = { stream: rendition.stream, timestamp, holder: rendition };
		this.#frames.publish(frame);
		this.#out.paced.set(true);
		this.#strain(rendition, timestamp);
	}

	// Judge whether fast playback is sustainable by its pictures: one later than counts as buffering is
	// only a hiccup, unless they are no less late a second on.
	#strain(rendition: Rendition, timestamp: Duration): void {
		const speed = this.sync.speed.peek();
		const playhead = speed > 1 ? this.sync.now() : undefined;
		const by = playhead?.saturatingSub(timestamp).div(speed);
		if (this.sync.mode.peek() !== "dvr" || !by?.gt(BUFFERING)) {
			this.#late = undefined;
			return;
		}
		const at = now();
		const first = this.#late;
		if (first?.rendition === rendition) {
			if (at.since(first.at).lt(SUSTAINED)) return;
			if (by.ge(first.by)) this.#strained.set(rendition.track);
		}
		this.#late = { rendition, at, by };
	}

	/** The timestamp of the last picture shown on the current timeline. @internal */
	shown(): Duration | undefined {
		const picture = this.#picture;
		return picture && this.#stream && sameStream(picture.stream, this.#stream) ? picture.timestamp : undefined;
	}

	/**
	 * Show `frame`, which this takes over, in place of video while disabled, so playback resumes from
	 * it. `still` marks a catalog still rather than a picture of a video rendition. @internal
	 */
	show(frame: VideoFrame, still: boolean): void {
		if (this.in.enabled.peek() || !this.#stream) {
			frame.close();
			return;
		}
		const timestamp = Duration.micros(frame.timestamp);
		this.#picture = { stream: this.#stream, timestamp };
		this.#frames.publish(frame);
		this.#out.paced.set(true);
		this.#out.timestamp.set(timestamp);
		this.#out.interlaced.set(!still && (this.source.lightest.peek()?.playback.decoder.interlaced ?? false));
		this.#still.set(still);
		this.#out.frame.update((prev) => {
			prev?.close();
			return frame;
		});
	}

	#clearCurrentFrame(): void {
		if (this.#picture) this.#picture.holder = undefined;
		this.#out.paced.set(false);
		this.#out.frame.update((prev) => {
			prev?.close();
			return undefined;
		});
		this.#out.timestamp.set(undefined);
	}

	// A promotion can be undone before #runActive observes it, so release it here.
	#deactivate(): void {
		const active = this.#active.peek();
		if (!active) return;
		if (active.consumer) this.#retired = { path: active.broadcast.path, consumer: active.consumer };
		this.#active.set(undefined);
		active.close();
	}

	/**
	 * The active video catalog metadata, retained while a rendition drains across a transient
	 * session loss so rotation, flip, and display dimensions do not snap back mid-drain. @internal
	 */
	readonly catalog: Getter<Catalog.Video | undefined>;

	constructor(props: DecoderProps) {
		this.in = {
			enabled: getter(props?.enabled ?? true),
			priority: getter(props?.priority ?? Catalog.PRIORITY.video),
		};

		this.source = props.source;
		this.sync = props.sync;
		this.catalog = this.#signals.computed((effect) => {
			const live = effect.get(this.source.out.catalog);
			if (live) return live;
			const active = effect.get(this.#active);
			return active ? effect.get(active.videoCatalog) : undefined;
		});
		const startup = this.#signals.computed((effect) => {
			if (!effect.get(this.in.enabled)) return undefined;
			if (effect.get(this.source.pending)) return null;
			if (!effect.get(this.source.out.config)) return undefined;
			const active = effect.get(this.#active);
			if (!active) return null;
			// A track the publisher finished grows no further, so its span is ready however short, and one
			// that finished without a picture has nothing to start.
			const finish = effect.get(active.finish);
			const timestamp = effect.get(active.first);
			if (timestamp === undefined) return finish ? undefined : null;
			const ranges = effect.get(active.buffered);
			const complete = finish !== undefined || effect.get(active.complete);
			return { ...startupSpan(ranges, timestamp), complete };
		});
		this.#clock = this.sync.track({
			target: this.#delay,
			video: true,
			lead: this.lead,
			startup,
			active: () => {
				const active = this.#active.peek();
				return active?.consumer ? { path: active.broadcast.path, consumer: active.consumer } : undefined;
			},
		});
		this.#signals.cleanup(() => this.#clock.close());

		this.#signals.run(this.#runTimeline.bind(this));
		this.#signals.run(this.#runJitter.bind(this));
		this.#signals.run(this.#runPending.bind(this));
		this.#signals.run(this.#runActive.bind(this));
		this.#signals.run(this.#runDisplay.bind(this));
		this.#signals.run(this.#runBuffering.bind(this));
		this.#signals.run((effect) => {
			const active = effect.get(this.#active);
			const evicted = active && effect.get(active.evicted);
			const saturated = active && effect.get(active.saturated);
			this.#cause.set(evicted ? "evicted" : saturated ? "decoder" : "network");
		});
		this.#signals.run(this.#runEnded.bind(this));
		this.#signals.run(this.#runStalls.bind(this));
		this.#signals.run(this.#runExhausted.bind(this));
		this.#signals.run((effect) => {
			effect.get(this.sync.speed);
			// Another broadcast's renditions may share these names, not what they cost.
			const broadcast = effect.get(this.source.in.broadcast);
			if (broadcast) effect.get(broadcast.out.active);
			effect.cleanup(() => {
				this.#late = undefined;
				this.#strained.set(undefined);
			});
		});
	}

	// A seek or a mode change reads other media, which may decode where the last didn't.
	#runTimeline(effect: Effect): void {
		if (effect.get(this.sync.mode) === "dvr") effect.get(this.sync.origin);
		this.source.forget();
	}

	#runExhausted(effect: Effect): void {
		const snapshot = effect.get(this.source.snapshot);
		if (snapshot === undefined || effect.get(this.source.pending)) return;
		const track = effect.get(this.source.out.track);
		if (track !== undefined) {
			if (!effect.get(this.in.enabled)) return;
			// Only the rendition opened for this selection speaks for it, not one a change left active.
			const mode = effect.get(this.sync.mode);
			const origin = mode === "dvr" ? effect.get(this.sync.origin) : undefined;
			const playback = effect.get(this.source.playback);
			const active = effect.get(this.#active);
			if (!playback || active?.track !== track) return;
			if (active.identity !== JSON.stringify([mode, origin?.id, playback])) return;
			if (effect.get(active.first) !== undefined || effect.get(active.finish) === undefined) return;
		}
		effect.set(this.#exhausted, { snapshot, finished: track !== undefined });
	}

	/**
	 * What this decoder received and played of each rendition in the catalog of the broadcast at
	 * `path`, keyed by rendition ID, for the feedback a viewer reports.
	 * @internal
	 */
	feedback(path: Moq.Path.Valid): Record<string, Received> {
		return this.#tally.report(path);
	}

	// Read from the full catalog entry, which the decoder config omits, so a rising entry resizes Sync.
	// Each in-flight rendition stays tied to the catalog it subscribed to: during a source switch the
	// shared catalog already describes the next broadcast, and the same track name there is a
	// different rendition.
	#runJitter(effect: Effect): void {
		const floor = (rendition: Rendition | undefined) => {
			if (!rendition) return undefined;
			const root = effect.get(rendition.catalog);
			if (!root) return rendition.lastDelay;
			const config = root.video?.renditions?.[rendition.track];
			return rendition.rememberDelay(config ? renditionDelay(config) : undefined);
		};
		const activeTrack = effect.get(this.#active);
		const active = floor(activeTrack);
		const pendingTrack = this.#pending(effect.get(this.#selection), activeTrack);
		const pending = floor(pendingTrack);
		const delay = switchDelay({ active, pending });
		effect.set(this.#out.jitter, delay?.network.add(delay.extra));
		// Only the active rendition owns the measured spread and its catalog offset.
		const spread = activeTrack && effect.get(activeTrack.spread);
		const measured = spread
			? {
					network: spread.max(active?.network ?? Duration.ZERO),
					extra: active?.extra ?? Duration.ZERO,
				}
			: active;
		effect.set(this.#delay, switchDelay({ active: measured, pending }));
	}

	// The selected rendition still preparing to replace `active`.
	#pending(selection: Selection, active: Rendition | undefined): Rendition | undefined {
		return selection.kind === "selected" && selection.rendition !== active ? selection.rendition : undefined;
	}

	#runPending(effect: Effect): void {
		const mode = effect.get(this.sync.mode);
		// A seek starts the history over, from another origin.
		const origin = mode === "dvr" ? effect.get(this.sync.origin) : undefined;
		const enabled = effect.get(this.in.enabled);
		const broadcast = effect.get(this.source.in.broadcast);
		const track = effect.get(this.source.out.track);
		const playback = effect.get(this.source.playback);
		const attempt = effect.get(this.source.attempt);
		const unplayable = effect.get(this.source.failed);
		const selection = this.#selection.peek();

		// Honor a per-rendition `broadcast` override: subscribe on the resolved source
		// broadcast instead of the catalog's own broadcast. A disabled decoder resolves it only to
		// tell whether a failure's source is still selected.
		const active: Moq.Broadcast.Consumer | undefined =
			broadcast && track && playback && (enabled || selection.kind === "failed")
				? broadcast.relativeBroadcast(effect, playback.broadcast)
				: undefined;
		const key = playback && JSON.stringify([mode, origin?.id, playback]);

		// A failure belongs to its source: selecting another clears it, even while disabled, unless that
		// one failed as well.
		if (selection.kind === "failed") {
			const selected = broadcast ? effect.get(broadcast.out.active)?.closed : undefined;
			const moved = failureMoved(selection.failure, {
				broadcast: selected,
				media: active?.closed,
				track,
				identity: key,
			});
			if (attempt !== selection.attempt || (moved && !unplayable)) {
				this.#selection.set({ kind: "none" });
				this.#out.error.set(undefined);
			} else if (unplayable && this.#out.error.peek() === undefined) {
				// The rendition it was moving on to went away first.
				this.#out.error.set(selection.error);
				if (!this.#active.peek()) this.#clearCurrentFrame();
			}
		}
		// Nothing is selected without a source, but a failure stays latched.
		const deselect = () => {
			if (this.#selection.peek().kind === "selected") this.#selection.set({ kind: "none" });
			this.#deactivate();
			this.source.stopped();
			this.#clock.reset();
		};

		const requestedPath = broadcast?.path ? effect.get(broadcast.path) : undefined;
		const requestedOrigin = broadcast?.in?.origin ? effect.get(broadcast.in.origin) : undefined;
		const sameTarget =
			this.#stream?.broadcast === broadcast &&
			this.#stream?.requestedPath === requestedPath &&
			this.#stream?.requestedOrigin === requestedOrigin &&
			this.#stream?.origin === origin?.id;

		if (broadcast && resolving(effect, this.sync, broadcast, this.source.from, this.source.origin)) {
			const playing = this.#active.peek();
			const catalogActive = effect.get(broadcast.out.active);
			const sameCatalog =
				enabled &&
				playing !== undefined &&
				!playing.fault.peek() &&
				this.#selection.peek().kind !== "failed" &&
				sameTarget &&
				this.#stream?.catalogIdentity !== undefined &&
				catalogActive?.identity !== undefined &&
				catalogActive.identity === this.#stream.catalogIdentity;
			if (sameCatalog) return;
			// Keep the picture until the media at the new origin replaces it.
			deselect();
			return;
		}

		if (!enabled || !broadcast) {
			deselect();
			// Pause and visibility keep the picture while the broadcast is active. Disconnecting
			// the broadcast or removing every rendition releases it.
			if (!broadcast || !effect.get(broadcast.out.active)) {
				this.#clearCurrentFrame();
				this.#out.buffered.set([]);
			}
			return;
		}

		if (!track || !playback || !active || !key) {
			const playing = this.#active.peek();
			const sameTimeline =
				playing !== undefined &&
				!playing.fault.peek() &&
				this.#selection.peek().kind !== "failed" &&
				sameTarget;
			if (sameTimeline) {
				const status = broadcast.out.status ? effect.get(broadcast.out.status) : undefined;
				if (status === "connecting") return;
				const catalogActive = effect.get(broadcast.out.active);
				const catalogClosed =
					catalogActive?.closed && typeof catalogActive.closed.peek === "function"
						? effect.get(catalogActive.closed) !== undefined
						: false;
				const manual = broadcast.manual ? effect.get(broadcast.manual) : false;
				// BroadcastReader updates status in a sibling effect after active clears/closes,
				// except in manual-catalog mode where status stays "live" even when offline.
				if (!manual && status === "live" && (!catalogActive || catalogClosed)) return;
				const sameCatalog =
					this.#stream?.catalogIdentity !== undefined &&
					catalogActive?.identity !== undefined &&
					catalogActive.identity === this.#stream.catalogIdentity;
				const settling =
					effect.get(this.source.pending) ||
					(broadcast.snapshot !== undefined &&
						effect.get(this.source.snapshot) !== effect.get(broadcast.snapshot));
				if (sameCatalog && (status === "loading" || (status === "live" && settling))) {
					return;
				}
			}
			deselect();
			// Going offline or removing every rendition clears the last rendered frame.
			this.#clearCurrentFrame();
			this.#out.buffered.set([]);
			return;
		}

		// This source already failed; wait for another.
		if (this.#selection.peek().kind === "failed") return;

		// A republish of the media this rendition reads (the catalog's own broadcast, or the one a
		// `broadcast` override names) is another identity, whose timeline starts over. Waiting for
		// it to catch up to the old picture would freeze video until it passed the old timestamps,
		// so switch at once and re-anchor the clock. A rendition switch within one identity, or a
		// switch to another path, still waits.
		const catalogActive = broadcast.out.active.peek();
		const identity = active.identity ?? active.closed;
		const previousStream = this.#stream;
		const sameHandle = previousStream?.closed === active.closed;
		const sameIdentity =
			!sameHandle &&
			previousStream !== undefined &&
			previousStream.path === active.path &&
			previousStream.routeIdentity !== undefined &&
			previousStream.routeIdentity === active.identity;
		const republished =
			previousStream !== undefined && previousStream.path === active.path && previousStream.identity !== identity;
		// A seek or mode change already reset the shared clock, which audio may have anchored since, as
		// while video was hidden. Nothing of the timeline it left carries over, but the playhead does.
		// Live playback has no origin, so a mode change always moves it.
		const moved = previousStream !== undefined && previousStream.origin !== origin?.id;
		const stream: Stream = {
			broadcast,
			requestedPath: broadcast.path.peek(),
			requestedOrigin: broadcast.in?.origin?.peek(),
			path: active.path,
			routeIdentity: active.identity,
			catalogIdentity: catalogActive?.identity,
			closed: active.closed,
			identity,
			origin: origin?.id,
		};
		this.#stream = stream;
		const picture = this.#picture;
		if (republished) this.sync.reset();
		const fresh = republished || moved;

		// A switch taken back before its replacement was ready keeps the rendition still playing, rather
		// than opening it again beside itself.
		const playing = this.#active.peek();
		if (
			playing &&
			!fresh &&
			playing.track === track &&
			playing.identity === key &&
			playing.broadcast === active &&
			playing.catalog === broadcast.out.catalog &&
			playing.catalogActive === catalogActive &&
			!playing.fault.peek() &&
			!playing.finish.peek()
		) {
			this.#selection.set({ kind: "selected", rendition: playing });
			// The source forgets what plays across a broadcast switch, even one taken back.
			this.source.promoted(track);
			return;
		}

		// Only a rendition read from the same path continues the outgoing arrival estimate, or the one
		// released last when none is active: another path's arrivals have nothing to do with what this
		// one learned.
		const outgoing = this.#active.peek();
		const previous = outgoing ? { path: outgoing.broadcast.path, consumer: outgoing.consumer } : this.#retired;
		const predecessor = previous?.path === active.path ? previous.consumer : undefined;

		const feedback: Key = { path: broadcast.path.peek(), id: track };
		const rendition = new Rendition({
			onFrame: (track, frame) => {
				if (track === this.#active.peek()) this.#publish(track, frame);
			},
			// The timeline on screen starts over, maybe lower, so nothing compares with its old pictures.
			onRestart: (track) => {
				if (track === this.#active.peek()) this.#picture = undefined;
			},
			sync: this.sync,
			clock: this.#clock,
			broadcast: active,
			track,
			name: Catalog.track(playback, track),
			config: playback.decoder,
			identity: key,
			stats: this.#out.stats,
			tally: this.#tally,
			key: feedback,
			observe: (rate) => this.source.observe(feedback, playback, rate, catalogActive),
			fail: () => this.source.fail(feedback, playback, active.closed, catalogActive),
			catalog: broadcast.out.catalog,
			catalogActive,
			priority: this.in.priority,
			predecessor,
			stream,
			// Going offline clears the canvas but does not erase presentation history.
			resume: picture && sameStream(picture.stream, stream) ? picture.timestamp : undefined,
			// History presents from the playhead, or from a seek's target before anything anchored it.
			playhead: origin
				? ((republished ? undefined : this.sync.now()) ?? origin.start)
				: !republished &&
						((predecessor &&
							outgoing?.broadcast.closed === active.closed &&
							this.sync.out.buffered.peek()) ||
							sameIdentity)
					? this.sync.now()
					: undefined,
		});
		this.#selection.set({ kind: "selected", rendition });
		this.source.opening(rendition.track);
		// Whether the rendition is still waiting to replace the active one: neither promoted nor failed.
		const pending = () => this.#pending(this.#selection.peek(), this.#active.peek()) === rendition;

		effect.run((inner) => {
			if (!pending()) {
				inner.close(); // Promoted tracks are observed by their active lifetime.
				return;
			}
			const fault = inner.get(rendition.fault);
			if (!fault) return;
			this.#recordFault(rendition, fault);
			rendition.close();
			// With no active rendition left, nothing holds video's timeline.
			if (!this.#active.peek()) this.#clock.reset();
		});

		// Once promoted, #deactivate closes it.
		effect.cleanup(() => {
			if (this.#active.peek() !== rendition) rendition.close();
		});

		effect.run((effect) => {
			if (!pending()) {
				effect.close();
				return;
			}

			const current = effect.get(this.#active);
			// One that finished without a picture has nothing to hand over, as across a gap between sessions.
			const empty =
				!!current &&
				effect.get(current.first) === undefined &&
				(effect.get(current.finish) !== undefined || effect.get(current.exhausted));
			if (current && !fresh && !empty) {
				// A zero timestamp is a rendered frame, not a missing one.
				const pendingTimestamp = effect.get(rendition.timestamp);
				if (pendingTimestamp === undefined) return;

				// Hold off until the new rendition has caught up to the picture it's replacing.
				if (!caughtUp({ playhead: pendingTimestamp, active: effect.get(current.timestamp) })) return;
			}

			// Release the outgoing rendition before promoting its replacement.
			this.#deactivate();
			this.#active.set(rendition);
			this.source.promoted(rendition.track);
			// A replacement has already played its handoff picture while it was pending.
			const frame = rendition.frame.peek();
			if (frame && rendition.timestamp.peek() !== undefined) this.#publish(rendition, frame);

			// This effect is done; close it to avoid a useless re-run.
			effect.close();
		});
	}

	#runActive(effect: Effect): void {
		const active = effect.get(this.#active);
		if (!active) {
			// Clear stale data when disabled (e.g. paused or not visible).
			this.#out.buffered.set([]);
			return;
		}

		effect.run((inner) => {
			const fault = inner.get(active.fault);
			if (!fault || active !== this.#active.peek()) return;
			const recovering = this.#recordFault(active, fault);
			this.#deactivate();
			this.source.stopped();
			// A pending replacement carries video's timeline on; its parked frames must stay.
			if (!this.#pending(this.#selection.peek(), undefined)) this.#clock.reset();
			// Another rendition of the same stream takes over from this picture.
			if (!recovering) this.#clearCurrentFrame();
		});

		// Clone the frame so we own it independently of the Rendition.
		// proxy() would share the same reference, allowing the source to close our frame.
		effect.run((inner) => {
			const frame = inner.get(active.frame);
			if (!frame) return; // A promoted track holds the previous picture until its first frame.
			if (active !== this.#active.peek() || active.fault.peek()) return;
			// The selected rendition playing clears an outgoing one's failure.
			const selection = this.#selection.peek();
			if (selection.kind === "selected" && selection.rendition === active) this.#out.error.set(undefined);
			const timestamp = Duration.micros(frame.timestamp);
			if (this.#behind(active, timestamp)) return;
			this.#picture = { stream: active.stream, timestamp, holder: active };
			this.#out.timestamp.set(timestamp);
			this.#out.interlaced.set(active.config.interlaced);
			this.#still.set(false);
			this.#out.frame.update((prev) => {
				prev?.close();
				return frame.clone();
			});
		});
		effect.proxy(this.#out.buffered, active.buffered);
	}

	// Only the selected rendition's failure stops its source, and shows unless selection moves on to
	// another rendition, which this returns. An outgoing one's replacement is already on its way.
	#recordFault(track: Rendition, { kind, error }: Fault): boolean {
		this.#tally.count(track.key, { errors: 1 });
		this.#out.stats.update((stats) => ({ ...(stats ?? EMPTY), errors: (stats?.errors ?? 0) + 1 }));
		console.warn("video rendition failed", track.track, error);
		const selection = this.#selection.peek();
		if (selection.kind !== "selected" || selection.rendition !== track) return false;
		const failure: Failure = {
			broadcast: this.source.in.broadcast.peek()?.out.active.peek()?.closed,
			media: track.broadcast.closed,
			track: track.track,
			identity: track.identity,
		};
		this.#selection.set({ kind: "failed", failure, error, attempt: this.source.attempt.peek() });
		const recovering = kind === "codec" && track.fail();
		if (!recovering) this.#out.error.set(error);
		return recovering;
	}

	/**
	 * Try again after {@link DecoderOutput.error}, giving every rendition that failed another chance.
	 * Does nothing while healthy.
	 *
	 * @internal Behind the overlay's Retry button.
	 */
	retry(): void {
		if (this.#selection.peek().kind === "failed") this.source.retry();
	}

	#runDisplay(effect: Effect): void {
		const catalog = effect.get(this.catalog);
		if (!catalog) return;

		const display = catalog.display;
		if (display) {
			effect.set(this.#out.display, { width: display.width, height: display.height });
			return;
		}

		const frame = effect.get(this.#out.frame);
		if (!frame) return;

		const size = { width: frame.displayWidth, height: frame.displayHeight };
		// A small still stretches over the video it stands in for.
		if (!effect.get(this.#still)) this.#size = rotateDimensions(size, catalog.rotation);
		effect.set(this.#out.display, this.#size ?? size);
	}

	#runBuffering(effect: Effect): void {
		const enabled = effect.get(this.in.enabled) && effect.get(this.sync.paused) === undefined;
		const active = enabled && effect.get(this.#active);
		const ended = !!active && effect.get(active.ended) !== undefined;
		const state = videoBuffering(enabled, ended, enabled && !ended && !!effect.get(this.#out.frame));
		this.#out.stalled.set(state === "waiting" || (!effect.get(this.in.enabled) && effect.get(this.overdue)));
		if (state !== "watching") return;
		effect.timer(() => {
			this.#out.stalled.set(true);
		}, BUFFERING);
	}

	// Only the rendition on screen ends video's timeline: a pending one finishing before its first
	// picture leaves the active one playing on the shared track.
	#runEnded(effect: Effect): void {
		const active = effect.get(this.#active);
		const played = active !== undefined && effect.get(active.finish) === "played";
		effect.set(this.#out.ended, played, false);
		if (played) this.#clock.finish();
	}

	// Count each stall, and how long it lasted, against the rendition on screen. Each active rendition
	// starts a run, and disabling the decoder clears it: the wait for its first picture on the clock
	// is a startup even while a poster shows, and so is a restarted timeline's.
	#runStalls(effect: Effect): void {
		if (effect.get(this.sync.paused) !== undefined) return;
		const active = effect.get(this.#active);
		if (!active) return;

		const playback = new Signal<Playback>("starting");
		effect.run((inner) => {
			// Undefined while the picture is only a poster, as it is again once the timeline restarts.
			if (inner.get(active.timestamp) === undefined) {
				playback.set("starting");
				return;
			}
			if (inner.get(active.ended) !== undefined) {
				playback.set("ended");
				return;
			}
			playback.set("playing");
			inner.timer(() => playback.set("stalled"), BUFFERING);
		});
		effect.run((inner) => {
			if (inner.get(playback) !== "stalled") return;
			const end = this.#tally.stall(active.key);
			this.#out.stats.update((stats) => ({ ...(stats ?? EMPTY), stalls: (stats?.stalls ?? 0) + 1 }));
			inner.cleanup(() => {
				const duration = end();
				this.#out.stats.update((stats) => ({
					...(stats ?? EMPTY),
					stalled: (stats?.stalled ?? Duration.ZERO).add(Duration.millis(duration)),
				}));
			});
		});
	}

	/** Stop and release everything this holds. */
	close() {
		this.#clearCurrentFrame();
		this.#frames.close();
		this.#signals.close();
		this.#deactivate();
		this.source.stopped();
	}
}

interface RenditionProps {
	stream: Stream;
	onFrame: (track: Rendition, frame: VideoFrame) => void;
	// Told when a declared end is followed by a later group, which starts the timeline over.
	onRestart: (track: Rendition) => void;
	sync: Sync;
	// Video's hold on the clock, shared by every rendition: their frames are one timeline.
	clock: Track;
	broadcast: Moq.Broadcast.Consumer;
	// The rendition ID; `name` is its track's name in `broadcast`.
	track: string;
	name: string;
	config: DecoderConfig;
	identity: string;
	// The broadcast catalog this subscription started from. Updates on that broadcast still apply;
	// a later source does not.
	catalog: Getter<Catalog.Root | undefined>;
	// The publisher of that catalog, whose measurements and failures these are.
	catalogActive: Moq.Broadcast.Consumer | undefined;
	// The consumer of the rendition on screen when this one was selected from the same path, whose
	// arrival estimate it continues.
	predecessor?: Container.Consumer;
	// Only an active switch within this timeline can seek. A retired consumer carries jitter alone.
	playhead?: Duration;
	// A resume still joins live, but must not replay pictures behind the retained one.
	resume?: Duration;

	stats: Signal<Stats | undefined>;
	// The rendition's feedback counters, under `key`: its ID in the catalog it was selected from.
	tally: Tally;
	key: Key;
	// Told each rate, in bits per second, the rendition's media was measured to need.
	observe: (rate: number) => void;
	// Rules the rendition out of automatic selection, returning whether another takes over.
	fail: () => boolean;
	// The subscription's priority.
	priority: Getter<number>;
}

type QueueItem =
	| { kind: "frame"; frame: Container.ReceivedFrame }
	| { kind: "gap" }
	| { kind: "drain" }
	| { kind: "finish"; latest: bigint | undefined };

/** One rendition's playback through one WebCodecs decoder. */
class Rendition {
	readonly stream: Stream;
	readonly #onFrame: RenditionProps["onFrame"];
	readonly #onRestart: RenditionProps["onRestart"];
	readonly #observe: RenditionProps["observe"];
	// Measures what the accepted media needs, for selection to price it.
	readonly #meter = new Meter();
	readonly fail: RenditionProps["fail"];
	readonly fault = new Signal<Fault | undefined>(undefined);
	sync: Sync;
	clock: Track;
	broadcast: Moq.Broadcast.Consumer;
	track: string;
	name: string;
	config: DecoderConfig;
	identity: string;
	catalog: Getter<Catalog.Root | undefined>;
	catalogActive: Moq.Broadcast.Consumer | undefined;
	stats: Signal<Stats | undefined>;
	tally: Tally;
	key: Key;
	timestamp = new Signal<Duration | undefined>(undefined);
	frame = new Signal<VideoFrame | undefined>(undefined);

	// A cold join starts the shared max delay behind the live edge, which is also how late it may fall:
	// the playout delay when live, and the delay plus the lookahead when buffered, so a reply written in
	// one burst ahead of its playback starts at its opening. A shared timeline rounds up only the
	// subscription expiry so small changes in other players do not cause wire updates.
	#delay: Getter<Container.Delay>;
	// Oldest first while buffered; an update carries a toggle to the live subscription.
	#order: Getter<Moq.Track.Order>;
	#priority: Getter<number>;

	// Network jitter + decode buffer.
	buffered = new Signal<Container.BufferedRanges>([]);
	// First decoded picture on this timeline, independent of the previously held poster.
	readonly first = new Signal<Duration | undefined>(undefined);

	// How late frames arrive relative to the earliest one, from the container consumer.
	spread = new Signal<Duration | undefined>(undefined);

	// Decoded frames waiting to be rendered.
	#buffered = new Signal<Container.BufferedRanges>([]);
	// One read can wait between the consumer and a full decoder queue during startup.
	#pending = new Signal<Extract<Container.Read, { kind: "frame" }> | undefined>(undefined);

	// The codec being fed, or undefined from its failure until a keyframe opens the next one.
	#codec?: VideoDecoder;
	#dequeueListener?: { decoder: VideoDecoder; listener: () => void };
	// The codec error this rendition restarted after. It restarts once, so the next one is fatal.
	#restarted?: Error;
	#health?: PlaybackHealth;
	#recovery = new Recovery();
	// The last frame accepted for decode, unless a cut came after it.
	#previous?: Duration;

	// Codec description from the last configure, reused after a playhead reset.
	#description?: Uint8Array;

	// A timeline restart makes the next decoded frame decide whether the codec resets.
	#resetPending = false;
	// Counts timeline restarts. A picture whose clock wait resolved before one, but whose callback
	// resumes after it, belongs to the old timeline and must neither show nor stamp `timestamp`.
	#generation = 0;
	// A hole was read, so the next decoded frame resets the codec only if it rewinds.
	#holed = false;
	// The newest timestamp fed to the codec since it last opened.
	#submitted?: Duration;
	// The group the publisher declared the media ends with. It stays in force through holes until a
	// later group starts a new timeline.
	readonly ended = new Signal<bigint | undefined>(undefined);
	// The publisher finishing the track: "read" once the codec drained every frame, then "played"
	// once the clock reached the last one.
	readonly finish = new Signal<Finish | undefined>(undefined);
	// Set once the transport ended and the codec drained all queued frames without a clean finish.
	readonly exhausted = new Signal(false);
	// Last observed video catalog metadata, retained while draining across a transient session loss.
	readonly videoCatalog = new Signal<Catalog.Video | undefined>(undefined);
	// Last observed rendition jitter/delay, retained while draining across a transient session loss.
	lastDelay?: TrackDelay;

	rememberDelay(delay: TrackDelay | undefined): TrackDelay | undefined {
		this.lastDelay = delay;
		return delay;
	}
	// Startup cannot buffer more once the track ends or both the reader and read-ahead are blocked.
	readonly complete = new Signal(false);
	// Whether the media due next aged out, until a picture shows past the loss: the frames read after it
	// may still wait on a keyframe.
	readonly evicted = new Signal(false);
	// Whether frames wait on a codec holding all it may, with no picture ready.
	readonly saturated = new Signal(false);
	// Catalog-declared exclusive presentation end, in microseconds.
	#windowEnd?: number;
	#windowFinished = false;

	// The newest consumer reading this track, whose estimate a replacement continues. The predecessor
	// is only held until the first one opens.
	consumer?: Container.Consumer;
	#predecessor?: Container.Consumer;
	readonly #place = new Signal<Container.Place | undefined>(undefined);
	#refill?: Container.ConsumerProps["refill"];
	#resume?: Duration;
	// Where a seek or switch presents from: earlier pictures only prime the codec, except, at a history
	// startup, the one showing at the start. `#cover` is one whose known duration covers it (in microseconds).
	#start?: Duration;
	#cover?: number;
	// The catalog-declared presentation start. A picture before it never shows, even across it.
	#opens?: Duration;
	// Whether the codec was handed a picture that shows from the start, while it primes.
	#eligible = false;
	// Without a covering duration, the latest picture out of the codec before the start, with the
	// stretch it was fed in. Pictures come out in presentation order, so it shows at the start once the
	// next one passes the start from the same stretch, and never when the next one lands exactly on it.
	#held?: { frame: VideoFrame; stretch?: number };
	#showLast?: () => void;
	// Cuts (gaps and declared ends) read so far, and the count each timestamp (in microseconds) was fed
	// at while priming: two pictures fed at the same count have nothing cut between them.
	#cuts = 0;
	#stretches = new Map<number, number>();
	// Decoded VideoFrames currently parked in present() awaiting the playback clock.
	#parked = 0;
	// Accepted encoded media waiting for codec headroom before submission.
	#queue: (QueueItem | undefined)[] = [];
	#head = 0;
	// Absolute index of the newest queued keyframe, or -1 if it has already left.
	#newestKey = -1;
	readonly #buffers = new Map<ArrayBufferLike, number>();
	#queueBytes = 0;
	// A truncated GOP remains reference-incomplete across codec restart replay. A newly received
	// keyframe clears this barrier, while replaying the retained keyframe does not.
	#truncatedQueue = false;
	// Wakes the decode loop when items arrive, a parked frame closes, or the codec dequeues.
	#decodeWake?: () => void;
	// Wakes callers waiting for #queue to drain before flushing the codec.
	#drainWake?: () => void;

	#signals = new Effect();

	constructor(props: RenditionProps) {
		this.stream = props.stream;
		this.#onFrame = props.onFrame;
		this.#onRestart = props.onRestart;
		this.#observe = props.observe;
		this.fail = props.fail;
		this.sync = props.sync;
		this.clock = props.clock;
		this.broadcast = props.broadcast;
		this.track = props.track;
		this.name = props.name;
		this.config = props.config;
		this.identity = props.identity;
		this.catalog = props.catalog;
		this.catalogActive = props.catalogActive;
		this.stats = props.stats;
		this.tally = props.tally;
		this.key = props.key;
		this.#delay = new Derived([this.sync.out.maxDelay], (max) => ({ min: max, max }));
		this.#order = new Derived([this.sync.out.buffered], mediaOrder);
		this.#priority = props.priority;
		this.#predecessor = props.predecessor;
		this.#resume = props.resume;

		const playhead = props.playhead;
		this.#signals.run((effect) => this.#spawn(effect, () => this.#run(effect, playhead)));
		this.#signals.run((effect) => {
			const video = effect.get(this.catalog)?.video;
			if (video) this.videoCatalog.set(video);
			const config = video?.renditions?.[this.track];
			const end = config?.end === undefined ? undefined : Catalog.micros(config.end, config.timescale);
			if (end === undefined || (this.#windowEnd !== undefined && end >= this.#windowEnd)) return;
			this.#windowEnd = end;
			this.#windowFinished = false;
			// Queued frames past the end stay: pictures shown before it may still reference them.
			this.#clipBuffered(Duration.micros(end));
			this.#wakeDecode();
		});
	}

	// Count into this rendition's feedback and the decoder's running totals.
	#count(counts: Partial<Record<Counter, number>>, totals?: (stats: Stats) => Partial<Stats>): void {
		this.tally.count(this.key, counts);
		if (totals) this.stats.update((current) => ({ ...(current ?? EMPTY), ...totals(current ?? EMPTY) }));
	}

	// Count a frame read from the track: its bytes even when rejected, and whether an accepted one
	// arrived too late for playout. Classifies ingress before decoder backpressure changes the
	// delivery clock.
	#receive(frame: Container.ReceivedFrame, accepted: boolean): void {
		// Only accepted frames play, so a superseded group's never moves the window.
		const rate = accepted ? this.#meter.frame(frame) : undefined;
		if (rate !== undefined) this.#observe(rate);
		const timestamp = frame.timestamp as Duration;
		const late = accepted && this.clock.received(timestamp, frame.arrival);
		const bytes = frame.payload.byteLength;
		const arrived = arrivedAt(frame.arrival);
		this.tally.arrive(this.key, timestamp, arrived);
		this.#count({ frames: 1, bytes, late: late ? 1 : 0 }, (stats) => ({
			frames: stats.frames + (accepted ? 1 : 0),
			bytes: stats.bytes + bytes,
			late: stats.late + (late ? 1 : 0),
			arrival: { timestamp, wall: arrived },
		}));
	}

	// Reorders groups and frames up to the shared max delay. A rendition switch is not a cold start:
	// the path's arrivals are what they were, so the estimate continues from whatever read before.
	#consume(effect: Effect, sub: Moq.Track.Subscriber, format: Container.Format): Container.Consumer {
		const consumer = new Container.Consumer(sub, {
			format,
			delay: this.#delay,
			refill: this.#refill,
			predecessor: this.consumer ?? this.#predecessor ?? this.clock.predecessor(this.broadcast.path),
		});
		effect.cleanup(() => consumer.close());
		this.consumer = consumer;
		this.#predecessor = undefined;
		effect.run((inner) => this.#place.set(inner.get(consumer.place)));
		effect.run((inner) => {
			this.complete.set(
				inner.get(consumer.finished) ||
					inner.get(consumer.drained) ||
					(inner.get(this.#pending) !== undefined &&
						(inner.get(consumer.atCapacity) || inner.get(consumer.faulted))),
			);
		});
		effect.cleanup(() => this.complete.set(false));
		effect.run((inner) => {
			if (inner.get(consumer.evicted)) this.evicted.set(true);
		});
		return consumer;
	}

	async #run(effect: Effect, playhead?: Duration): Promise<void> {
		// The serving hop can be several groups ahead of the outgoing reader during a burst.
		// Only an absolute time places both renditions at the same picture. Older peers may
		// have no track info, in which case keep the ordinary live join.
		let seek: bigint | undefined;
		const dvr = this.sync.mode.peek() === "dvr";
		if (playhead && !dvr) {
			const info = await this.broadcast
				.track(this.name)
				.info({ signal: effect.abort })
				.catch(() => undefined);
			if (effect.abort.aborted) return;
			if (info?.timescale) {
				const at = Moq.Time.Timestamp.fromMicros(playhead.asMicros());
				seek = BigInt(Moq.Time.floorAt(at, info.timescale));
			}
		}
		this.#place.set(undefined);
		const props = { broadcast: this.broadcast, track: this.name, priority: this.#priority };
		const history = dvr ? await subscribeDvr(effect, this.sync, props) : undefined;
		const config = this.catalog.peek()?.video?.renditions?.[this.track];
		const opens = Catalog.micros(config?.start, config?.timescale);
		this.#opens = opens === undefined ? undefined : Duration.micros(opens);
		const from = seek !== undefined || dvr ? playhead : undefined;
		this.#start = this.#opens?.max(playhead ?? Duration.ZERO) ?? from;
		// A startup window holding only pictures before the start probes on rather than waiting on a
		// clock that this track's first picture must start. It primes until a picture that shows comes
		// out of the codec.
		this.#refill = history && { ...history.refill, priming: this.sync.now() === undefined };
		this.#eligible = false;
		this.#cover = undefined;
		this.#stretches.clear();
		effect.cleanup(() => this.#drop());
		const sub =
			history?.sub ??
			subscribeMedia(effect, {
				...props,
				seek,
				place: this.#place,
				delay: new Derived([this.sync.out.maxDelay, this.sync.out.budget], (min, max) => ({ min, max })),
				order: this.#order,
			});
		if (!sub) return;

		// Keep output tied to this codec lifetime even if the effect opens another run.
		const signal = effect.abort;
		// Whether a decoded picture is past the declared end. The first one finishes the rendition.
		const closed = (timestamp: Duration): boolean => {
			if (this.#windowEnd === undefined || timestamp.asMicros() < this.#windowEnd) return false;
			if (!this.#windowFinished) {
				this.#windowFinished = true;
				this.#enqueue({ kind: "finish", latest: undefined });
				this.consumer?.close();
			}
			return true;
		};
		// Show a decoded picture once the clock reaches it.
		const present = async (frame: VideoFrame, generation: number, decoder: VideoDecoder) => {
			this.#parked++;
			try {
				const timestamp = Duration.micros(frame.timestamp);
				if (closed(timestamp)) return;
				if (this.first.peek() === undefined) this.first.set(timestamp);
				if (this.#refill?.priming) {
					this.#refill.priming = false;
					this.#stretches.clear();
					this.#wakeDrain();
				}

				// Render something while we wait for the sync to catch up, unless the frame is
				// already off the timeline: WebCodecs can hold a picture past a reset or a skip.
				if (this.frame.peek() === undefined && this.clock.presentable(timestamp)) {
					this.frame.set(frame.clone());
				}

				// Resolves at once when the delay is "instant". Closing the track releases it.
				// Check the captured signal again in case cancellation followed the resolved wait.
				if (!(await this.clock.wait(timestamp, signal)) || signal.aborted) return;
				// The wait checks the clock's epoch, but a break can still land between its resolution
				// and this continuation, clearing the state #late reads below.
				if (this.#generation !== generation) return;
				// The end may have tightened while the picture waited.
				if (closed(timestamp)) return;

				if (this.#late(timestamp)) {
					// Late frame, don't render it.
					// NOTE: This can happen when the ref is updated, such as on playback start.
					return;
				}

				// Deliver each paced picture before the renderer signal can coalesce a burst.
				this.#onFrame(this, frame);
				this.timestamp.set(timestamp);
				if (this.#codec === decoder && this.#restarted) {
					this.#health ??= new PlaybackHealth(config?.framerate ?? "auto");
					if (this.#health.advance(frame.timestamp)) {
						this.#restarted = undefined;
						this.#health = undefined;
					}
				}
				this.evicted.set(this.consumer?.evicted.peek() ?? false);

				// Trim the decode buffer as frames are rendered
				this.#trimBuffered(timestamp);

				this.frame.update((prev) => {
					prev?.close();
					return frame.clone(); // avoid closing the frame here
				});
			} finally {
				frame.close();
				this.#parked--;
				this.#wakeDecode();
			}
		};

		// A read that joined a running playhead past the last picture shows that one: none comes after it.
		this.#showLast = () => {
			const held = this.#held;
			if (!held || this.#refill?.priming || this.first.peek() !== undefined) return;
			this.#held = undefined;
			const decoder = this.#codec;
			if (decoder) void present(held.frame, this.#generation, decoder);
			else held.frame.close();
		};

		const open = () => {
			const decoder: VideoDecoder = new VideoDecoder({
				output: async (frame: VideoFrame) => {
					// A cancelled codec must not recreate the poster its track already released. Firefox can
					// still deliver output after close().
					if (signal.aborted || this.#codec !== decoder) return frame.close();
					this.#count({ decoded: 1 });
					let timestamp: Duration;
					try {
						timestamp = Duration.micros(frame.timestamp);
					} catch (error) {
						frame.close();
						this.#fail(effect, decoder, error);
						return;
					}
					const generation = this.#generation;
					// Decode the group's preroll for references, but never promote it through the normal
					// handoff slack before the switch point. History holds the latest one, in case it is
					// the picture showing at the start.
					if (
						generation === 0 &&
						this.#start &&
						timestamp.lt(this.#start) &&
						frame.timestamp !== this.#cover
					) {
						if (this.#refill && !this.#late(timestamp) && !this.#opens?.gt(timestamp)) this.#hold(frame);
						else frame.close();
						this.#wakeDecode();
						return;
					}
					if (this.#late(timestamp)) {
						frame.close();
						this.#wakeDecode();
						return;
					}

					const held = this.#release(timestamp);
					if (held) void present(held, generation, decoder);
					await present(frame, generation, decoder);
				},
				error: (error) => this.#fail(effect, decoder, error),
			});
			this.#codec = decoder;
			const onDequeue = () => this.#wakeDecode();
			if (typeof decoder.addEventListener === "function") {
				this.#dequeueListener?.decoder.removeEventListener("dequeue", this.#dequeueListener.listener);
				decoder.addEventListener("dequeue", onDequeue);
				this.#dequeueListener = { decoder, listener: onDequeue };
			}
			return decoder;
		};
		effect.cleanup(() => {
			if (this.#dequeueListener) {
				this.#dequeueListener.decoder.removeEventListener("dequeue", this.#dequeueListener.listener);
				this.#dequeueListener = undefined;
			}
			this.#clearQueue();
			this.#wakeDecode();
			this.#wakeDrain();
			if (this.#codec && this.#codec.state !== "closed") this.#codec.close();
			this.#codec = undefined;
		});

		// The reader probes on only once it handed the codec every frame of the window. When one of them
		// shows from the start but nothing came out, the codec holds it for more input, as one that
		// reorders frames does: drain it and wait on playback, rather than reading past the start. The
		// next group opens on the keyframe a flushed codec requires.
		const refill = this.#refill;
		if (refill) {
			const next = refill.next;
			refill.next = async (media) => {
				if (!media && refill.priming && this.#eligible && this.#codec?.state === "configured") {
					await this.#waitForDrain(signal);
					if (signal.aborted) return false;
					if (refill.priming && this.#codec?.state === "configured") {
						await this.#codec.flush().catch(() => {});
						if (signal.aborted) return false;
					}
					media = !refill.priming;
				}
				return next(media);
			};
		}

		await this.#runTrack(effect, sub, open);
	}

	// Run `task` for this track. A setup or read failure that is not its cancellation is fatal at
	// once. Codec failures are handled by #fail or reported through `fault`, which the decoder latches,
	// with the track's effect closed.
	#spawn(effect: Effect, task: () => Promise<void>): void {
		effect.spawn(async () => {
			try {
				await task();
			} catch (err) {
				if (effect.abort.aborted) return;
				this.fault.set({ kind: "read", error: err instanceof Error ? err : new Error(String(err)) });
				effect.close();
			}
		});
	}

	async #runTrack(effect: Effect, sub: Moq.Track.Subscriber, open: () => VideoDecoder): Promise<void> {
		const resolved = await resolveContainer(this.config, "video", effect.abort);
		if (!resolved || effect.abort.aborted) return;
		const consumer = this.#consume(effect, sub, resolved.format);

		// Combine network jitter buffer with decode buffer
		effect.run((inner) => {
			let network = inner.get(consumer.buffered);
			const decode = inner.get(this.#buffered);
			const pending = inner.get(this.#pending);
			if (pending) {
				// Count the held read toward startup. A gap clears #previous, and
				// only another picture in this same group can extend its duration.
				const { timestamp, duration } = pending.frame;
				const start = this.#previous?.min(timestamp) ?? timestamp;
				const end = duration
					? timestamp.saturatingAdd(duration)
					: timestamp.max(consumer.continuation(pending.group) ?? timestamp);
				network = Container.mergeBufferedRanges(network, [{ start, end }]);
			}
			this.buffered.update(() => Container.mergeBufferedRanges(network, decode));
		});

		// Publish the arrival estimate for the "auto" target.
		effect.run((inner) => this.spread.set(inner.get(consumer.spread)));

		this.#description = resolved.description;
		const decoder = open();
		try {
			this.#configure(decoder);
		} catch (error) {
			// WebCodecs reports unsupported configurations synchronously in some browsers. Treat
			// those exactly like an asynchronous codec error so rendition fallback can run.
			if (decoder.state !== "closed") decoder.close();
			this.#codec = undefined;
			this.fault.set({ kind: "codec", error: error instanceof Error ? error : new Error(String(error)) });
			return;
		}
		this.#pump(effect, consumer, open);
	}

	// Read encoded media from `consumer` without stalling ingress accounting or arrival tracking, and
	// submit it to the codec only while parked + queued pictures stay within `MAX_DECODED`. `open`
	// replaces a codec that failed.
	#pump(effect: Effect, consumer: Container.Consumer, open: () => VideoDecoder): void {
		let latest: bigint | undefined;

		this.#spawn(effect, async () => {
			for (;;) {
				let next: MediaRead | undefined;
				try {
					next = await nextMedia(consumer, effect.abort);
				} catch (err) {
					if (this.broadcast.closed.peek() === undefined) throw err;
					next = undefined;
				}
				if (!next) {
					if (this.broadcast.closed.peek() !== undefined) {
						this.#enqueue({ kind: "drain" });
						this.#wakeDecode();
					}
					break;
				}
				if (next.kind === "finish") {
					if (this.ended.peek() === undefined) this.ended.set(latest ?? 0n);
					this.#enqueue({ kind: "finish", latest });
					this.#wakeDecode();
					break;
				}
				this.#onRead(next, latest);

				// A gap or declared end cuts the decoded span; neither bridges buffered ranges.
				if (next.kind !== "frame") {
					if (next.kind === "gap") {
						this.#recovery.gap();
						if (latest !== undefined) {
							this.#enqueue({ kind: "gap" });
							this.#wakeDecode();
						}
					}
					this.#cut();
					continue;
				}
				const { frame } = next;

				// Leave playable pictures upstream at capacity. A hitch can release every
				// parked picture while the codec still holds their replacements. Only the
				// playhead tells us when the queue is stale. During startup the codec
				// can still drain the queue to produce its first picture. DVR gates below.
				while (
					!this.#refill &&
					this.#head < this.#queue.length &&
					(this.#queue.length - this.#head >= QUEUE_ITEMS ||
						this.#queueBytes + this.#frameBytes(frame) > QUEUE_BYTES) &&
					!this.#trailing()
				) {
					if (!this.sync.playing.peek()) this.#pending.set(next);
					await this.#waitForDequeue(effect.abort);
					if (this.#pending.peek()) this.#pending.set(undefined);
					if (effect.abort.aborted) return;
				}

				// An older keyframe would replace the codec references needed by live deltas. Group
				// starts only grow within a subscription, so neither a hole nor an endpoint
				// resets this guard. Rejected payloads still count as received bytes.
				const stale = latest !== undefined && next.group < latest;
				const accepted = !stale && this.#recovery.accept(frame);
				this.#receive(frame, accepted);
				if (!accepted) continue;
				if (frame.keyframe) this.#truncatedQueue = false;

				// Track decode buffer: frames received and accepted for decode, not yet rendered. Only
				// bridge from the previous frame when no gap or end came between them. Group ids can't
				// answer that: they aren't required to be sequential (some encoders derive them from
				// DTS), so adjacency neither proves continuity nor rules out a gap the consumer skipped,
				// and reporting a skipped span as decoded overstates the buffer.
				this.#extend(frame.timestamp);
				latest = next.group;
				this.#prime(frame);
				this.#enqueue({ kind: "frame", frame });
				this.#boundQueue();
				if (frame.keyframe) this.#skipTrailing();
				this.#wakeDecode();
				if (this.#refill || !this.sync.playing.peek()) await this.#waitForSpace(effect, frame.timestamp);
			}
		});

		this.#spawn(effect, async () => {
			for (;;) {
				while (!effect.abort.aborted && this.#head === this.#queue.length) {
					await this.#waitDecode(effect.abort);
				}
				if (effect.abort.aborted) break;
				const item = this.#queue[this.#head];
				if (!item) throw new Error("missing queued video item");
				if (item.kind === "gap") {
					this.#dequeue();
					this.#holed = true;
					this.#wakeDrain();
					continue;
				}
				if (item.kind === "drain") {
					this.#dequeue();
					this.#wakeDrain();
					const decoder = this.#codec;
					if (decoder?.state === "configured") {
						try {
							await decoder.flush();
						} catch (err) {
							this.#fail(effect, decoder, err);
						}
					}
					if (!effect.abort.aborted) this.exhausted.set(true);
					break;
				}
				if (item.kind === "finish") {
					this.#dequeue();
					this.#wakeDrain();
					await this.#onFinish(effect, item.latest);
					break;
				}
				// Reordered codecs drop decodeQueueSize back to 0 once they ingest an input into their
				// DPB, so they keep receiving input until they emit MAX_DECODED parked VideoFrames.
				while (!effect.abort.aborted && this.#parked + (this.#codec?.decodeQueueSize ?? 0) >= MAX_DECODED) {
					// A picture already decoded waits on the clock instead.
					this.saturated.set(this.#head < this.#queue.length && this.#parked === 0);
					await this.#waitDecode(effect.abort);
				}
				this.saturated.set(false);
				if (effect.abort.aborted) break;
				this.#skipTrailing();
				// #onBreak(), #restart(), and #skipTrailing() can discard the queued timeline while waiting for headroom.
				if (this.#queue[this.#head] !== item) continue;
				this.#dequeue();
				this.#wakeDrain();
				// After a failure every frame before the keyframe was refused, so it opens the replacement.
				const replaced = this.#codec === undefined;
				const decoder = this.#codec ?? open();
				try {
					if (replaced) {
						this.#resetPending = false;
						this.#holed = false;
						this.#configure(decoder);
					} else this.#resetAtKeyframe(decoder, item.frame);
					this.#submit(decoder, item.frame);
				} catch (err) {
					// A corrupt keyframe that opens the codec throws in Chrome rather than calling its `error`.
					this.#fail(effect, decoder, err);
				}
			}
		});
	}

	// Drop an old complete prefix when live decode is blocked. Keep the newest keyframe when one
	// exists so every retained delta still has references, and mark the discarded span as a hole.
	#boundQueue(): void {
		if (this.#refill) return;
		const soft = Math.ceil(this.sync.out.maxDelay.peek().add(Container.DELAY_MAX).asSecs() * QUEUE_FPS);
		const count = this.#queue.length - this.#head;
		const keyframe = this.#newestKey;
		// The soft limit only evicts complete prefixes. Replaying a GOP when nothing
		// was lost would invent a hole and discard its valid leading B-pictures.
		if (count <= QUEUE_ITEMS && this.#queueBytes <= QUEUE_BYTES) {
			if (count <= soft || keyframe <= this.#head) return;
			const trailing = this.#trailing();
			if (!trailing || keyframe <= trailing.index) return;
		}

		const kept = this.#takeQueue(keyframe < 0 ? this.#queue.length : keyframe);
		const buffers = new Set<ArrayBufferLike>();
		let bytes = 0;
		let length = 0;
		for (const item of kept) {
			if (item.kind === "frame") {
				bytes += this.#frameBytes(item.frame, buffers);
				buffers.add(item.frame.payload.buffer);
			}
			if (bytes > QUEUE_BYTES || length === QUEUE_ITEMS) break;
			length++;
		}
		const truncated = length < kept.length;
		kept.length = length;
		this.#afterLoss(kept);
		if (keyframe < 0 || truncated) {
			this.#cut();
			this.#recovery.restart();
			if (truncated) this.#truncatedQueue = true;
		}
	}

	#frameBytes(
		frame: Container.ReceivedFrame,
		held: ReadonlySet<ArrayBufferLike> | ReadonlyMap<ArrayBufferLike, number> = this.#buffers,
	): number {
		// A LOC view pins its whole transport chunk, but several pictures can share it.
		const buffer = frame.payload.buffer;
		return QUEUE_FRAME_OVERHEAD + (held.has(buffer) ? 0 : buffer.byteLength);
	}

	#enqueue(item: QueueItem): void {
		// Consecutive gaps have identical decode effects. Bound them even without a frame.
		if (item.kind === "gap" && this.#queue.at(-1)?.kind === "gap") return;
		// Compact only on append and only once at least as many slots have already been
		// released as remain. A dequeue releases its payload immediately in constant time.
		if (this.#head > 0 && this.#head * 2 >= this.#queue.length) {
			this.#queue = this.#queue.slice(this.#head);
			if (this.#newestKey >= 0) this.#newestKey -= this.#head;
			this.#head = 0;
		}
		this.#queue.push(item);
		if (item.kind !== "frame") return;
		this.#queueBytes += this.#frameBytes(item.frame);
		const buffer = item.frame.payload.buffer;
		this.#buffers.set(buffer, (this.#buffers.get(buffer) ?? 0) + 1);
		if (item.frame.keyframe) this.#newestKey = this.#queue.length - 1;
	}

	#dequeue(): void {
		const item = this.#queue[this.#head];
		if (item?.kind === "frame") {
			const buffer = item.frame.payload.buffer;
			const count = this.#buffers.get(buffer);
			if (!count) throw new Error("missing queued video buffer");
			if (count === 1) this.#buffers.delete(buffer);
			else this.#buffers.set(buffer, count - 1);
			this.#queueBytes -= this.#frameBytes(item.frame);
		}
		if (this.#head === this.#newestKey) this.#newestKey = -1;
		this.#queue[this.#head++] = undefined;
		if (this.#head === this.#queue.length) this.#clearQueue();
	}

	#takeQueue(start: number): QueueItem[] {
		const kept = this.#queue.slice(start) as QueueItem[];
		this.#clearQueue();
		return kept;
	}

	#clearQueue(): void {
		this.#queue.length = 0;
		this.#head = 0;
		this.#newestKey = -1;
		this.#queueBytes = 0;
		this.#buffers.clear();
	}

	#wakeDecode(): void {
		const wake = this.#decodeWake;
		this.#decodeWake = undefined;
		wake?.();
	}

	#waitDecode(signal: AbortSignal): Promise<void> {
		if (signal.aborted) return Promise.resolve();
		return new Promise((resolve) => {
			const done = () => {
				signal.removeEventListener("abort", done);
				if (this.#decodeWake === done) this.#decodeWake = undefined;
				resolve();
			};
			this.#decodeWake = done;
			signal.addEventListener("abort", done, { once: true });
		});
	}

	#wakeDrain(): void {
		if (this.#head < this.#queue.length && this.#refill?.priming) return;
		const wake = this.#drainWake;
		this.#drainWake = undefined;
		wake?.();
	}

	async #waitForDrain(signal: AbortSignal): Promise<void> {
		while (this.#head < this.#queue.length && this.#refill?.priming && !signal.aborted) {
			await this.#waitForDequeue(signal);
		}
	}

	#waitForDequeue(signal: AbortSignal): Promise<void> {
		if (signal.aborted) return Promise.resolve();
		return new Promise((resolve) => {
			const done = () => {
				signal.removeEventListener("abort", done);
				if (this.#drainWake === done) this.#drainWake = undefined;
				resolve();
			};
			this.#drainWake = done;
			signal.addEventListener("abort", done, { once: true });
		});
	}

	// Decoded pictures park until startup releases, so leave further media encoded upstream once this
	// track covers its floor, or once `timestamp` sits the max delay past the opening picture: the
	// most any held frame may lead the playhead, which startup anchors there. Holes keep coverage
	// short without bound, so only the second limit bounds the parked pictures.
	async #waitForSpace(effect: Effect, timestamp: Duration): Promise<void> {
		if (this.sync.playing.peek()) {
			// Range.end includes its entire group, which may span many windows.
			await this.sync.waitForWindow(timestamp.saturatingSub(this.sync.out.maxDelay.peek()), effect.abort);
			return;
		}
		// Some codecs need more input before their first output. Do not park that input
		// behind a gate that needs the very picture the decoder has not produced yet.
		const first = this.first.peek();
		if (first === undefined) return;
		const filled = (get: <T>(signal: Getter<T>) => T) => {
			const span = startupSpan(get(this.#buffered), first);
			return (
				span.end.saturatingSub(span.start).ge(get(this.sync.out.delay)) ||
				timestamp.saturatingSub(first).ge(get(this.sync.out.maxDelay))
			);
		};
		if (!filled((signal) => signal.peek())) return;
		const waiting = new Effect();
		const refill = new Once<true>();
		waiting.run((inner) => {
			// An adaptive floor can rise while another track fills. Resume decoding to reach it,
			// rather than waiting on a clock whose startup now needs more video.
			if (refill.peek() === undefined && !filled((signal) => inner.get(signal))) refill.set(true);
		});
		try {
			// Wait on the first picture, which is due the moment startup releases, so decoding
			// resumes with the whole floor still ahead instead of once it has played out.
			await effect.race([refill, this.clock.wait(first, waiting.abort)]);
		} finally {
			waiting.close();
		}
	}

	// A container gap keeps the clock, and the codec unless the media resumes at or below a picture
	// already fed to it (see #resetAtKeyframe): resetting at every gap would visibly stall each group
	// whose tail a zero max delay gave up on. Only a declared end followed by a later group establishes
	// another timeline; a marker from older history cannot end live media.
	#onRead(read: Container.Read, latest: bigint | undefined): void {
		if (read.kind === "gap") {
			// Gap handling runs in decode order via #queue so #resetAtKeyframe sees #holed
			// against the exact #submitted frontier.
		} else if (read.kind === "end") {
			// A live join can replay the marker from before the picture we're still showing.
			if (this.#resume && read.end.lt(this.#resume)) return;
			if (latest === undefined || read.group >= latest) this.ended.set(read.group);
		} else {
			const ended = this.ended.peek();
			if (ended === undefined || read.group <= ended) return;
			this.ended.set(undefined);
			this.#onBreak();
		}
	}

	// The publisher finished the track, which ends it like a declared end. Drain the pictures the codec
	// still holds, and mark it finished once the clock reaches the last one.
	async #onFinish(effect: Effect, latest: bigint | undefined): Promise<void> {
		if (effect.abort.aborted) return;
		if (this.ended.peek() === undefined) this.ended.set(latest ?? 0n);
		// Startup reads a finish without a picture as nothing to start, so drain the codec first: a
		// seek near the end reads the whole rest of the track before its first picture comes out.
		const decoder = this.#codec;
		// Whether everything after a failure was refused, with no keyframe left to restart at.
		const refused = decoder === undefined;
		if (decoder?.state === "configured") {
			try {
				await decoder.flush();
			} catch (err) {
				this.#fail(effect, decoder, err);
			}
		}
		if (effect.abort.aborted) return;
		// Losing only the last pictures to the drain is still an end, unless there were no others.
		if (!this.#codec && this.#restarted && (refused || this.first.peek() === undefined)) {
			this.fault.set({ kind: "codec", error: this.#restarted });
			effect.close();
			return;
		}
		this.#showLast?.();
		this.finish.set("read");
		// Nothing shows past a declared end, though the codec may have read on to it.
		const last =
			this.#windowEnd === undefined ? this.#submitted : this.#submitted?.min(Duration.micros(this.#windowEnd));
		if (last !== undefined) await this.clock.wait(last, effect.abort);
		if (!effect.abort.aborted) this.finish.set("played");
	}

	// A fresh timeline invalidates parked pictures and its previous decoded span. The held picture
	// stays until the new keyframe renders; the codec resets before that keyframe is decoded.
	#onBreak(): void {
		this.#health = undefined;
		this.#generation++;
		this.#onRestart(this);
		this.#resume = undefined;
		this.#holed = false;
		this.#clearQueue();
		this.#wakeDecode();
		this.#wakeDrain();
		this.first.set(undefined);
		this.timestamp.set(undefined);
		this.#buffered.set([]);
		// Restarts video's timeline, leaving audio's.
		this.clock.reset();
		this.#meter.reset();
		this.#resetPending = true;
	}

	// `decoder` failed, however it said so: its `error` callback, a throw, or a rejected flush. The first
	// failure restarts it, and the next is final. A codec already out of use has nothing left to say.
	#fail(effect: Effect, decoder: VideoDecoder, err: unknown): void {
		if (effect.abort.aborted || this.#codec !== decoder) return;
		if (this.#dequeueListener?.decoder === decoder) {
			decoder.removeEventListener("dequeue", this.#dequeueListener.listener);
			this.#dequeueListener = undefined;
		}
		this.#codec = undefined;
		this.#health = undefined;
		if (decoder.state !== "closed") decoder.close();
		const error = err instanceof Error ? err : new Error(String(err));
		if (this.#restarted) {
			this.fault.set({ kind: "codec", error });
			effect.close();
			return;
		}
		this.#restarted = error;
		this.#count({ errors: 1 }, (stats) => ({ errors: stats.errors + 1 }));
		console.warn("video decoder failed, restarting at the next keyframe", this.track, error);
		this.#restart();
	}

	// The codec failed, taking the pictures inside it. Keep the subscription, the clock, and whatever is
	// queued from the next keyframe on, which opens the replacement.
	#restart(): void {
		const queue = this.#takeQueue(this.#head);
		this.#recovery.restart();
		this.#cut();
		this.#buffered.set([]);
		this.#eligible = false;
		this.#cover = undefined;
		this.#drop();
		for (const item of queue) {
			if (item.kind === "gap") {
				this.#recovery.gap();
				this.#cut();
			} else if (item.kind === "frame") {
				if (!this.#recovery.accept(item.frame)) continue;
				this.#extend(item.frame.timestamp);
				this.#prime(item.frame);
			}
			this.#enqueue(item);
		}
		if (this.#truncatedQueue) {
			this.#cut();
			this.#recovery.restart();
		}
		this.#wakeDecode();
		this.#wakeDrain();
	}

	// A queued picture is stale only once it trails the playout clock by more than maxDelay.
	#trailing(): { index: number; now: Duration } | undefined {
		const now = this.sync.now();
		if (now === undefined) return;
		// #enqueue coalesces consecutive gaps.
		const index = this.#queue[this.#head]?.kind === "gap" ? this.#head + 1 : this.#head;
		const head = this.#queue[index];
		if (head?.kind !== "frame") return;
		if (!now.saturatingSub(head.frame.timestamp).gt(this.sync.out.maxDelay.peek())) return;
		return { index, now };
	}

	// Skip stale live video to the newest queued keyframe at or before `now`, or the earliest
	// one after it if none is at or before it. Never cut mid-GOP.
	#skipTrailing(): void {
		if (this.#refill || this.#newestKey <= this.#head) return;
		const trailing = this.#trailing();
		if (!trailing) return;
		const { index: headIndex, now } = trailing;

		let atOrBefore: { index: number; timestamp: Duration } | undefined;
		let after: { index: number; timestamp: Duration } | undefined;
		for (let i = headIndex; i < this.#queue.length; i++) {
			const item = this.#queue[i];
			if (!item || item.kind === "finish" || item.kind === "drain") break;
			if (item.kind !== "frame" || !item.frame.keyframe) continue;
			const { timestamp } = item.frame;
			if (timestamp.le(now)) {
				if (atOrBefore === undefined || timestamp.ge(atOrBefore.timestamp)) {
					atOrBefore = { index: i, timestamp };
				}
			} else if (after === undefined || timestamp.lt(after.timestamp)) {
				after = { index: i, timestamp };
			}
		}

		const target = (atOrBefore ?? after)?.index;
		if (target === undefined || target <= headIndex) return;

		this.#afterLoss(this.#takeQueue(target));
	}

	#afterLoss(kept: QueueItem[]): void {
		this.#holed = true;
		this.#recovery.gap();
		this.#cut();
		this.#clipBuffered(this.#submitted);
		for (const item of kept) {
			if (item.kind === "gap") {
				this.#recovery.gap();
				this.#cut();
			} else if (item.kind === "frame") {
				if (!this.#recovery.accept(item.frame)) continue;
				this.#extend(item.frame.timestamp);
			}
			this.#enqueue(item);
		}
	}

	// Re-prime at a keyframe after a timeline restart, or a hole that resumes at or below a picture already fed
	// to the codec, dropping pictures still queued there: one could sit above the new keyframe and
	// late-reject it. A delta may continue a group that a max-delay hole interrupted and still need its
	// references; resetting before it would make WebCodecs require a key chunk. An output callback that
	// already holds a frame stays parked on Sync; only a new timeline invalidates its clock epoch.
	#resetAtKeyframe(decoder: VideoDecoder, frame: Container.ReceivedFrame): void {
		const rewound = this.#holed && this.#submitted !== undefined && frame.timestamp.le(this.#submitted);
		this.#holed = false;
		if (!this.#resetPending && !rewound) return;
		this.#resetPending = false;
		// A closed decoder throws on reset.
		if (!frame.keyframe || decoder.state === "closed") return;
		decoder.reset();
		this.#configure(decoder);
	}

	// Feed `frame` to the codec, noting the newest timestamp it holds.
	#submit(decoder: VideoDecoder, frame: Container.ReceivedFrame): void {
		this.#submitted = this.#submitted?.max(frame.timestamp) ?? frame.timestamp;
		decoder.decode(
			new EncodedVideoChunk({
				type: frame.keyframe ? "key" : "delta",
				data: frame.payload,
				timestamp: frame.timestamp.asMicros(),
			}),
		);
	}

	// While a history startup primes, note the picture whose duration covers its start, the stretch
	// each picture is fed in, and whether the codec holds one that shows. Priming ends once such a
	// picture comes out. A switch hands over after its start instead.
	#prime(frame: Container.ReceivedFrame): void {
		const refill = this.#refill;
		if (!refill?.priming) return;
		const start = this.#start;
		if (!start) {
			refill.priming = false;
			return;
		}
		const { timestamp, duration } = frame;
		if (timestamp.ge(start)) this.#eligible = true;
		else if (this.#opens?.gt(timestamp)) return;
		else if (duration) {
			// A known duration settles whether it covers the start; it never waits on the next picture.
			if (timestamp.add(duration).gt(start)) {
				this.#cover = timestamp.asMicros();
				this.#eligible = true;
			}
			return;
		}
		this.#stretches.set(timestamp.asMicros(), this.#cuts);
	}

	// Keep `frame`, the latest picture out of the codec before the start, in place of the previous one.
	#hold(frame: VideoFrame): void {
		this.#drop();
		this.#held = { frame, stretch: this.#stretches.get(frame.timestamp) };
	}

	// The held picture, if it shows at the start now that `timestamp` came out after it: past the start
	// with nothing cut between, and no picture whose duration covers the start. Otherwise drop it.
	#release(timestamp: Duration): VideoFrame | undefined {
		const held = this.#held;
		if (!held) return undefined;
		this.#held = undefined;
		const start = this.#start;
		const shows =
			start !== undefined &&
			timestamp.gt(start) &&
			this.#cover === undefined &&
			held.stretch !== undefined &&
			held.stretch === this.#stretches.get(timestamp.asMicros());
		if (shows) return held.frame;
		held.frame.close();
		return undefined;
	}

	#drop(): void {
		this.#held?.frame.close();
		this.#held = undefined;
	}

	// Whether a picture at `timestamp` is behind the one already rendered.
	#late(timestamp: Duration): boolean {
		const rendered = this.timestamp.peek() ?? this.#resume;
		return rendered !== undefined && timestamp.le(rendered);
	}

	#configure(decoder: VideoDecoder): void {
		this.#submitted = undefined;
		decoder.configure({
			codec: this.config.codec,
			description: this.#description,
			...displayAspect(this.config),
			optimizeForLatency: this.config.optimizeForLatency,
			hardwareAcceleration: hardwareAcceleration(this.config),
			// @ts-expect-error Only supported by Chrome, so the renderer has to flip manually.
			flip: false,
		});
	}

	// Media was lost here: nothing after it continues the buffer, or is covered by the picture before it.
	#cut(): void {
		this.#previous = undefined;
		this.#cuts++;
	}

	// Extend the decode buffer to a frame accepted for decode.
	#extend(timestamp: Duration): void {
		if (this.#previous !== undefined) this.#addBuffered(this.#previous, timestamp);
		this.#previous = timestamp;
	}

	// Add a range to the decode buffer (decoded, waiting to render)
	#addBuffered(start: Duration, end: Duration): void {
		if (start.gt(end)) return;

		// A new array of new ranges, since the merged copy hands them to `buffered` by reference.
		this.#buffered.update((current) => {
			// Merge into the first range it overlaps.
			const i = current.findIndex((range) => range.start.le(end) && range.end.ge(start));
			if (i >= 0) {
				const range = current[i];
				return current.with(i, { start: range.start.min(start), end: range.end.max(end) });
			}
			return [...current, { start, end }].sort((a, b) => a.start.cmp(b.start));
		});
	}

	// Drop decoded ranges past `end` (the last timestamp submitted to the codec) when queued frames
	// are skipped, so skipped spans are not reported as decoded.
	#clipBuffered(end: Duration | undefined): void {
		if (end === undefined) {
			this.#buffered.set([]);
			return;
		}
		this.#buffered.update((current) => {
			const clipped: Container.BufferedRanges = [];
			for (const range of current) {
				if (range.start.ge(end)) continue;
				clipped.push({ start: range.start, end: range.end.min(end) });
			}
			return clipped;
		});
	}

	// Trim the decode buffer up to the rendered timestamp
	#trimBuffered(timestamp: Duration): void {
		this.#buffered.update((current) => {
			// Drop the ranges that ended before `timestamp` and clip the first one left.
			const i = current.findIndex((range) => range.end.ge(timestamp));
			if (i < 0) return [];
			const first = current[i];
			return [{ start: first.start.max(timestamp), end: first.end }, ...current.slice(i + 1)];
		});
	}

	close(): void {
		this.#signals.close();

		this.frame.update((prev) => {
			prev?.close();
			return undefined;
		});
	}
}
