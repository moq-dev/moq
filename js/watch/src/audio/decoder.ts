import * as Browser from "@moq/browser";
import { Duration, Instant, now, type Wall, yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import type * as Moq from "@moq/net";
import {
	type Computed,
	Derived,
	Effect,
	type Getter,
	getter,
	type Inputs,
	type Readonlys,
	race,
	Signal,
} from "@moq/signals";
import { hosted } from "../assets.ts";
import type { BroadcastReader } from "../broadcast.ts";
import { resolveContainer } from "../container.ts";
import { arrivedAt, type Correction, type Counter, type Key, type Received, Tally } from "../feedback.ts";
import { audioStalled, type Cause, PlaybackHealth } from "../flow.ts";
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
	ticksAt,
} from "../media.ts";
import { DELAY_MAX, FOLLOW, isAutoDelay, type Sync, type Track } from "../sync.ts";
import { AudioBuffer, holeWait } from "./buffer.ts";
import {
	type DecoderConfig,
	decoderDescription,
	frameDuration,
	type PlaybackIdentity,
	packetDuration,
	playbackIdentity,
} from "./config.ts";
import { Handover } from "./handover.ts";
import { bound, maxDelay, playoutDelay, ringCapacity, ringHold } from "./latency.ts";
import { Order } from "./order.ts";
// A blob: URL, or a hosted file when assets() is set; see vite-plugin-worklet.
import RenderWorklet from "./render-worklet.ts?worklet";
import type { Source } from "./source.ts";
import { Terminal } from "./terminal.ts";

type FrameRead = Extract<Container.Read, { kind: "frame" }>;

// Ranges this close are adjacent: the tolerance for float precision.
const ADJACENT = Duration.millis(1);

type Queued = {
	// In microseconds.
	newest: number | undefined;
	buffered: Container.BufferedRanges;
};

/** Signals the decoder reads. */
export type DecoderInput = {
	/** Whether to download the audio track. Defaults to true. */
	enabled: Getter<boolean>;
	/**
	 * Delivery priority of the audio track against the connection's other subscriptions, in
	 * `-128..=127` with higher sent first. Defaults to `Catalog.PRIORITY.audio`.
	 */
	priority: Getter<number>;
};

/** Constructor properties for {@link Decoder}. */
export type DecoderProps = Inputs<DecoderInput> & {
	/** Rendition selector supplying encoded audio. */
	source: Source;
	/** Shared playback clock. */
	sync: Sync;
};

/** Signals the decoder derives. */
export type DecoderOutput = {
	/**
	 * Why audio cannot play: a fatal decode failure, cleared when another source is selected, or an audio
	 * graph that failed to load, cleared when it is rebuilt.
	 */
	error: Getter<Error | undefined>;
	/** The AudioContext playback renders through, once created. */
	context: Getter<AudioContext | undefined>;

	/**
	 * The root of the audio graph, for custom visualizations. Typed as `AudioNode` to match the
	 * publisher's audio root.
	 */
	root: Getter<AudioNode | undefined>;

	/** The rate playback renders at in Hz, the device's, once the AudioContext exists. */
	sampleRate: Getter<number | undefined>;
	/** Cumulative decode counters, or undefined before any. */
	stats: Getter<Stats | undefined>;

	/** The playback timestamp sounding at the speaker, as of the worklet's last report. */
	timestamp: Getter<Duration | undefined>;

	/**
	 * Whether audio wants to play but the browser holds its AudioContext, as blocked autoplay does until
	 * a user gesture. The ring reports `stalled` meanwhile, though nothing is buffering.
	 */
	blocked: Getter<boolean>;

	/**
	 * Whether the audio buffer is stalled (waiting to fill). A silence the publisher declared, such as
	 * a push-to-talk mute, is not a stall, nor is the one between a live `reset()` and the next frame.
	 */
	stalled: Getter<boolean>;

	/** Whether the publisher finished the selected rendition and the clock reached the end of its audio. */
	ended: Getter<boolean>;

	/** Combined buffered ranges (network jitter + decode buffer) */
	buffered: Getter<Container.BufferedRanges>;

	/**
	 * The latest arrival jitter measured while decoding: how much buffer late frames need, excluding
	 * the codec frame and any advertised floor. A rendition read from the same path continues the
	 * outgoing estimate, since it measures the path. Undefined while not decoding.
	 */
	jitter: Getter<Duration | undefined>;
};

/** Cumulative audio statistics since the decoder started. */
export interface Stats {
	/** Number of encoded frames received. */
	frames: number;
	/** Number of encoded bytes received. */
	bytes: number;
	/** How many times playback ran dry mid-stream; a rising count means the delay is too low. */
	underruns: number;
	/** How many times playback skipped ahead, dropping buffered audio rather than playing it faster. */
	skips: number;
	/** Media those skips dropped unplayed, less declared silence. */
	trimmed: Duration;
	/** Media the time stretch removed by playing faster. */
	accelerated: Duration;
	/** Frames that arrived after their playout time. */
	late: number;
	/** Codec failures, including transient failures that recovered and fatal rendition failures. */
	errors: number;
	/** Times playback stalled waiting for audio once it had played. */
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
const EMPTY: Stats = {
	frames: 0,
	bytes: 0,
	underruns: 0,
	skips: 0,
	trimmed: Duration.ZERO,
	accelerated: Duration.ZERO,
	late: 0,
	errors: 0,
	stalls: 0,
	stalled: Duration.ZERO,
};

// What a decode attempt reads, and where its counts go.
type Attempt = {
	effect: Effect;
	active: Signal<boolean>;
	// What it decodes into the ring, from the first media it admits until a reset or its own end.
	utterance?: Utterance;
	// Catalog-declared exclusive end in microseconds. This is live state and may tighten in place.
	end?: number;
	identity: string;
	order: Moq.Track.Order;
	// The DVR origin it reads from, so a seek replaces it.
	origin?: number;
	// Where a history read starts playing, in microseconds. Audio before it only primes the codec.
	playhead?: number;
	// Where a same-identity live reconnect resumes playing, in microseconds. Earlier audio only primes.
	resume?: number;
	// Set once the transport ended after draining all buffered media.
	exhausted?: boolean;
	// Catalog delay and jitter held while this attempt drains across a transient session loss.
	catalogDelay?: number;
	catalogJitter?: Duration;
	frame?: Duration;
	priming: Signal<Duration>;

	config: DecoderConfig;
	failure: Signal<Error | undefined>;
	// A codec escalation has already been counted by its first transient failure.
	escalate: (error: Error) => void;
	path: Moq.Path.Valid;
	broadcast: Moq.Broadcast.Consumer;
	key: Key;
	// A live observer can come and go while the ordered delivery subscription stays open.
	observer?: Getter<Moq.Track.Subscriber | undefined>;
	read: Moq.Track.Subscriber;
	// Where the read started against its join, and the latest frame it read.
	place: Signal<Container.Place | undefined>;
	reached?: Position;
	// Live only: what this track dropped, which outlives the attempt. See #drop.
	cursor?: Cursor;
	// Whether a reset dropped media this attempt read, so what it admits next has no preroll behind it.
	cut?: boolean;
	refill?: Container.ConsumerProps["refill"];
};

// Everything one utterance owns. A reset closes it, releasing each wait the decode loop is parked in,
// while the attempt's subscription reads on into the next one.
type Utterance = {
	attempt: Attempt;
	effect: Effect;
	terminal: Terminal;
	order: Order<FrameRead>;
	codec: CodecControl;
	// Where the PCM written so far ends, in microseconds.
	written?: number;
	expected?: Duration;
	resample?: { rate: number; channels: number; converter: Browser.Resampler };
	// Whether a declared end is waiting to hand over. See #yield.
	yielding?: boolean;
	// While pending, when its first frame arrived, the latest, and the earliest reference among them, in
	// milliseconds.
	trail?: { since: number; latest: number; least: number };
};

type CodecControl = {
	config: AudioDecoderConfig;
	current?: AudioDecoder;
	restarted?: Error;
	health?: PlaybackHealth;
	open: () => AudioDecoder | undefined;
	fail: (decoder: AudioDecoder, error: unknown) => void;
	wake?: () => void;
};

// A frame by its group and how many of the group's frames lead up to and include it, which every
// subscription to the track counts alike.
type Position = { group: bigint; frames: number };

// How far one track of one broadcast was received, and what a reset dropped of it.
type Cursor = {
	path: Moq.Path.Valid;
	identity: Moq.Identity.Valid | Moq.Broadcast.Consumer["closed"];
	track: string;
	received?: Position;
	// The last reset, and the furthest frame it dropped.
	reset?: Instant;
	dropped?: Position;
};

// The newest container consumer, the path it reads, and its codec, whose estimate a replacement
// continues.
type Consumed = { path: Moq.Path.Valid; codec: string; consumer: Container.Consumer };

// What the decoder does with the selected rendition. Only a running rendition counts a stall.
type Phase =
	// Not decoding. A stop keeps the last consumer, so a rendition resumed after a pause or a mute
	// continues its estimate: the listener's stop says nothing about the path.
	| { kind: "stopped"; consumer?: Consumed }
	// Decoding the rendition at `key` into the ring, which an underrun or a stall is counted against.
	| { kind: "running"; key: Key; consumer?: Consumed }
	// Only a retention failure can recover on the same source when its delay changes.
	| { kind: "failed"; failure: Failure & { maxAge?: Duration } };

/**
 * Downloads audio from a track and emits it to an AudioContext.
 *
 * The user is responsible for hooking up audio to speakers, an analyzer, etc.
 */
export class Decoder {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<DecoderInput>;
	/** The source picking the rendition to decode. */
	readonly source: Source;
	/** The clock that schedules playback. */
	readonly sync: Sync;
	// Audio's hold on the clock: its target, startup span, and arrivals.
	readonly #track: Track;

	// The rendition's fatal decode failure, which lasts until another source is selected.
	readonly #undecodable = new Signal<Error | undefined>(undefined);
	// Why the audio graph failed to load, which lasts until #runWorklet builds another.
	readonly #unrenderable = new Signal<Error | undefined>(undefined);

	readonly #out = {
		error: new Derived([this.#unrenderable, this.#undecodable], (graph, decode) => graph ?? decode),
		context: new Signal<AudioContext | undefined>(undefined),
		root: new Signal<AudioNode | undefined>(undefined),
		sampleRate: new Signal<number | undefined>(undefined),
		stats: new Signal<Stats | undefined>(undefined),
		timestamp: new Signal<Duration | undefined>(undefined),
		blocked: new Signal(false),
		stalled: new Signal<boolean>(true),
		ended: new Signal<boolean>(false),
		buffered: new Signal<Container.BufferedRanges>([]),
		jitter: new Signal<Duration | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<DecoderOutput> = this.#out;

	// Decode buffer: audio sent to worklet but not yet played
	#decodeBuffered = new Signal<Container.BufferedRanges>([]);
	// The publisher finishing the running rendition: "read" once every frame is decoded, then "played"
	// once the clock reached the end of its audio.
	#finish = new Signal<"read" | "played" | undefined>(undefined);
	// Whether the running subscription's media all arrived, its track finished. The decode loop reads
	// the finish only past the frames admission holds back, which wait on startup.
	#complete = new Signal(false);
	// The opening ends before a silence too long to buffer alongside it.
	#draining = new Signal(false);
	#starved = new Signal(false);
	#suspended = new Signal(false);
	#queued = new Signal<Container.BufferedRanges | undefined>(undefined);

	// Audio ring bridging the main thread and the worklet.
	#ring = new Signal<AudioBuffer | undefined>(undefined);

	// Once the first rendition arrives the output layout stays fixed for the graph's lifetime.
	#channels = new Signal<number | undefined>(undefined);

	// The rendition is absent and the ring has drained its tail, so the graph has nothing to play.
	readonly #idle: Computed<boolean>;

	// Only the active attempt owns the shared clock, ring and admission accounting.
	#active?: Attempt;
	#pending = new Signal<Attempt | undefined>(undefined);
	// The latest track read and the one it replaces, kept while neither is, so a reset and the
	// subscription after it agree on what was dropped.
	#cursors: Cursor[] = [];
	// Whether a reset dropped what was received and no frame arrived since.
	#interrupted = new Signal(false);
	// Whether the next utterance is yet to arrive. History reads on from where it is, so it waits for none.
	readonly #waiting: Getter<boolean>;
	// Whether the broadcast's audio ever played, so what follows a reset is silence, not a startup.
	#played = false;

	// The live observer's max delay: the shared budget, raised to the delay plus the estimator's ceiling.
	#observeMaxDelay = new Signal<Duration>(Duration.ZERO);
	// The ordered reader's max delay, how long it waits for a missing group before reporting a gap:
	// each joining attempt adds its own priming span until it reaches playable media.
	#readMaxDelay = new Signal<Duration>(Duration.ZERO);
	// The ordered reader's delay: the join's lag (the shared max delay) to start at, and its max. Its
	// warmup reaches the start further back, to the media the decoder primes on. The subscription
	// keeps groups longer than this as it joins: see subscribeMedia.
	#delay = new Signal<Container.Delay>({});
	// The same live join with a coarser expiry while following a group.
	#upstream = new Signal<Container.Delay>({});

	// The codec's frame duration: the catalog constant, refined by each frame's own duration.
	#frame = new Signal<Duration | undefined>(undefined);

	// Which subscription the ring's buffered samples came from. See #runDecoder.
	#handover = new Handover();

	// The broadcast the ring's timeline belongs to, and the `closed` of the handle that read it. See
	// #runDecoder.
	#stream?: {
		broadcast: BroadcastReader;
		requestedPath: Moq.Path.Valid;
		requestedOrigin?: Moq.Origin.Reader;
		path: Moq.Path.Valid;
		routeIdentity?: Moq.Identity.Valid;
		catalogIdentity?: Moq.Identity.Valid;
		catalogClosed?: Moq.Broadcast.Consumer["closed"];
		identity: Moq.Identity.Valid | Moq.Broadcast.Consumer["closed"];
		closed: Moq.Broadcast.Consumer["closed"];
		origin?: number;
	};
	// Furthest PCM end written to the ring on the current stream, in microseconds.
	#written?: number;

	#signals = new Effect();
	#phase = new Signal<Phase>({ kind: "stopped" });

	readonly #exhausted = new Signal<Exhausted | undefined>(undefined);
	/**
	 * The catalog snapshot this decoder has nothing to start from: its source selected nothing there
	 * (absent), or the rendition it selected finished without audio (finished). A disabled decoder
	 * holding a selection judges nothing, since it may still play once enabled. @internal
	 */
	readonly exhausted: Getter<Exhausted | undefined> = this.#exhausted;
	readonly #running: Computed<boolean>;

	// Whether the media due next aged out, and whether a frame waits on the codec.
	#evicted = new Signal(false);
	#saturated = new Signal(false);
	/**
	 * What the next audio waits on, which explains a stall while there is one. Undefined while no audio
	 * graph is there to play it. @internal
	 */
	readonly cause: Getter<Cause | undefined>;

	// What each rendition delivered, for the feedback a viewer reports.
	#tally = new Tally();

	// The catalog fields that require a replacement subscription or decoder.
	readonly #identity: Computed<PlaybackIdentity | undefined>;

	constructor(props: DecoderProps) {
		this.in = {
			enabled: getter(props?.enabled ?? true),
			priority: getter(props?.priority ?? Catalog.PRIORITY.audio),
		};

		this.source = props.source;
		this.sync = props.sync;
		this.#waiting = new Derived([this.#interrupted, this.sync.mode], (cut, mode) => cut && mode === "live");
		this.cause = new Derived([this.#ring, this.#evicted, this.#saturated], (ring, evicted, saturated) => {
			if (!ring) return undefined;
			return evicted ? "evicted" : saturated ? "decoder" : "network";
		});
		// The "auto" playout target this track needs, per doc/concept/audio-jitter/SPEC.md.
		const playout = this.#signals.computed((effect) => {
			const measured = effect.get(this.#out.jitter);
			if (measured === undefined) return undefined;
			const active = !effect.get(this.source.out.catalog) && effect.get(this.#running) ? this.#active : undefined;
			const delay = effect.get(this.source.out.config)?.delay ?? active?.catalogDelay;
			const ring = effect.get(this.#ring);
			return playoutDelay({
				measured,
				advertised: effect.get(this.source.out.jitter) ?? active?.catalogJitter,
				frame: effect.get(this.#frame),
				delay: delay !== undefined ? Duration.millis(delay) : undefined,
				// Audio is placed on the clock where it is heard, so video waits for the output too.
				output: ring ? effect.get(ring.output) : undefined,
			});
		});
		const startup = this.#signals.computed((effect) => {
			if (!effect.get(this.in.enabled)) return undefined;
			if (effect.get(this.source.pending)) return null;
			if (!effect.get(this.source.out.config)) return undefined;
			// Nobody knows when the utterance after a reset comes, so video does not wait for it.
			if (effect.get(this.#waiting)) return undefined;
			// Audio that failed never fills, so nothing else waits for it.
			if (effect.get(this.#out.error)) return undefined;
			// A rendition the publisher finished grows no further, so its span is ready however short, and
			// one that finished without audio has nothing to start.
			const finish = effect.get(this.#finish);
			const span = effect.get(this.#decodeBuffered)[0];
			if (!span) return finish ? undefined : null;
			// Deep targets stay encoded, so count the audio queued past the decoded span. Sum it across
			// holes: a lost packet must not hold startup, and the missing audio is not counted as buffered.
			let queued = Duration.ZERO;
			for (const range of effect.get(this.#queued) ?? []) {
				queued = queued.add(range.end.saturatingSub(range.start.max(span.end)));
			}
			// The ring holds the delay less the output latency, which the speaker covers: the opening
			// sounds that much after it renders, so it comes due then rather than being skipped.
			const delay = effect.get(this.sync.out.delay);
			const ring = effect.get(this.#ring);
			if (ring) effect.get(ring.output);
			const held = ring ? ring.held(delay) : delay;
			const complete = finish !== undefined || effect.get(this.#complete) || effect.get(this.#draining);
			return {
				start: span.start,
				end: span.end.add(queued.min(ringHold(held))),
				lead: delay.saturatingSub(held),
				complete,
			};
		});
		this.#track = this.sync.track({
			target: playout,
			sounding: () => this.#ring.peek()?.sounding === true,
			startup,
			active: () => {
				const phase = this.#phase.peek();
				return phase.kind === "running" ? phase.consumer : undefined;
			},
		});
		this.#signals.cleanup(() => this.#track.close());
		this.#identity = this.#signals.computed((effect) => {
			const config = effect.get(this.source.out.config);
			return config ? playbackIdentity(config) : undefined;
		});
		this.#running = this.#signals.computed((effect) => effect.get(this.#phase).kind === "running");
		this.#idle = this.#signals.computed((effect) => {
			if (effect.get(this.source.out.config) !== undefined) return false;
			const ring = effect.get(this.#ring);
			if (!ring) return true;
			// Keep the graph awake while buffered lookahead is still draining across a transient loss.
			if (effect.get(this.#queued)?.length) return false;
			return effect.get(this.#out.stalled) || effect.get(ring.silent);
		});

		this.#signals.run(this.#runSubscribeMaxDelay.bind(this));
		this.#signals.run((effect) => {
			const config = effect.get(this.source.out.config);
			if (config && !this.#channels.peek()) this.#channels.set(Math.max(2, config.numberOfChannels));
		});
		this.#signals.run(this.#runWorklet.bind(this));
		this.#signals.run(this.#runEnabled.bind(this));
		this.#signals.run(this.#runLatency.bind(this));
		this.#signals.run(this.#runWindow.bind(this));
		this.#signals.cleanup(() => this.#active?.effect.close());
		this.#signals.run(this.#runDecoder.bind(this));
		this.#signals.run(this.#runStalls.bind(this));
		this.#signals.run(this.#runExhausted.bind(this));
		this.#signals.run((effect) =>
			this.#out.ended.set(
				!effect.get(this.#pending) && !effect.get(this.source.pending) && effect.get(this.#finish) === "played",
			),
		);
	}

	// A catalog end is mutable state on every rendition being read, one still warming up included. Cut
	// decoded and ring data in place so tightening it never recreates the decoder or clears a
	// successor's samples.
	#runWindow(effect: Effect): void {
		// Activation sets the phase, so a promoted attempt's end is armed below.
		effect.get(this.#phase);
		const pending = effect.get(this.#pending);
		const ring = effect.get(this.#ring);
		const catalog = effect.get(this.source.out.catalog);
		const active = this.#active;
		if (pending) tighten(pending, catalog);
		if (!active) return;
		const tightened = tighten(active, catalog);
		const end = active.end;
		if (end === undefined || !ring) return;
		if (tightened) {
			const written = this.#decodeBuffered.peek().at(-1)?.end.asMicros() ?? 0;
			ring.truncate(end);
			this.#truncateDecodeBuffered(Duration.micros(end));
			// Nothing more is written once the end is, so the ring runs dry into silence there.
			if (written >= end) this.#declare(end, ring);
		}
		// Otherwise the clock closes it, since a declared end stops the ring from following the clock.
		effect.spawn(async () => {
			if ((await this.#track.wait(Duration.micros(end), effect.abort)) && !effect.abort.aborted) {
				this.#declare(end, ring);
			}
		});
	}

	/**
	 * What this decoder received and played of each rendition in the catalog of the broadcast at
	 * `path`, keyed by rendition ID, for the feedback a viewer reports.
	 * @internal
	 */
	feedback(path: Moq.Path.Valid): Record<string, Received> {
		return this.#tally.report(path);
	}

	/** What local audio correction counters were accumulated for each rendition. @internal */
	// fallow-ignore-next-line unused-class-member -- quality reads this through its structural audio view
	corrections(path: Moq.Path.Valid): Record<string, Correction> {
		return this.#tally.corrections(path);
	}

	// Count into a rendition's feedback and the decoder's running totals.
	#count(
		key: Key | undefined,
		counts: Partial<Record<Counter, number>>,
		totals?: (stats: Stats) => Partial<Stats>,
		correction?: Partial<Correction>,
	) {
		if (key) this.#tally.count(key, counts);
		if (key && correction) this.#tally.correction(key, correction);
		if (totals) this.#out.stats.update((current) => ({ ...(current ?? EMPTY), ...totals(current ?? EMPTY) }));
	}

	// Count a received frame and whether it arrived too late for playout.
	#receive(key: Key, frame: Container.ReceivedFrame, timestamp: Duration, late: boolean): void {
		// How far the playhead trails what arrived, decoded or not, is the level the ring steers on.
		if (this.#active?.key === key) this.#ring.peek()?.received(timestamp.add(this.#frame.peek() ?? Duration.ZERO));
		const bytes = frame.payload.byteLength;
		const arrived = arrivedAt(frame.arrival);
		this.#tally.arrive(key, timestamp, arrived);
		this.#count(key, { frames: 1, bytes, late: late ? 1 : 0 }, (stats) => ({
			frames: stats.frames + 1,
			bytes: stats.bytes + bytes,
			late: stats.late + (late ? 1 : 0),
			arrival: { timestamp, wall: arrived },
		}));
	}

	// Count each stall once audio has played, and how long it lasted. Each run of the decoder waits
	// for its first audio, which is a startup, not a stall; a rendition swap keeps the run going.
	#runStalls(effect: Effect): void {
		if (!effect.get(this.#running)) return;

		let played = false;
		effect.run((inner) => {
			if (!inner.get(this.#out.stalled)) {
				played = true;
				return;
			}
			const phase = this.#phase.peek();
			if (!played || phase.kind !== "running") return;

			inner.set(this.#starved, true, false);
			const end = this.#tally.stall(phase.key);
			this.#count(undefined, {}, (stats) => ({ stalls: stats.stalls + 1 }));
			inner.cleanup(() => {
				const duration = end();
				this.#count(undefined, {}, (stats) => ({ stalled: stats.stalled.add(Duration.millis(duration)) }));
			});
		});
	}

	// The auto observer reaches the estimator's 2 s ceiling past the delay, whatever the stretch, since a
	// group the relay expires is never observed: a subscription cut to the target would leave the
	// estimate rising one bucket at a time. Only the observer uses that wider budget.
	//
	// The ordered reader delivering the audio decides each hole, giving up on a missing group once the
	// ring could no longer play it: past what the ring holds of the delay and the stretch bound it still
	// plays late audio within, which follow the delay, the stretch, and the output latency. Each join adds
	// its own warmup. See doc/concept/audio-jitter/SPEC.md.
	#runSubscribeMaxDelay(effect: Effect): void {
		const budget = this.#budget(effect);
		const delay = budget.delay;
		const ring = effect.get(this.#ring);
		if (ring) effect.get(ring.output);
		const held = ring ? ring.held(delay) : delay;
		// A cold join starts the shared max delay behind the live edge: the delay when live, and the
		// delay plus the lookahead when buffered, so a reply written in one burst ahead of its playback
		// starts at its opening. A buffered read waits a hole out for at least the join's lag, since a
		// max below it would skip the join's own oldest groups (what the ring holds falls an output
		// latency short of the delay): a reply that fits the lookahead is never cut. Live keeps the
		// ring's hole wait.
		const join = budget.maxDelay;
		const floor = join.saturatingSub(delay).isZero() ? Duration.ZERO : join;
		// Expiry is relative to the live edge. Drop the late allowance on a stall, keeping on-time audio.
		const allowance = effect.get(this.#starved) ? Duration.ZERO : bound(budget);
		const readMax = holeWait(held, allowance).max(floor);
		// Keep the wider observer subscription separate from the playback deadline. The consumer
		// must not retain an open group for the estimator's two-second observation window.
		// Coarsen the upstream expiry only. Keep the reader's precise hole deadline and the
		// ring's latency independent of changes to the subscription budget.
		const upstream = effect.get(this.sync.out.budget);
		const wire = { delay: upstream.saturatingSub(join.saturatingSub(delay)), maxDelay: upstream };
		const wireMax = holeWait(ring?.held(wire.delay) ?? wire.delay, allowance).max(floor);
		const observeMax = isAutoDelay(effect.get(this.sync.policy)) ? maxDelay(wire) : readMax;
		this.#delay.set({ min: join, max: readMax });
		this.#upstream.set({ min: join.min(readMax), max: wireMax });
		this.#observeMaxDelay.set(observeMax);
		this.#readMaxDelay.set(readMax);
	}

	// The shared delay and max delay, and the stretch threshold the ring skips past. Not the coarse
	// bound asked upstream, which the ring's terms don't depend on.
	#budget(effect: Effect): { delay: Duration; maxDelay: Duration; stretch: Duration } {
		return {
			delay: effect.get(this.sync.out.delay),
			maxDelay: effect.get(this.sync.out.maxDelay),
			stretch: effect.get(this.sync.in.stretch),
		};
	}

	#runWorklet(effect: Effect): void {
		// It takes a second or so to initialize the AudioContext/AudioWorklet, so do it even if disabled.
		// This is less efficient for video-only playback but makes muting/unmuting instant.
		const channelCount = effect.get(this.#channels);
		if (!channelCount) return;
		// Rendition absence keeps the graph warm, but a disabled broadcast releases its resources.
		const broadcast = effect.get(this.source.in.broadcast);
		if (!broadcast || !effect.get(broadcast.enabled)) return;

		const buffered = effect.get(this.sync.out.buffered);

		effect.cleanup(() => this.#unrenderable.set(undefined));
		effect.run((inner) => {
			// Nothing is buffering for a graph that cannot play it.
			if (inner.get(this.#unrenderable)) inner.set(this.#out.stalled, false, true);
		});

		spawnFatal(effect, this.#unrenderable, async () => {
			// Render at the device rate. Opus can decode at 48 kHz even when advertised at 24 kHz.
			const context = new AudioContext({ latencyHint: "interactive" });
			const sampleRate = context.sampleRate;
			effect.set(this.#out.sampleRate, sampleRate);
			const state = () => this.#suspended.set(context.state !== "running");
			effect.event(context, "statechange", state);
			state();
			effect.set(this.#out.context, context);

			effect.cleanup(() => context.close());

			// Teardown can close the context even after the load wins the race. Firefox and
			// Safari can still report "suspended" then, so check the run before building the graph.
			const abort = effect.abort;
			const loaded = await effect.race([
				RenderWorklet(hosted.url).then(async (url) => {
					if (abort.aborted) return;
					await context.audioWorklet.addModule(url);
					return true;
				}),
			]);
			if (!loaded || abort.aborted) return;

			// Create the worklet node. outputChannelCount must be set explicitly
			// so the process() callback receives a matching channel layout.
			// Firefox defaults differently than Chrome otherwise.
			const worklet = new AudioWorkletNode(context, "render", {
				channelCount,
				channelCountMode: "explicit",
				outputChannelCount: [channelCount],
			});
			effect.cleanup(() => worklet.disconnect());

			const ring = new AudioBuffer(worklet, {
				channels: channelCount,
				rate: sampleRate,
				delay: this.sync.out.delay.peek(),
				buffered,
				clock: this.sync,
				playing: this.sync.playing,
			});
			effect.cleanup(() => ring.close());
			// An end read before the ring existed, such as a cold join during a mute, still declares
			// the silence, as does a reset.
			const terminal = this.#active?.utterance?.terminal;
			if (terminal?.end !== undefined) this.#declare(terminal.end - terminal.delay, ring);
			if (this.#quiet()) ring.reset(true);
			effect.set(this.#ring, ring);

			// Mirror ring state (timestamp/stalled) onto our public signals, until the ring closes.
			effect.run((inner) => {
				const ts = Duration.micros(inner.get(ring.timestamp));
				this.#out.timestamp.set(ts);
				this.#trimDecodeBuffered(ts);
			});
			effect.cleanup(() => this.#out.timestamp.set(undefined));
			effect.run((inner) => {
				const stalled = audioStalled(inner.get(ring.stalled), () => inner.get(ring.silent));
				if (!stalled) this.#played = true;
				this.#out.stalled.set(stalled);
			});
			// Losing the ring stalls whatever was due.
			effect.cleanup(() => this.#out.stalled.set(!this.#quiet()));
			// Each ring counts from zero, so add only what this one counted to the cumulative stats.
			let counted = 0;
			effect.run((inner) => {
				const underruns = inner.get(ring.underruns);
				const added = underruns - counted;
				counted = underruns;
				if (added <= 0) return;
				const phase = this.#phase.peek();
				const key = phase.kind === "running" ? phase.key : undefined;
				this.#count(key, { underruns: added }, (stats) => ({ underruns: stats.underruns + added }));
			});
			let skipped = 0;
			effect.run((inner) => {
				const skips = inner.get(ring.skips);
				const added = skips - skipped;
				skipped = skips;
				if (added <= 0) return;
				const phase = this.#phase.peek();
				const key = phase.kind === "running" ? phase.key : undefined;
				this.#count(key, {}, (stats) => ({ skips: stats.skips + added }), { skips: added });
			});
			// Each ring's totals start at zero too, so carry each forward by its rise.
			let trimmed = Duration.ZERO;
			let accelerated = Duration.ZERO;
			effect.run((inner) => {
				const total = inner.get(ring.trimmed);
				const added = total.sub(trimmed);
				trimmed = total;
				if (added.gt(Duration.ZERO)) {
					const phase = this.#phase.peek();
					const key = phase.kind === "running" ? phase.key : undefined;
					this.#count(key, {}, (stats) => ({ trimmed: stats.trimmed.add(added) }), {
						trimmedMs: added.asMillis(),
					});
				}
			});
			effect.run((inner) => {
				const total = inner.get(ring.accelerated);
				const added = total.sub(accelerated);
				accelerated = total;
				if (added.gt(Duration.ZERO)) {
					const phase = this.#phase.peek();
					const key = phase.kind === "running" ? phase.key : undefined;
					this.#count(key, {}, (stats) => ({ accelerated: stats.accelerated.add(added) }), {
						acceleratedMs: added.asMillis(),
					});
				}
			});

			effect.set(this.#out.root, worklet);
		});
	}

	#runEnabled(effect: Effect): void {
		const context = effect.get(this.#out.context);

		// An idle graph stops the audio thread while it waits, so pages with many tiles pay nothing.
		// The unlock below resumes it once the rendition returns.
		if (context && effect.get(this.#idle)) {
			context.suspend().catch(() => {});
			return;
		}

		const enabled = effect.get(this.in.enabled);
		if (!enabled) return;
		if (effect.get(this.sync.out.instant)) {
			this.#flush();
			return;
		}

		if (!context) return;

		// The context is built at page load (see #runWorklet), before any user gesture, so it
		// must be started from a real interaction.
		const running = Browser.Gesture.unlock(effect, context);
		effect.run((inner) => {
			// Audio that failed has nothing for a gesture to start.
			inner.set(this.#out.blocked, !inner.get(running) && !inner.get(this.#out.error), false);
		});

		// NOTE: You should disconnect/reconnect the worklet to save power when disabled.
	}

	#runLatency(effect: Effect): void {
		const ring = effect.get(this.#ring);
		if (!ring) return;

		// The ring plays onto the shared clock, slowing down onto a rise and speeding up onto a fall,
		// and skips onto it only audio trailing it past the stretch threshold. It holds the delay less
		// the output latency, which moves its floor even under a fixed delay.
		effect.get(ring.output);
		const budget = this.#budget(effect);
		ring.setLatency(budget.delay, bound(budget));
	}

	#runExhausted(effect: Effect): void {
		const snapshot = effect.get(this.source.snapshot);
		if (snapshot === undefined || effect.get(this.source.pending)) return;
		const track = effect.get(this.source.out.track);
		const config = effect.get(this.source.out.config);
		if (track !== undefined && config) {
			if (!effect.get(this.in.enabled)) return;
			// The finish is the active attempt's, which speaks only for the selection it was opened for.
			const finish = effect.get(this.#finish);
			if (!finish || effect.get(this.#decodeBuffered).length) return;
			const dvr = effect.get(this.sync.mode) === "dvr";
			const origin = dvr ? effect.get(this.sync.origin).id : undefined;
			const active = this.#active;
			if (active?.key.id !== track) return;
			if (active.identity !== JSON.stringify([dvr, origin, playbackIdentity(config)])) return;
		} else if (track !== undefined) return;
		effect.set(this.#exhausted, { snapshot, finished: track !== undefined });
	}

	#runDecoder(effect: Effect): void {
		// The group order and the head hold belong to the playback mode, so a mode change subscribes
		// and reads anew.
		const order = mediaOrder(effect.get(this.sync.out.buffered));
		const dvr = effect.get(this.sync.mode) === "dvr";
		const origin = dvr ? effect.get(this.sync.origin).id : undefined;
		// Without a graph to play it, nothing is worth downloading until the next one loads.
		const running =
			effect.get(this.in.enabled) && !effect.get(this.sync.out.instant) && !effect.get(this.#unrenderable);
		const broadcast = effect.get(this.source.in.broadcast);
		const track = effect.get(this.source.out.track);
		const playback = effect.get(this.#identity);

		// Honor a per-rendition `broadcast` override: subscribe on the resolved source
		// broadcast instead of the catalog's own broadcast. A stopped decoder resolves it only to
		// tell whether a failure's source is still selected.

		// A failed attempt closes its own effects. Watch for its error here so the
		// selection can observe a correction even when the source stays the same.
		effect.get(this.#undecodable);
		const phase = this.#phase.peek();
		const active =
			broadcast && track && playback && (running || phase.kind === "failed")
				? broadcast.relativeBroadcast(effect, playback.broadcast)
				: undefined;
		const key = playback && JSON.stringify([dvr, origin, playback]);

		// A failure belongs to its source: selecting another clears it, even while muted or paused.
		if (phase.kind === "failed") {
			const selected = broadcast ? effect.get(broadcast.out.active)?.closed : undefined;
			const limit = phase.failure.maxAge;
			const delay = limit && effect.get(this.sync.policy);
			if (
				(limit && (!Duration.is(delay) || !delay.gt(limit))) ||
				failureMoved(phase.failure, { broadcast: selected, media: active?.closed, track, identity: key })
			) {
				this.#phase.set({ kind: "stopped" });
				this.#undecodable.set(undefined);
			}
		}

		const current = this.#active;
		const requestedPath = broadcast?.path ? effect.get(broadcast.path) : undefined;
		const requestedOrigin = broadcast?.in?.origin ? effect.get(broadcast.in.origin) : undefined;
		const sameTimeline =
			running &&
			broadcast !== undefined &&
			current !== undefined &&
			this.#phase.peek().kind === "running" &&
			this.#stream?.broadcast === broadcast &&
			this.#stream.requestedPath === requestedPath &&
			this.#stream.requestedOrigin === requestedOrigin &&
			!!current.refill === dvr &&
			current.origin === origin &&
			current.order === order;

		if (broadcast && resolving(effect, this.sync, broadcast, this.source.from, this.source.origin)) {
			const catalogActive = effect.get(broadcast.out.active);
			const sameCatalog =
				sameTimeline &&
				this.#stream?.catalogIdentity !== undefined &&
				catalogActive?.identity !== undefined &&
				catalogActive.identity === this.#stream.catalogIdentity;
			if (sameCatalog) return;
			// The ring holds the timeline a seek left.
			this.#flush();
			this.#retire();
			return;
		}

		// A source that already failed waits for another.
		if (
			!running ||
			!broadcast ||
			!track ||
			!playback ||
			!active ||
			effect.get(active.closed) !== undefined ||
			!key ||
			this.#phase.peek().kind === "failed"
		) {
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
						effect.get(this.source.snapshot) !== effect.get(broadcast.snapshot)) ||
					(effect.get(this.source.out.config) !== undefined && !playback);
				if (sameCatalog && (status === "loading" || (status === "live" && settling))) {
					return;
				}
				if (catalogActive && catalogActive.closed !== this.#stream?.catalogClosed && !sameCatalog)
					this.#flush();
			} else if (
				broadcast !== undefined &&
				this.#stream?.broadcast === broadcast &&
				(this.#stream.requestedPath !== requestedPath || this.#stream.requestedOrigin !== requestedOrigin)
			) {
				this.#flush();
			}
			this.#retire();
			return;
		}

		const config = playback.decoder;
		// Switching back while a replacement warms simply cancels the pending selection.
		if (
			current &&
			current.key.id === track &&
			current.identity === key &&
			current.order === order &&
			this.#stream?.closed === active.closed
		)
			return;
		const catalogActive = broadcast.out.active.peek();
		const stream = {
			broadcast,
			requestedPath: broadcast.path.peek(),
			requestedOrigin: broadcast.in?.origin?.peek(),
			path: active.path,
			routeIdentity: active.identity,
			catalogIdentity: catalogActive?.identity,
			catalogClosed: catalogActive?.closed,
			identity: active.identity ?? active.closed,
			closed: active.closed,
			origin,
		};
		const previous = this.#stream;
		const sameHandle = previous?.closed === active.closed;
		const sameIdentity =
			!sameHandle &&
			previous !== undefined &&
			previous.path === stream.path &&
			previous.routeIdentity !== undefined &&
			previous.routeIdentity === stream.routeIdentity;

		// A seek leaves everything the ring holds behind.
		const moved = !!current?.refill !== dvr || current?.origin !== origin;
		let resumeAt: Duration | undefined;
		if (sameIdentity && phase.kind === "running" && !dvr && !moved && this.#played) {
			const playhead = this.sync.now();
			const heard = this.#out.timestamp.peek();
			const written = this.#written !== undefined ? Duration.micros(this.#written) : undefined;
			for (const candidate of [playhead, heard, written]) {
				if (candidate && (!resumeAt || candidate.gt(resumeAt))) resumeAt = candidate;
			}
		}
		if (current && moved) this.#flush();
		const keepDraining =
			sameIdentity && current !== undefined && !current.exhausted && current.order === order && !moved;
		if ((!sameHandle && !keepDraining) || current?.order !== order || moved) this.#stopActive();

		// Another broadcast (a new name, or a republish) brings its own timeline, which a ring and a
		// clock anchored on the previous one would discard as already played.
		// A handle released while stopped comes back as another one of the same identity.
		this.#stream = stream;
		if (previous && (previous.path !== stream.path || previous.identity !== stream.identity)) {
			// A seek onto another broadcast already reset the clock, which video may have anchored since.
			if (previous.origin === stream.origin) this.sync.reset();
			this.#interrupted.set(false);
			this.#played = false;
			this.#flush();
		} else if (previous && phase.kind === "stopped") {
			// The picture returns at the live edge. Re-join audio to that clock immediately,
			// rather than stretching the retained ring's lag back over several seconds. A
			// running rendition swap keeps its seamless handover.
			this.#flush();
		}

		const run = new Effect();
		const failure = new Signal<Error | undefined>(undefined);
		const rendition: Key = { path: broadcast.path.peek(), id: track };
		// Reselecting closes only a candidate. An active decoder lives until takeover or a stop.
		effect.cleanup(() => {
			if (this.#pending.peek()?.effect === run) this.#pending.set(undefined);
			if (this.#active?.effect !== run) run.close();
		});
		let counted: Error | undefined;
		const fail = (error: Error, maxAge?: Duration) => {
			if (error !== counted) this.#count(rendition, { errors: 1 }, (stats) => ({ errors: stats.errors + 1 }));
			if (this.#active?.effect === run && this.#pending.peek()) {
				this.#stopActive();
				return;
			}
			this.#undecodable.set(error);
			this.#pending.set(undefined);
			run.close();
			this.#retire({
				broadcast: broadcast.out.active.peek()?.closed,
				media: active.closed,
				track,
				identity: key,
				maxAge,
			});
		};
		spawnFatal(run, failure, async () => {
			const media = Catalog.track(playback, track);
			const props = { broadcast: active, track: media, priority: this.in.priority };
			const history = dvr ? await subscribeDvr(run, this.sync, { ...props, preroll: warmup(config) }) : undefined;
			if (run.abort.aborted) return;
			let seek: bigint | undefined;
			if (!history && resumeAt !== undefined) {
				const info = await active
					.track(media)
					.info({ signal: run.abort })
					.catch(() => undefined);
				if (run.abort.aborted) return;
				if (info?.timescale) {
					seek = ticksAt(resumeAt.saturatingSub(warmup(config)), info.timescale);
				}
			}
			const priming = new Signal(warmup(config));
			const place = new Signal<Container.Place | undefined>(undefined);
			const read =
				history?.sub ??
				subscribeMedia(run, {
					...props,
					seek,
					place,
					delay: this.#upstream,
					warmup: priming,
					order,
				});
			if (!read) {
				this.#retire();
				return;
			}
			// Only the user's fixed live delay must fit retention. Auto estimates, lookahead
			// and codec warmup can exceed it. Track closure is handled by the ordered read.
			if (!history)
				run.spawn(async () => {
					const info = await read.info().catch(() => undefined);
					const maxAge = info?.maxAge;
					if (!maxAge || run.abort.aborted) return;
					run.run((check) => {
						const delay = check.get(this.sync.policy);
						if (!isAutoDelay(delay) && Duration.is(delay) && delay.gt(maxAge)) {
							fail(
								new RangeError(`playout delay ${delay.asMillis()}ms exceeds the track's max age`),
								maxAge,
							);
						}
					});
				});
			// In `"auto"` mode, a second subscription at the wider NetEQ budget observes late arrivals
			// while `read` delivers in key order. In fixed-delay mode NetEQ is off, so `read` alone
			// serves the track without pulling up to 2 s of stale audio ahead of video, and toggling
			// `"auto"` <-> numeric keeps `read`, the codec, and the ring uninterrupted.
			const observer = new Signal<Moq.Track.Subscriber | undefined>(undefined);
			if (!history)
				run.run((obs) => {
					if (!isAutoDelay(obs.get(this.sync.policy))) return;
					// One opened after the read caught up observes from what is being read, since its wider
					// max would otherwise reach back for audio already played.
					const caught = place.peek()?.settled ? attempt.reached?.group : undefined;
					const sub = subscribeMedia(obs, {
						...props,
						seek: caught === undefined ? seek : undefined,
						place: caught === undefined ? place : new Signal({ group: caught, settled: true }),
						delay: new Derived([this.#delay, this.#observeMaxDelay], ({ min }, max) => ({ min, max })),
						warmup: warmup(config),
						order,
					});
					if (!sub) return;
					obs.set(observer, sub);
				});

			const sourceConfig = this.source.out.config.peek();
			const attempt: Attempt = {
				config,
				catalogDelay: sourceConfig?.delay,
				catalogJitter: this.source.out.jitter.peek(),
				failure,
				escalate: (error) => {
					counted = error;
					failure.set(error);
				},
				path: active.path,
				broadcast: active,
				key: rendition,
				observer: history ? undefined : observer,
				read,
				place,
				cursor: history ? undefined : this.#cursor(stream, media),
				refill: history && { ...history.refill, priming: this.sync.now() === undefined },
				playhead: history?.playhead.asMicros(),
				resume: history ? undefined : resumeAt?.asMicros(),
				effect: run,
				priming,
				active: new Signal(false),
				identity: key,
				order,
				origin,
			};
			if (this.#active && !this.#active.exhausted) this.#pending.set(attempt);
			else this.#activate(attempt);
			await this.#decodeTrack(attempt);
		});
		run.run((inner) => {
			const error = inner.get(failure);
			if (error) fail(error);
		});
	}

	#stopActive(): void {
		this.#active?.effect.close();
		this.#active = undefined;
	}

	#activate(attempt: Attempt, least?: number): void {
		const phase = this.#phase.peek();
		if (this.#active) this.#track.replace(least);
		this.#stopActive();
		this.#active = attempt;
		this.#pending.set(undefined);
		this.#phase.set({
			kind: "running",
			key: attempt.key,
			consumer: phase.kind === "failed" ? undefined : phase.consumer,
		});
		this.#handover.opened();
		const terminal = attempt.utterance?.terminal;
		if (terminal?.end !== undefined) this.#handover.declared(terminal.end - terminal.delay);
		attempt.effect.cleanup(() => this.#finish.set(undefined));
		attempt.active.set(true);
	}

	async #decodeTrack(attempt: Attempt): Promise<void> {
		const { config, effect, key } = attempt;
		const resolved = await resolveContainer(config, "audio", effect.abort);
		if (!resolved || effect.abort.aborted) return;
		const { format, description: header } = resolved;
		const preSkip = config.codec === "opus" && header ? Catalog.Opus.preSkip(header) : 0;
		// A history read starts a warmup early, and plays from its playhead.
		const catalog = this.source.out.catalog.peek();
		const rendition = catalog?.renditions[key.id];
		const start = Catalog.micros(rendition?.start, rendition?.timescale);
		const floor =
			attempt.playhead !== undefined && attempt.resume !== undefined
				? Math.max(attempt.playhead, attempt.resume)
				: (attempt.playhead ?? attempt.resume);
		const from = start === undefined ? floor : Math.max(floor ?? 0, start);
		tighten(attempt, catalog);
		const description = decoderDescription(config.codec, header);
		const { consumer, read } = this.#consume(effect, format, attempt);
		await Browser.Libav.polyfill(hosted.url);
		if (effect.abort.aborted) return;

		const decoderConfig: AudioDecoderConfig = {
			codec: config.codec,
			sampleRate: config.sampleRate,
			numberOfChannels: config.numberOfChannels,
			description,
		};

		const begin = (): Utterance => {
			attempt.utterance ??= this.#begin(attempt, decoderConfig, (terminal) =>
				terminal.clear(preSkip, warmup(config).asMicros(), from, attempt.cut ? 0 : undefined),
			);
			return attempt.utterance;
		};
		effect.cleanup(() => attempt.utterance?.effect.close());
		// Reject a config the codec refuses before its media arrives. What a new subscription to an
		// interrupted track opens on waits for what it skips.
		if (!attempt.cursor?.reset) begin().codec.open();

		// Report whether to keep reading: a reset ends the utterance, not the attempt.
		const play = async (reads: (order: Order<FrameRead>) => FrameRead[]): Promise<boolean> => {
			const { utterance } = attempt;
			if (!utterance) return true;
			const released = reads(utterance.order);
			read.set({ newest: utterance.order.newest(released), buffered: queuedRanges(released, config) });
			return (await this.#play(utterance, released)) || this.#cancelled(utterance);
		};
		const flush = () => play((order) => order.flush());
		for (;;) {
			let next: MediaRead | undefined;
			try {
				next = await nextMedia(consumer, effect.abort);
			} catch (err) {
				if (attempt.broadcast.closed.peek() === undefined) throw err;
				next = undefined;
			}
			if (effect.abort.aborted) return;
			if (next?.kind !== "frame") {
				// The track ending, or a gap or end, cuts a held head short.
				if (!(await flush())) return;
				if (!next) {
					const decoder =
						attempt.broadcast.closed.peek() !== undefined ? attempt.utterance?.codec.current : undefined;
					if (decoder?.state === "configured") {
						try {
							await attempt.utterance?.effect.race([decoder.flush()]);
						} catch {
							// The transport already closed; keep whatever PCM already landed in the ring.
						}
					}
					if (effect.abort.aborted) return;
					attempt.exhausted = true;
					if (this.#pending.peek() === attempt) {
						this.#pending.set(undefined);
						effect.close();
					} else if (this.#active === attempt) {
						const pending = this.#pending.peek();
						if (pending) this.#activate(pending);
					}
					break;
				}
				if (next.kind === "finish") {
					await this.#onFinish(begin());
					break;
				}
				// Ignore ends that preceded a same-identity reconnect point before new audio arrives.
				if (
					next.kind === "end" &&
					attempt.resume !== undefined &&
					next.end.asMicros() <= attempt.resume &&
					!attempt.utterance
				) {
					continue;
				}
				// A gap ends nothing ahead of an utterance's first media.
				if (next.kind === "gap" && !attempt.utterance) continue;
				const utterance = begin();
				if (!(await this.#apply(utterance, next)) && !this.#cancelled(utterance)) return;
				continue;
			}
			const { frame } = next;
			const dropped = this.#drop(attempt, next);
			if (attempt.end !== undefined && frame.timestamp.asMicros() >= attempt.end) {
				if (!(await flush())) return;
				this.#declare(attempt.end);
				await this.#onFinish(begin());
				break;
			}
			if (dropped) continue;
			this.#interrupted.set(false);

			const duration = packetDuration(config.codec, frame);
			const knownDuration = duration ?? frameDuration(config);
			const primingReconnect = attempt.resume !== undefined && frame.timestamp.asMicros() < attempt.resume;
			if (primingReconnect && attempt.resume !== undefined && knownDuration !== undefined) {
				const primeStart = Math.max(0, attempt.resume - warmup(config).asMicros());
				if (frame.timestamp.asMicros() + knownDuration.asMicros() <= primeStart) continue;
			}

			// Classify ingress before decoder backpressure changes the delivery clock.
			const timestamp = frame.timestamp;
			const active = attempt.active.peek();
			const late = active && !primingReconnect && this.#track.received(timestamp, frame.arrival);
			const utterance = begin();
			if (!active && !primingReconnect) trail(utterance, frame);

			if (duration !== undefined) {
				attempt.frame = duration;
				if (attempt.active.peek()) this.#frame.set(duration);
			}

			if (!primingReconnect) this.#receive(key, frame, timestamp, late);

			if (!(await play((order) => order.push(next)))) return;
		}
	}

	// Whether a reset ended the utterance while its attempt reads on.
	#cancelled({ attempt, effect }: Utterance): boolean {
		return effect.abort.aborted && !attempt.effect.abort.aborted && !attempt.failure.peek();
	}

	// Start an utterance, its codec opened by its first packet. `clear` sets its terminal up.
	#begin(attempt: Attempt, config: AudioDecoderConfig, clear: (terminal: Terminal) => void): Utterance {
		const effect = new Effect();
		const terminal = new Terminal();
		clear(terminal);
		if (attempt.end !== undefined) terminal.close(attempt.end);

		// History already arrives in key order. A short opening must reach the ring
		// even when the rest of the window is silence.
		const order = attempt.refill ? new Order<FrameRead>(undefined) : this.#order(attempt);
		const fail = (decoder: AudioDecoder, err: unknown) => {
			if (effect.abort.aborted || codec.current !== decoder) return;
			const error = err instanceof Error ? err : new Error(String(err));
			codec.current = undefined;
			if (decoder.state !== "closed") decoder.close();
			codec.wake?.();
			if (attempt.active.peek()) {
				this.#saturated.set(false);
				this.#ring.peek()?.dropped();
			}
			utterance.expected = undefined;
			utterance.resample = undefined;
			terminal.forget();
			order.reset();
			terminal.update({ kind: "gap" }, attempt.read);
			if (codec.restarted) {
				attempt.escalate(error);
				return;
			}
			codec.restarted = error;
			codec.health = undefined;
			this.#count(attempt.key, { errors: 1 }, (stats) => ({ errors: stats.errors + 1 }));
			console.warn("audio decoder failed, restarting at the next packet", config.codec, error);
		};
		effect.cleanup(() => {
			const decoder = codec.current;
			codec.current = undefined;
			codec.wake?.();
			if (decoder && decoder.state !== "closed") decoder.close();
			if (attempt.active.peek()) {
				this.#saturated.set(false);
				this.#ring.peek()?.dropped();
			}
		});
		let opened = false;
		const open = (): AudioDecoder | undefined => {
			const initial = !opened;
			opened = true;
			const decoder: AudioDecoder = new AudioDecoder({
				output: (data) => {
					if (effect.abort.aborted || codec.current !== decoder) {
						data.close();
						return;
					}
					try {
						const landed = this.#emit(data, utterance);
						if (landed !== undefined) {
							utterance.written = Math.max(utterance.written ?? landed, landed);
							if (codec.restarted && codec.current === decoder) {
								codec.health ??= new PlaybackHealth();
								if (codec.health.advance(landed)) {
									codec.restarted = undefined;
									codec.health = undefined;
								}
							}
						}
					} catch (error) {
						attempt.failure.set(error instanceof Error ? error : new Error(String(error)));
					} finally {
						data.close();
					}
				},
				error: (error) => codec.fail(decoder, error),
			});
			codec.current = decoder;
			try {
				decoder.configure(config);
			} catch (error) {
				if (initial) {
					codec.current = undefined;
					if (decoder.state !== "closed") decoder.close();
					throw error;
				}
				codec.fail(decoder, error);
				return undefined;
			}
			return decoder;
		};
		const codec: CodecControl = { config, open, fail };
		const utterance: Utterance = { attempt, effect, terminal, order, codec };
		return utterance;
	}

	// The cursor of a track about to be read: the one it was read on before, or a new one. The track it
	// replaces keeps its own.
	#cursor(stream: Pick<Cursor, "path" | "identity">, track: string): Cursor {
		const { path, identity } = stream;
		const cursor = this.#cursors.find(
			(known) => known.path === path && known.identity === identity && known.track === track,
		) ?? { path, identity, track };
		const replaced = this.#active?.cursor ?? this.#cursors.find((known) => known !== cursor);
		this.#cursors = replaced && replaced !== cursor ? [cursor, replaced] : [cursor];
		return cursor;
	}

	// Note a frame read, reporting whether a reset dropped it: it had arrived by then, or it is a copy of
	// one that had.
	#drop(attempt: Attempt, { group, frame }: FrameRead): boolean {
		const { cursor, reached } = attempt;
		const at = { group, frames: reached?.group === group ? reached.frames + 1 : 1 };
		attempt.reached = at;
		if (!cursor) return false;
		if (past(at, cursor.received)) cursor.received = at;
		if (!cursor.reset) return false;
		if (frame.arrival.le(cursor.reset) && past(at, cursor.dropped)) cursor.dropped = at;
		if (past(at, cursor.dropped)) return false;
		attempt.cut = true;
		return true;
	}

	// Close a live consumer, first noting what it received and never handed out, which a reset drops too.
	async #leave(consumer: Container.Consumer, attempt: Attempt): Promise<void> {
		try {
			do {
				// It holds these already: one not read within a task waits on a hole nothing fills now.
				const read = await race([consumer.next(), yieldNow()]);
				if (!read) break;
				if (read.kind === "frame") this.#drop(attempt, read);
			} while (consumer.buffered.peek().length > 0);
		} catch {
			// How the track ended no longer matters.
		} finally {
			consumer.close();
		}
	}

	// Decode released frames, resetting the decoder before the first frame of a new codec epoch and
	// only then dropping one that is out of order. The terminal sees them in decode order, so it
	// anchors on the oldest. Reports whether to keep going.
	//
	// A new epoch (a gap, or a later group after a declared end) restarts the codec, never the
	// timeline: publishers keep timestamps moving forward across a declared end, so the PCM decoded
	// before it still plays and the shared clock stays anchored.
	async #play(utterance: Utterance, reads: FrameRead[]): Promise<boolean> {
		const { config } = utterance.codec;
		for (const read of reads) {
			if (!(await this.#apply(utterance, read))) return false;
			if (!utterance.order.admit(read)) continue;
			// A frame stating no duration, such as AAC's, runs the codec's frame length, as queuedRanges
			// counts it.
			const duration = packetDuration(config.codec, read.frame) ?? frameDuration(config);
			if (!(await this.#decode(utterance, read.frame, duration))) return false;
		}
		return true;
	}

	// Apply an ordered read, restarting the codec when it ends an epoch, and report whether to keep
	// going. The decoder first hands over what it holds, mapped on the epoch it was decoded in: a reset
	// would drop it, and a starved decoder skipping groups can hold everything since the last skip.
	async #apply(utterance: Utterance, read: Container.Read): Promise<boolean> {
		const { attempt, effect, terminal, codec, expected } = utterance;
		// Chrome stamps output from the first input. A packet's own duration identifies
		// a missing interval even when packet sizes change or group keys are sparse.
		const jump = read.kind === "frame" && expected && read.frame.timestamp.gt(expected.add(ADJACENT));
		const decoder = codec.current;
		if ((terminal.ends(read) || jump) && decoder?.state === "configured") {
			try {
				await effect.race([decoder.flush()]);
			} catch (error) {
				codec.fail(decoder, error);
			}
			if (effect.abort.aborted) return false;
		}
		// next() preserves unplayed PCM, but a distant second utterance would wrap the
		// ring over it. Leave room for the new floor, or drain the declared tail first.
		if (read.kind === "frame" && terminal.ends(read) && attempt.active.peek()) {
			const ring = this.#ring.peek();
			const pending = this.#decodeBuffered.peek();
			const start = pending[0]?.start;
			const end = pending.at(-1)?.end;
			if (
				ring &&
				start &&
				end &&
				read.frame.timestamp.saturatingSub(start).asSecs() * ring.rate > ringCapacity(ring.rate) / 2
			) {
				// Flush settled the actual PCM end. A lost last packet can leave it short
				// of the marker, even short of the floor the ring needs to begin playing.
				ring.end(end.asMicros());
				this.#draining.set(true);
				// A ring still silent from before the tail has not played any of it yet.
				const begun = start.add(ADJACENT).min(end.saturatingSub(ADJACENT)).asMicros();
				const drained = () => ring.silent.peek() && ring.rendered(begun);
				try {
					while (!drained() && this.#decodeBuffered.peek().length) {
						await effect.race([Signal.race(ring.silent, this.#decodeBuffered)]);
						if (effect.abort.aborted) return false;
					}
				} finally {
					this.#draining.set(false);
				}
			}
		}
		if (jump && !terminal.ends(read)) terminal.update({ kind: "gap" }, attempt.read);
		if (this.#onRead(utterance, read) || jump) this.#reprime(utterance);
		return true;
	}

	// A reset discards queued codec output, so release its accounting without clearing retained PCM.
	#reprime(utterance: Utterance): void {
		const { attempt, codec, order } = utterance;
		codec.health = undefined;
		const decoder = codec.current;
		if (!decoder) return;
		try {
			decoder.reset();
		} catch (error) {
			codec.fail(decoder, error);
			return;
		}
		utterance.expected = undefined;
		utterance.resample = undefined;
		if (attempt.active.peek()) this.#ring.peek()?.dropped();
		try {
			decoder.configure(codec.config);
		} catch (error) {
			codec.fail(decoder, error);
			return;
		}
		order.reset();
	}

	// Decode one frame once backpressure admits it, behind any pre-roll a gap left, reporting whether
	// to keep going.
	async #decode(
		utterance: Utterance,
		frame: Container.ReceivedFrame,
		duration: Duration | undefined,
	): Promise<boolean> {
		const { attempt, effect, terminal, codec } = utterance;
		const running = () => !effect.abort.aborted && !attempt.failure.peek();
		if (!running()) return false;
		const decoder = codec.current ?? codec.open();
		if (!decoder) return false;
		// A failure during admission discarded this packet's epoch. Continue with the next
		// packet only if the attempt itself survived.
		const retired = () => {
			if (decoder.state === "closed" && codec.current === decoder) {
				codec.fail(decoder, new Error("audio decoder closed"));
			}
			return codec.current !== decoder || !running();
		};
		const ring = await this.#ready(effect);
		if (!ring) return false;
		if (retired()) return running();

		// A deep target keeps the outgoing tail encoded. Let it reach the cut before
		// submitting the replacement, but never wait for media that hasn't arrived.
		while (!attempt.active.peek() && this.sync.playing.peek() && !this.#finish.peek()) {
			const tail = this.#decodeBuffered.peek().at(-1)?.end;
			// A tail the clock left behind, as when the delay it needed fell with the switch, never lands.
			if (!tail || tail.ge(frame.timestamp) || ring.stale(tail.asMicros())) break;
			// Queued timestamps precede the decoder's pre-skip adjustment. A resampler
			// can also retain a fraction of a frame for interpolation.
			const through = tail.add(Duration.micros(this.#active?.utterance?.terminal.delay ?? 0)).add(ADJACENT);
			if (!this.#queued.peek()?.some(({ start, end }) => start.lt(frame.timestamp) && end.gt(through))) break;
			await effect.race([
				Signal.race(this.#decodeBuffered, this.#queued, this.#finish, this.sync.playing, attempt.active),
			]);
			if (retired()) return running();
		}

		// Backpressure: this holds the encoded frame until the playhead nears it or, for the part of
		// the target above the decoded floor, until enough media is queued behind it. A no-op for live
		// playback whose whole target fits the floor.
		if (attempt.active.peek()) {
			await ring.wait(frame.timestamp.asMicros(), effect.abort);
			if (retired()) {
				// The gate may have admitted this packet after the failure released its predecessors.
				if (!effect.abort.aborted) ring.dropped();
				return running();
			}
		}
		// Buffered startup needs its decoded floor to release video even before a user
		// gesture unlocks audio. Ring admission bounds that fill. Afterwards wait for resume.
		while (this.#suspended.peek() && (!this.sync.out.buffered.peek() || this.sync.playing.peek())) {
			await effect.race([Signal.race(this.#suspended, this.sync.playing)]);
			if (retired()) return running();
		}
		while (!effect.abort.aborted && decoder.decodeQueueSize > 0) {
			if (attempt.active.peek()) this.#saturated.set(true);
			// Do not submit another packet while WebCodecs still has output queued. This applies
			// to both startup backlog and a running stream.
			await new Promise<void>((resolve) => {
				const done = () => {
					codec.wake = undefined;
					decoder.removeEventListener("dequeue", done);
					effect.abort.removeEventListener("abort", done);
					resolve();
				};
				codec.wake = done;
				decoder.addEventListener("dequeue", done);
				effect.abort.addEventListener("abort", done);
			});
			if (retired()) return running();
		}
		if (attempt.active.peek()) this.#saturated.set(false);
		try {
			for (const preroll of terminal.preroll()) {
				decoder.decode(
					new EncodedAudioChunk({ type: "key", data: preroll.payload, timestamp: preroll.timestamp }),
				);
			}
			decoder.decode(
				new EncodedAudioChunk({
					// WebCodecs audio chunks are key even inside a MoQ group.
					type: "key",
					data: frame.payload,
					timestamp: frame.timestamp.asMicros(),
				}),
			);
		} catch (error) {
			codec.fail(decoder, error);
			return running();
		}
		utterance.expected = duration && frame.timestamp.add(duration);
		// WebCodecs can still be holding every sample when the window drains.
		// Probing across a mute then could overwrite unplayed audio in the ring.
		if (terminal.playable(frame.timestamp, duration)) {
			attempt.priming.set(Duration.ZERO);
			if (attempt.refill) attempt.refill.priming = false;
		}
		terminal.decoded(frame, duration);
		return true;
	}

	// A buffered subscription holds its head until it spans the floor, what the ring holds of the
	// delay, which startup waits for anyway, or has waited the live join's max.
	#order({ config, priming }: Attempt): Order<FrameRead> {
		if (!this.sync.out.buffered.peek()) return new Order(undefined);
		return new Order({
			bounds: () => {
				const delay = this.sync.out.delay.peek();
				const ring = this.#ring.peek();
				return {
					floor: (ring ? ring.held(delay) : delay).asMicros(),
					maxDelay: this.#readMaxDelay.peek().add(priming.peek()).asMicros(),
				};
			},
			duration: ({ frame }) => readDuration(frame, config).asMicros(),
		});
	}

	// Reads in key order, playing each gap it reports as a hole. A live auto observer measures
	// every arrival. A rename is not a cold start: the path's arrivals are what they were, so the estimate
	// continues from whatever read it before. Another path's arrivals have nothing to do with what
	// this one learned.
	#consume(
		effect: Effect,
		format: Container.Format,
		attempt: Attempt,
	): { consumer: Container.Consumer; read: Signal<Queued> } {
		const { config, path } = attempt;
		const phase = this.#phase.peek();
		const outgoing = phase.kind === "failed" ? undefined : phase.consumer;
		const continues = outgoing?.path === path;
		const consumer = new Container.Consumer(attempt.read, {
			format,
			delay: this.#delay,
			refill: attempt.refill,
			warmup: warmup(config),
			predecessor: continues ? outgoing.consumer : this.#track.predecessor(path),
			observer: attempt.observer,
		});
		effect.cleanup(() => {
			if (attempt.cursor) void this.#leave(consumer, attempt);
			else consumer.close();
		});
		effect.run((inner) => attempt.place.set(inner.get(consumer.place)));
		const read = new Signal<Queued>({ newest: undefined, buffered: [] });
		// What the consumer holds that will play: nothing until a frame arrives after a reset.
		const held = (inner: Effect) => (inner.get(this.#waiting) ? [] : inner.get(consumer.buffered));
		effect.run((effect) => {
			if (!effect.get(attempt.active)) return;
			this.#phase.set({ kind: "running", key: attempt.key, consumer: { path, codec: config.codec, consumer } });

			// Opus states its duration only per packet, so the same codec continuing keeps the outgoing
			// one until the first packet refines it. Anything else starts from the codec's own constant.
			const frame = attempt.frame ?? frameDuration(config);
			if (frame !== undefined || !continues || outgoing.codec !== config.codec) this.#frame.set(frame);

			// Combine network jitter buffer with decode buffer
			effect.run((inner) => {
				const network = held(inner);
				const decode = inner.get(this.#decodeBuffered);
				this.#out.buffered.update(() => Container.mergeBufferedRanges(network, decode));
			});

			// What has arrived but not been decoded is what covers the part of the target held encoded, so
			// the decode loop's held frame is released once enough is queued behind it. That includes the
			// frames the loop has read but not decoded yet: a buffered head waits in the reorder buffer
			// until it spans the whole target, leaving the consumer empty.
			effect.run((inner) => {
				const ring = inner.get(this.#ring);
				if (!ring) return;
				const pending = inner.get(this.#waiting) ? { newest: undefined, buffered: [] } : inner.get(read);
				const network = held(inner);
				let newest = pending.newest;
				// What the consumer holds has arrived too, so its newest end is how far the received audio
				// reaches, though the gate keeps it encoded.
				let arrived: Duration | undefined;
				for (const { end } of network) {
					const micro = end.asMicros();
					if (newest === undefined || micro > newest) newest = micro;
					if (arrived === undefined || end.gt(arrived)) arrived = end;
				}
				inner.set(this.#queued, Container.mergeBufferedRanges(network, pending.buffered));
				ring.queued(newest);
				if (arrived !== undefined) ring.received(arrived);
			});

			// A finished track whose media all arrived grows no further, so neither admission nor startup
			// waits for more. The decode loop learns of the finish only past the frames admission holds,
			// which a buffered ring releases only once startup does.
			effect.run((inner) => {
				this.#complete.set(inner.get(consumer.finished) || inner.get(consumer.drained));
			});
			effect.cleanup(() => this.#complete.set(false));
			effect.run((inner) => this.#evicted.set(inner.get(consumer.evicted)));
			effect.cleanup(() => {
				this.#evicted.set(false);
				this.#saturated.set(false);
			});
			effect.run((inner) => {
				const ring = inner.get(this.#ring);
				if (!ring || !inner.get(this.#complete)) return;
				ring.complete(true);
				inner.cleanup(() => ring.complete(false));
			});

			// Feed the arrival estimate into the playout target. It outlives this consumer, so the target
			// holds until the replacement takes over; see #retire.
			effect.run((inner) => this.#out.jitter.set(inner.get(consumer.spread)));
		});
		return { consumer, read };
	}

	// Leave the running phase, failed or stopped; a stop keeps an earlier failure. No consumer
	// replaces the outgoing one, so its estimate stops holding the buffer open.
	#retire(failure?: Failure & { maxAge?: Duration }): void {
		this.#stopActive();
		const phase = this.#phase.peek();
		if (failure) this.#phase.set({ kind: "failed", failure });
		else if (phase.kind === "running") this.#phase.set({ kind: "stopped", consumer: phase.consumer });
		this.#out.jitter.set(undefined);
		// Its arrivals stop holding the clock's reference.
		this.#track.reset();
	}

	// The ring, once the worklet has loaded. Decoding waits for it, so the frames that arrive first
	// queue in the consumer instead of being decoded into nowhere. Undefined once `effect` is torn down.
	async #ready(effect: Effect): Promise<AudioBuffer | undefined> {
		for (;;) {
			const ring = this.#ring.peek();
			if (ring) return ring;
			await effect.race([Signal.race(this.#ring)]);
			if (effect.abort.aborted) return undefined;
		}
	}

	// The publisher finished the track. Decode what the codec still holds, then declare the end where
	// the written audio stops, so the ring runs dry into silence rather than a stall, and mark the
	// rendition ended once the clock reaches it.
	async #onFinish(utterance: Utterance): Promise<void> {
		// A cancelled attempt's cleanup already cleared the finish, which a replacement must not inherit.
		const { attempt, codec } = utterance;
		const { effect } = attempt;
		if (effect.abort.aborted) return;
		const decoder = codec.current;
		if (decoder?.state === "configured") {
			try {
				await utterance.effect.race([decoder.flush()]);
			} catch (error) {
				codec.fail(decoder, error);
			}
		}
		if (effect.abort.aborted || attempt.failure.peek()) return;
		if (codec.restarted && utterance.written === undefined) {
			attempt.escalate(codec.restarted);
			return;
		}
		// An empty selection is authoritative too. Its predecessor must not keep
		// decoding just because there was no decoded frame to cut over on.
		if (!attempt.active.peek()) this.#takeover(attempt, Duration.ZERO);
		this.#finish.set("read");
		const { written } = utterance;
		const end = attempt.end === undefined ? written : Math.min(written ?? attempt.end, attempt.end);
		this.#declare(end ?? 0);
		// A reset leaves nothing to play out, so the rendition ends at once.
		if (end !== undefined) await this.#track.wait(Duration.micros(end), utterance.effect.abort);
		if (effect.abort.aborted) return;
		this.#finish.set("played");
		this.#track.finish();
	}

	// Declare where the publisher's audio ends on the ring, at `end` in microseconds.
	#declare(end: number, ring = this.#ring.peek()): void {
		ring?.end(end);
		this.#handover.declared(end);
	}

	// Count and place decoded audio, returning where the PCM written ends, in microseconds.
	#emit(sample: AudioData, utterance: Utterance): number | undefined {
		const { attempt, terminal } = utterance;
		if (utterance.effect.abort.aborted || attempt.failure.peek()) return;
		// Whatever becomes of it, the output answers the frames it was decoded from, so the gate counts
		// only what still decodes. Reported after any insert, so the gate always counts the frame as
		// either decoding or in the ring.
		// Pre-roll output answers no frame: it only primes the decoder, and the warmup trims it. It is
		// not counted as decoded either, since the frames it came from already were.
		const preroll = terminal.primes(sample);
		if (!preroll) this.#count(attempt.key, { decoded: 1 });
		const decoded = sample.timestamp + (sample.numberOfFrames / sample.sampleRate) * 1_000_000;
		let landed: number | undefined;
		try {
			landed = this.#place(sample, utterance);
		} finally {
			if (!preroll && attempt.active.peek())
				this.#ring.peek()?.decoded(decoded, landed === undefined ? undefined : terminal.delay);
		}
		return landed;
	}

	// Trim the output and write it to the ring, returning where the PCM written ends.
	// Microseconds, as the ring takes them.
	#place(sample: AudioData, utterance: Utterance): number | undefined {
		const { attempt, terminal } = utterance;
		let { timestamp, frameOffset, frames } = terminal.span(sample);
		const ring = this.#ring.peek();
		if (!frames || !ring) return;
		// Codec preroll may briefly place a sample before media time zero. Clip it before
		// constructing a Duration, whose invariant is non-negative and finite.
		if (timestamp < 0) {
			const trim = Math.min(frames, Math.ceil((-timestamp * sample.sampleRate) / 1_000_000));
			frameOffset += trim;
			frames -= trim;
			timestamp += (trim * 1_000_000) / sample.sampleRate;
		}
		if (!Number.isFinite(timestamp) || frames <= 0 || frameOffset < 0) return;

		// A joining decoder can see history behind the playing ring. Use it only to
		// prime the codec, never to truncate audio that's still due.
		const end = timestamp + (frames / sample.sampleRate) * 1_000_000;
		const stale = ring.stale(end);
		if (!attempt.active.peek() && (stale || ring.rendered(end))) {
			this.#overdue(utterance);
			return;
		}
		if (stale) return;

		// Firefox's Opus decoder sometimes outputs more channels than requested
		// (e.g. 6 for stereo). Only the advertised planes carry source audio.
		const channels = Math.min(sample.numberOfChannels, attempt.config.numberOfChannels);
		if (channels <= 0) return;
		const channelData: Float32Array[] = [];
		for (let channel = 0; channel < channels; channel++) {
			if (frameOffset === 0) {
				const data = new Float32Array(frames);
				sample.copyTo(data, { format: "f32-planar", planeIndex: channel, frameCount: frames });
				channelData.push(data);
				continue;
			}
			// WebKit's GStreamer port (Linux WebKitGTK and WPE) reads out of bounds converting
			// interleaved audio to planar at a nonzero frameOffset, and its hardened builds abort the
			// page. Opus pre-skip trims the first frame of every stream, so copy the whole plane and
			// trim it here.
			const data = new Float32Array(sample.numberOfFrames);
			sample.copyTo(data, { format: "f32-planar", planeIndex: channel });
			channelData.push(data.slice(frameOffset, frameOffset + frames));
		}

		// Hand off to the ring, which transfers the ArrayBuffers.
		let pcm = { timestamp: Duration.micros(timestamp), channels: channelData };
		if (sample.sampleRate !== ring.rate) {
			if (utterance.resample?.rate !== sample.sampleRate || utterance.resample.channels !== channels) {
				utterance.resample = {
					rate: sample.sampleRate,
					channels,
					converter: new Browser.Resampler({ from: sample.sampleRate, to: ring.rate, channels }),
				};
			}
			const converted = utterance.resample.converter.push(pcm);
			if (!converted) return;
			pcm = converted;
		} else utterance.resample = undefined;
		const output = Browser.remix(pcm.channels, ring.channels);
		// Only usable PCM can take over. A short frame may just fill the filter's lookahead.
		this.#takeover(attempt, pcm.timestamp);

		const landed = pcm.timestamp.add(Duration.secs(output[0].length / ring.rate));
		const landedMicros = landed.asMicros();
		this.#written = this.#written === undefined ? landedMicros : Math.max(this.#written, landedMicros);
		ring.insert(pcm.timestamp.asMicros(), output);
		this.#addDecodeBuffered(pcm.timestamp, landed);
		return landedMicros;
	}

	// A usable frame or a definitive silence boundary replaces the old tail.
	//
	// A replacement's group opens up to its join span behind live, so its first frame, or an end it
	// declared before that frame, can land behind the outgoing tail, near the playhead. Cutting there
	// would leave the ring only what the replacement decoded so far, so the outgoing audio stays
	// until the replacement's own writes reach over it.
	#takeover(attempt: Attempt, timestamp: Duration): void {
		if (!attempt.active.peek()) this.#activate(attempt);
		const takeover = this.#handover.takeover();
		if (!takeover) return;
		const tail = this.#decodeBuffered.peek().at(-1)?.end;
		const cut = tail ? timestamp.max(tail) : timestamp;
		const ring = this.#ring.peek();
		ring?.truncate(cut.asMicros());
		if (takeover.end !== undefined) ring?.end(takeover.end);
		this.#truncateDecodeBuffered(cut);
	}

	// A replacement that only ever arrives behind the playhead never lands a frame to take over with,
	// as one trailing by more than its catalog says. Once a whole window of its arrivals has, move the
	// clock back to where it plays, or keep the outgoing audio if its delay can't reach that far. A
	// buffered playhead moves for no arrival.
	#overdue({ attempt, trail }: Utterance): void {
		if (!trail || trail.latest - trail.since < FOLLOW || attempt.refill) return;
		if (!this.#track.reaches(trail.least, this.sync.policy.peek())) return;
		this.#activate(attempt, trail.least);
	}

	// Hand over to a replacement that declared an end before any PCM. It may be muted, with nothing to
	// play, or its publisher may have just marked where it idled, ahead of the audio this subscription
	// resumed. Only what follows tells them apart, so the outgoing audio keeps decoding until the clock
	// passes where a resumed group could still play, unless PCM takes over first. That span leaves out
	// the lookahead, which moves when audio arrives, not when it plays.
	async #yield(utterance: Utterance): Promise<void> {
		if (utterance.yielding) return;
		utterance.yielding = true;
		const { attempt, effect, terminal } = utterance;
		const now = this.sync.now();
		if (now) {
			const delay = this.sync.out.delay.peek();
			const held = this.#ring.peek()?.held(delay) ?? delay;
			await this.#track.wait(now.add(holeWait(held, this.sync.in.stretch.peek())), effect.abort);
		}
		utterance.yielding = false;
		// A later utterance retires the end, so its PCM takes over instead.
		const { end } = terminal;
		if (effect.abort.aborted || attempt.active.peek() || end === undefined) return;
		this.#takeover(attempt, Duration.micros(Math.max(0, end - terminal.delay)));
	}

	#addDecodeBuffered(start: Duration, end: Duration): void {
		if (start.gt(end)) return;

		// A new array of new ranges, since the merged copy hands them to `buffered` by reference.
		this.#decodeBuffered.update((current) => {
			// Extend range if new sample overlaps or is adjacent (1ms tolerance for float precision)
			const i = current.findIndex((range) => start.le(range.end.add(ADJACENT)) && end.ge(range.start));
			if (i >= 0) {
				const range = current[i];
				return current.with(i, { start: range.start.min(start), end: range.end.max(end) });
			}
			return [...current, { start, end }].sort((a, b) => a.start.cmp(b.start));
		});
	}

	// Drop reported decode ranges at or after `timestamp`, mirroring a ring truncation.
	#truncateDecodeBuffered(timestamp: Duration): void {
		this.#decodeBuffered.update((current) => {
			let n = current.length;
			while (n > 0 && current[n - 1].start.ge(timestamp)) n--;
			const kept = current.slice(0, n);
			const last = kept.at(-1);
			if (last?.end.gt(timestamp)) kept[n - 1] = { start: last.start, end: timestamp };
			return kept;
		});
	}

	#trimDecodeBuffered(timestamp: Duration): void {
		this.#decodeBuffered.update((current) => {
			// Drop the ranges that ended before `timestamp` and clip the first one left.
			const i = current.findIndex((range) => range.end.ge(timestamp));
			if (i < 0) return [];
			const first = current[i];
			return [{ start: first.start.max(timestamp), end: first.end }, ...current.slice(i + 1)];
		});
	}

	/**
	 * Interrupt playback: in live mode, drop all audio already received, whether decoded, queued, or still
	 * unread, and play on from the first frame to arrive afterwards. Utterances that should all play need
	 * no reset between them, since an end the publisher declares keeps the audio before it.
	 *
	 * Dropping received media applies to live playback only. In DVR mode this flushes the audio buffer and
	 * re-anchors, and history reads on from where it was.
	 */
	reset(): void {
		if (this.sync.mode.peek() === "live") this.#interrupt();
		this.#flush();
	}

	/** The rendition a reset would cut off: the latest to send audio. @internal */
	cut(): Catalog.AudioConfig | undefined {
		const attempt = [this.#pending.peek(), this.#active].find((attempt) => attempt?.cursor?.received);
		return attempt && this.source.out.catalog.peek()?.renditions[attempt.key.id];
	}

	// End each attempt's utterance, leaving its subscription to read past what was received by now.
	#interrupt(): void {
		const reset = now();
		for (const cursor of this.#cursors) {
			cursor.reset = reset;
			cursor.dropped = cursor.received;
		}
		for (const attempt of [this.#active, this.#pending.peek()]) {
			if (!attempt?.cursor) continue;
			attempt.cut = attempt.reached !== undefined;
			attempt.utterance?.effect.close();
			attempt.utterance = undefined;
		}
		// The replaced rendition has nothing left to play out, so its replacement takes over now and its
		// arrivals place the clock.
		const pending = this.#pending.peek();
		if (pending?.cursor) this.#activate(pending);
		this.#interrupted.set(true);
	}

	// Whether nothing is due until the utterance after a reset. The ring ends that silence itself, once
	// the utterance plays.
	#quiet(): boolean {
		return this.#waiting.peek() && this.#played;
	}

	// Flush what was decoded and re-stall the ring, which the decode loop refills from where it is.
	#flush(): void {
		this.#written = undefined;
		this.#decodeBuffered.set([]);
		this.#queued.set(undefined);
		this.#out.buffered.set([]);
		this.#ring.peek()?.reset(this.#quiet());
	}

	// Apply an ordered container read before handling it, reporting whether a codec epoch ended: a
	// gap, or a later group after a declared end. The ring learns where a declared silence starts and
	// that the next utterance follows it; the timeline and the shared clock carry on through both.
	#onRead(utterance: Utterance, read: Container.Read): boolean {
		const { attempt, effect, terminal } = utterance;
		// Decoded audio stops a pre-skip short of a declared end when the publisher left its codec's
		// lookahead unflushed, so the ring takes the end that early.
		const reset = terminal.update(read, attempt.read);
		if (!attempt.active.peek()) {
			if (read.kind === "end") effect.spawn(() => this.#yield(utterance));
			return reset;
		}
		// A new utterance starts before its own end is declared, which can open its group.
		if (reset && read.kind !== "gap") {
			this.#ring.peek()?.next();
			this.#handover.declared(undefined);
		}
		if (read.kind === "end") this.#declare(read.end.asMicros() - terminal.delay);
		return reset;
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
		this.#out.jitter.set(undefined);
	}
}

// Tighten an attempt's end to its catalog entry's, reporting whether it moved. An end only moves
// earlier, and one that was declared stays when the entry leaves the catalog.
function tighten(attempt: Attempt, catalog: Catalog.Audio | undefined): boolean {
	const config = catalog?.renditions[attempt.key.id];
	const end = Catalog.micros(config?.end, config?.timescale);
	if (end === undefined || (attempt.end !== undefined && end >= attempt.end)) return false;
	attempt.end = end;
	attempt.utterance?.terminal.close(end);
	return true;
}

// Fold a pending replacement's arrival into its trail.
function trail(utterance: Utterance, { arrival, timestamp }: Container.ReceivedFrame): void {
	const at = arrival.since(Instant.ZERO).asMillis();
	const ref = at - timestamp.asMillis();
	const { since, least } = utterance.trail ?? { since: at, least: ref };
	utterance.trail = { since, latest: at, least: Math.min(least, ref) };
}

// Whether `at` is further along a track than `other`, if that is known.
function past(at: Position, other: Position | undefined): boolean {
	return !other || at.group > other.group || (at.group === other.group && at.frames > other.frames);
}

// How far before where it plays a join reads, so the codec converges first.
function warmup(config: { warmup?: number }): Duration {
	return Duration.millis(config.warmup ?? 0).min(DELAY_MAX);
}

// Run `task` for one decode attempt or audio graph, reporting through `failure` any error that is not
// `effect`'s own cancellation.
function spawnFatal(effect: Effect, failure: Signal<Error | undefined>, task: () => Promise<void>): void {
	effect.spawn(async () => {
		try {
			await task();
		} catch (error) {
			if (effect.abort.aborted) return;
			failure.set(error instanceof Error ? error : new Error(String(error)));
		}
	});
}

// How long a frame plays: its packet's own duration, else the codec's frame, else nothing.
function readDuration(frame: Container.Frame, config: DecoderConfig): Duration {
	return packetDuration(config.codec, frame) ?? frameDuration(config) ?? Duration.ZERO;
}

// Released reads are timestamp ordered and remain owned by the decode loop while it waits. Count
// their actual duration, not the distance to the next packet, which could include missing audio.
function queuedRanges(reads: FrameRead[], config: DecoderConfig): Container.BufferedRanges {
	const ranges: Container.BufferedRanges = [];
	for (const { frame } of reads) {
		const start = frame.timestamp;
		const end = start.add(readDuration(frame, config));
		const last = ranges.at(-1);
		if (last && start.le(last.end.add(ADJACENT))) last.end = last.end.max(end);
		else ranges.push({ start, end });
	}
	return ranges;
}
