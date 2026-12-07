import * as Browser from "@moq/browser";
import { Duration, type Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import type * as Moq from "@moq/net";
import { type Computed, Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { hosted } from "../assets.ts";
import { base64ToBytes } from "../base64.ts";
import { arrivedAt, type Counter, type Key, type Received, Tally } from "../feedback.ts";
import { type Failure, failureMoved, nextMedia, subscribeMedia } from "../media.ts";
import { DELAY_MAX, type Sync, type Track } from "../sync.ts";
import { AudioBuffer, type EndCause, holeWait } from "./buffer.ts";
import {
	type DecoderConfig,
	decoderDescription,
	frameDuration,
	type PlaybackIdentity,
	packetDuration,
	playbackIdentity,
} from "./config.ts";
import { Handover } from "./handover.ts";
import { bound, maxDelay, ringHold, target } from "./latency.ts";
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
	// Whether to download the audio track. Defaults to true.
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
	/** Fatal decode failure, cleared when another source is selected. */
	error: Getter<Error | undefined>;
	context: Getter<AudioContext | undefined>;

	// The root of the audio graph, which can be used for custom visualizations.
	// Downcast to AudioNode so it matches Publish.Audio
	root: Getter<AudioNode | undefined>;

	sampleRate: Getter<number | undefined>;
	stats: Getter<Stats | undefined>;

	// The playback timestamp sounding at the speaker, as of the worklet's last report.
	timestamp: Getter<Duration | undefined>;

	// Whether the audio buffer is stalled (waiting to fill). A silence the publisher declared, such as
	// a push-to-talk mute, is not a stall.
	stalled: Getter<boolean>;

	// Whether the publisher finished the selected rendition and the clock reached the end of its audio.
	ended: Getter<boolean>;

	// Combined buffered ranges (network jitter + decode buffer)
	buffered: Getter<Container.BufferedRanges>;
};

// What the audio graph is built for. `catalog` is the advertised rate and `sampleRate` the rate the
// decoder actually outputs, which can differ (Opus decodes to 48kHz on Chrome/Firefox but to the
// configured rate on Safari). Until a frame arrives the graph is pre-built at the advertised rate.
type Shape = {
	catalog: number;
	sampleRate: number;
	channels: number;
};

// How the running subscription's track ended: `drained` once its reader reached the end, having
// declared a clean finish's end or cut what an unfinished track queued.
type Delivery = {
	drained: Signal<boolean>;
};

// One shape's audio context, with the effect owning it, its worklet, and its ring once loaded.
type Graph = {
	context: AudioContext;
	effect: Effect;
	ring?: AudioBuffer;
	// Kept past its run to play out the audio it held.
	retained: boolean;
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
	/** Renditions that failed to decode. */
	errors: number;
	/** Times playback stalled waiting for audio once it had played. */
	stalls: number;
	/** Total time spent in finished stalls. */
	stalled: Duration;
	/** The newest received media timestamp and the wall time it arrived. */
	arrival?: { timestamp: Duration; wall: Wall };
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
	config: DecoderConfig;
	failure: Signal<Error | undefined>;
	path: Moq.Path.Valid;
	key: Key;
	// The same track read in key order, which decides every hole.
	ordered: Moq.Track.Ordered;
	drained: Signal<boolean>;
	// Aborts once the track ends unfinished, which decode admission hears while it holds a frame.
	lost: AbortSignal;
};

// The newest container consumer, the path it reads, and its codec, whose estimate a replacement
// continues.
type Consumed = { path: Moq.Path.Valid; codec: string; consumer: Container.Consumer };

// What the decoder does with the selected rendition. Only a running rendition counts a stall.
type Phase =
	// Not decoding. A stop keeps the last consumer, so a rendition resumed after a pause or a mute
	// continues its estimate: the listener's stop says nothing about the path.
	| { kind: "stopped"; consumer?: Consumed; paused?: boolean }
	// Decoding the rendition at `key` into the ring, which an underrun or a stall is counted against.
	| {
			kind: "running";
			key: Key;
			// The catalog fields the reader opened with, which a restore must still match to keep it.
			identity: string;
			catalog: Moq.Broadcast.Consumer["closed"] | undefined;
			buffered: boolean;
			close: () => void;
			delivery: Delivery;
			retiring?: boolean;
			consumer?: Consumed;
	  }
	// The source failed to decode, and stays failed until another source is selected.
	| { kind: "failed"; failure: Failure };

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

	readonly #out = {
		error: new Signal<Error | undefined>(undefined),
		context: new Signal<AudioContext | undefined>(undefined),
		root: new Signal<AudioNode | undefined>(undefined),
		sampleRate: new Signal<number | undefined>(undefined),
		stats: new Signal<Stats | undefined>(undefined),
		timestamp: new Signal<Duration | undefined>(undefined),
		stalled: new Signal<boolean>(true),
		ended: new Signal<boolean>(false),
		buffered: new Signal<Container.BufferedRanges>([]),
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
	#queued = new Signal<Container.BufferedRanges | undefined>(undefined);

	// Audio ring bridging the main thread and the worklet.
	#ring = new Signal<AudioBuffer | undefined>(undefined);

	// The context, worklet, and ring are keyed on this alone. A return with the same shape reuses
	// the graph.
	#shape = new Signal<Shape | undefined>(undefined);

	// The graph built for the current shape, and the rings of earlier graphs still playing out the
	// audio they held when the shape changed, each with what releases it.
	#graph?: Graph;
	#tails = new Map<AudioBuffer, { release: () => void; open: boolean }>();
	// Bumped once the successor's first frame cuts the tails that had no end of their own.
	#tailEnds = new Signal(0);

	// The rendition is absent and the ring has drained its tail, so the graph has nothing to play.
	readonly #idle: Computed<boolean>;

	// Ordered epoch and endpoint state from the container consumer.
	#terminal = new Terminal();

	// The container consumer's arrival estimate, unset while nothing is subscribed.
	#measured = new Signal<Duration | undefined>(undefined);

	// The subscription's live join max: the shared budget, raised to the delay plus the estimator's ceiling.
	#subscribeMaxDelay = new Signal<Duration>(Duration.ZERO);
	// The subscription's min delay: the playout delay plus the warmup, where the publisher starts a
	// live join.
	#subscribeMinDelay = new Signal<Duration>(Duration.ZERO);
	// The ordered reader's max delay, how long it waits for a missing group before reporting a gap:
	// as long as the ring could still play it, plus the warmup the subscription adds.
	#readMaxDelay = new Signal<Duration>(Duration.ZERO);
	// The container consumer's delay: the playout delay to start at and the shared budget. Its warmup
	// reaches the start further back, to the media the decoder primes on.
	#delay = new Signal<Container.Delay>({});

	// The codec's frame duration: the catalog constant, refined by each frame's own duration.
	#frame = new Signal<Duration | undefined>(undefined);

	// Which subscription the ring's buffered samples came from. See #runDecoder.
	#handover = new Handover();

	// The broadcast identity the ring's timeline belongs to. See #runDecoder.
	#stream?: Moq.Broadcast.Consumer["closed"];

	#signals = new Effect();
	#phase = new Signal<Phase>({ kind: "stopped" });
	readonly #running: Computed<boolean>;

	// What each rendition delivered, for the feedback a viewer reports.
	#tally = new Tally();

	// The catalog fields that require a replacement subscription or decoder.
	readonly #identity: Computed<PlaybackIdentity | undefined>;

	// How the catalog offers the selected rendition. The selection holds one the catalog withdrew while
	// a replacement's support probe runs, so the decoder follows the catalog itself.
	readonly #offered: Computed<Offer | undefined>;

	constructor(props: DecoderProps) {
		this.in = {
			enabled: getter(props?.enabled ?? true),
			priority: getter(props?.priority ?? Catalog.PRIORITY.audio),
		};

		this.source = props.source;
		this.sync = props.sync;
		// The "auto" playout target this track needs, per doc/concept/audio-jitter.md.
		const playout = this.#signals.computed((effect) => {
			const measured = effect.get(this.#measured);
			if (measured === undefined) return undefined;
			const delay = effect.get(this.source.out.config)?.delay;
			const ring = effect.get(this.#ring);
			return target({
				measured,
				advertised: effect.get(this.source.out.jitter),
				frame: effect.get(this.#frame),
				delay: delay !== undefined ? Duration.millis(delay) : undefined,
				// Audio is placed on the clock where it is heard, so video waits for the output too.
				output: ring ? effect.get(ring.output) : undefined,
			});
		});
		const startup = this.#signals.computed((effect) => {
			if (!effect.get(this.in.enabled)) return undefined;
			const phase = effect.get(this.#phase);
			if (phase.kind !== "running" || !phase.retiring) {
				if (effect.get(this.source.pending)) return null;
				if (!effect.get(this.source.out.config)) return undefined;
			}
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
			const complete = finish !== undefined || effect.get(this.#complete);
			return {
				start: span.start,
				end: span.end.add(queued.min(ringHold(held))),
				lead: delay.saturatingSub(held),
				complete,
			};
		});
		this.#track = this.sync.track({ target: playout, startup });
		this.#signals.cleanup(() => this.#track.close());
		this.#identity = this.#signals.computed((effect) => {
			const config = effect.get(this.source.out.config);
			return config ? playbackIdentity(config) : undefined;
		});
		this.#offered = this.#signals.computed((effect) => {
			const broadcast = effect.get(this.source.in.broadcast);
			const track = effect.get(this.source.out.track);
			if (!broadcast || track === undefined) return undefined;
			return offering(effect.get(broadcast.out.catalog), track);
		});
		this.#running = this.#signals.computed((effect) => effect.get(this.#phase).kind === "running");
		this.#idle = this.#signals.computed((effect) => {
			if (effect.get(this.source.out.config) !== undefined) return false;
			const ring = effect.get(this.#ring);
			// Read whatever the stall says: a retiring reader's next clip lands while the ring still reports
			// an earlier pause's silence, and must wake a graph suspended for it.
			const empty = effect.get(this.#decodeBuffered).length === 0;
			// A ring still reporting the silence of an earlier pause can hold the next clip, so silence
			// counts only once the playhead reached the end declared for what the ring holds.
			return (
				(effect.get(this.#out.stalled) && empty) ||
				(!!ring && effect.get(ring.silent) && ring.played(effect.get(ring.timestamp)))
			);
		});

		this.#signals.run(this.#runSubscribeMaxDelay.bind(this));
		this.#signals.run(this.#runWorklet.bind(this));
		this.#signals.run(this.#runEnabled.bind(this));
		this.#signals.run(this.#runLatency.bind(this));
		this.#signals.run(this.#runDecoder.bind(this));
		this.#signals.run(this.#runStalls.bind(this));
		this.#signals.run((effect) => this.#out.ended.set(effect.get(this.#finish) === "played"));
	}

	/**
	 * What this decoder received and played of each rendition in the catalog of the broadcast at
	 * `path`, keyed by rendition ID, for the feedback a viewer reports.
	 * @internal
	 */
	feedback(path: Moq.Path.Valid): Record<string, Received> {
		return this.#tally.report(path);
	}

	// Count into a rendition's feedback and the decoder's running totals.
	#count(key: Key | undefined, counts: Partial<Record<Counter, number>>, totals?: (stats: Stats) => Partial<Stats>) {
		if (key) this.#tally.count(key, counts);
		if (totals) this.#out.stats.update((current) => ({ ...(current ?? EMPTY), ...totals(current ?? EMPTY) }));
	}

	// Count a received frame and whether it arrived too late for playout.
	#receive(key: Key, frame: Container.ReceivedFrame, timestamp: Duration, late: boolean): void {
		// How far the playhead trails what arrived, decoded or not, is the level the ring steers on.
		this.#ring.peek()?.received(timestamp.add(this.#frame.peek() ?? Duration.ZERO));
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

			const end = this.#tally.stall(phase.key);
			this.#count(undefined, {}, (stats) => ({ stalls: stats.stalls + 1 }));
			inner.cleanup(() => {
				const duration = end();
				this.#count(undefined, {}, (stats) => ({ stalled: stats.stalled.add(Duration.millis(duration)) }));
			});
		});
	}

	// The subscription reaches the estimator's 2 s ceiling past the delay, whatever the stretch, since a
	// group the relay expires is never observed: a subscription cut to the target would leave the
	// estimate rising one bucket at a time. The container consumer reads it only to observe every
	// arrival, and drops aged media at the same max delay.
	//
	// The ordered reader delivering the audio decides each hole, giving up on a missing group once the
	// ring could no longer play it: past what the ring holds of the delay and the stretch bound it still
	// plays late audio within, which follow the delay, the stretch, and the output latency. Both carry
	// the warmup, so the start reaches the media the decoder primes on. See doc/concept/audio-jitter.md.
	#runSubscribeMaxDelay(effect: Effect): void {
		const budget = this.#budget(effect);
		const delay = budget.delay;
		const max = maxDelay(budget);
		const warmup = Duration.millis(effect.get(this.source.out.config)?.warmup ?? 0).min(DELAY_MAX);
		const ring = effect.get(this.#ring);
		if (ring) effect.get(ring.output);
		const held = ring ? ring.held(delay) : delay;
		this.#delay.set({ min: delay, max });
		this.#subscribeMinDelay.set(delay.add(warmup));
		this.#subscribeMaxDelay.set(max.add(warmup));
		this.#readMaxDelay.set(holeWait(held, bound(budget)).add(warmup));
	}

	// The shared delay and max delay, and the stretch threshold the ring skips past.
	#budget(effect: Effect): { delay: Duration; maxDelay: Duration; stretch: Duration } {
		return {
			delay: effect.get(this.sync.out.delay),
			maxDelay: effect.get(this.sync.out.maxDelay),
			stretch: effect.get(this.sync.in.stretch),
		};
	}

	#updateShape(config: DecoderConfig): void {
		// A rendition matching either the advertised or the decoded rate keeps the graph, and with it the
		// rate #emit learned from the decoder.
		const shape = this.#shape.peek();
		const rate = shape?.catalog === config.sampleRate || shape?.sampleRate === config.sampleRate;
		if (rate && shape?.channels === config.numberOfChannels) return;

		this.#reshape({
			catalog: config.sampleRate,
			sampleRate: config.sampleRate,
			channels: config.numberOfChannels,
		});
	}

	// Rebuild the graph for `shape`. Audio the outgoing ring still holds keeps its graph until it plays
	// out, so a successor with another rate or channel count starts beside the tail instead of cutting it.
	#reshape(shape: Shape): void {
		const graph = this.#graph;
		const ring = graph?.ring;
		// The decode buffer counts what reached the ring unplayed, which the worklet may not have
		// reported yet: a clip flushed before it starts, or one after a silence it still reports.
		const playing = ring !== undefined && !ring.stalled.peek() && !ring.silent.peek();
		if (graph && ring && graph.context.state === "running" && (playing || this.#decodeBuffered.peek().length > 0)) {
			graph.retained = true;
			const release = () => {
				if (!this.#tails.delete(ring)) return;
				graph.effect.close();
			};
			// Nothing more reaches this ring, so audio without a declared end ends where it was written,
			// which the successor's first frame can cut shorter.
			const open = ring.declared === undefined;
			if (open) ring.end(ring.written ?? ring.timestamp.peek());
			this.#tails.set(ring, { release, open });
			// Played out once the playhead reaches the end declared for it. A playhead that moved or a ring
			// that fell silent says nothing before then, since the next utterance after a pause moves both
			// before it plays.
			graph.effect.run((effect) => {
				effect.get(this.#tailEnds);
				effect.get(ring.silent);
				// Closed from outside the run that saw it end, which is still executing.
				if (ring.played(effect.get(ring.timestamp))) queueMicrotask(release);
			});
		}
		this.#shape.set(shape);
	}

	// Release every graph still playing a tail.
	#closeTails(): void {
		for (const { release } of [...this.#tails.values()]) release();
	}

	#runWorklet(effect: Effect): void {
		// It takes a second or so to initialize the AudioContext/AudioWorklet, so do it even if disabled.
		// This is less efficient for video-only playback but makes muting/unmuting instant.
		const shape = effect.get(this.#shape);
		if (!shape) return;
		// Rendition absence keeps the graph warm, but a disabled broadcast releases its resources.
		const broadcast = effect.get(this.source.in.broadcast);
		if (!broadcast || !effect.get(broadcast.in.enabled)) {
			this.#closeTails();
			return;
		}

		const { sampleRate, channels: channelCount } = shape;
		const buffered = effect.get(this.sync.out.buffered);

		// Expose the rate the graph actually runs at.
		effect.set(this.#out.sampleRate, sampleRate);

		const context = new AudioContext({
			latencyHint: "interactive", // We don't use real-time because of the buffer.
			sampleRate,
		});
		effect.set(this.#out.context, context);

		// The context, worklet, and ring live on their own effect, which a reshape can keep playing
		// out its tail after this run ends.
		const graph: Graph = { context, effect: new Effect(), retained: false };
		graph.effect.cleanup(() => context.close());
		this.#graph = graph;
		effect.cleanup(() => {
			if (this.#graph === graph) this.#graph = undefined;
			if (!graph.retained) graph.effect.close();
		});

		effect.spawn(async () => {
			// Register the AudioWorklet processor, racing the load against teardown. If teardown wins,
			// `loaded` is undefined and we bail before constructing the node: the module registration was
			// abandoned, so building against its name would throw. Gate on the race result, not
			// `context.state`, because `AudioContext.close()` only flips `.state` to "closed" synchronously
			// on Chrome (Firefox/Safari report "suspended").
			const loaded = await effect.race([
				RenderWorklet(hosted.url).then(async (url) => {
					await context.audioWorklet.addModule(url);
					return true;
				}),
			]);
			if (!loaded) return;

			// Create the worklet node. outputChannelCount must be set explicitly
			// so the process() callback receives a matching channel layout.
			// Firefox defaults differently than Chrome otherwise.
			const worklet = new AudioWorkletNode(context, "render", {
				channelCount,
				channelCountMode: "explicit",
				outputChannelCount: [channelCount],
			});
			graph.effect.cleanup(() => worklet.disconnect());

			const ring = new AudioBuffer(worklet, {
				channels: channelCount,
				rate: sampleRate,
				delay: this.sync.out.delay.peek(),
				buffered,
				clock: this.sync,
				playing: this.sync.playing,
			});
			graph.effect.cleanup(() => ring.close());
			graph.ring = ring;
			// An end read before the ring existed, such as a cold join during a mute, still declares
			// the silence.
			const end = this.#terminal.end;
			if (end !== undefined) this.#declare(end - this.#terminal.delay, "media", ring);
			effect.set(this.#ring, ring);

			// Mirror ring state (timestamp/stalled) onto our public signals, until the ring closes.
			effect.run((inner) => {
				const ts = Duration.micros(inner.get(ring.timestamp));
				this.#out.timestamp.set(ts);
				this.#trimDecodeBuffered(ts);
			});
			effect.cleanup(() => this.#out.timestamp.set(undefined));
			effect.run((inner) => {
				this.#out.stalled.set(inner.get(ring.stalled) && !inner.get(ring.silent));
			});
			effect.cleanup(() => this.#out.stalled.set(true));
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
				this.#count(undefined, {}, (stats) => ({ skips: stats.skips + added }));
			});
			// Each ring's totals start at zero too, so carry each forward by its rise.
			let trimmed = Duration.ZERO;
			let accelerated = Duration.ZERO;
			effect.run((inner) => {
				const total = inner.get(ring.trimmed);
				const added = total.sub(trimmed);
				trimmed = total;
				if (added.gt(Duration.ZERO))
					this.#count(undefined, {}, (stats) => ({ trimmed: stats.trimmed.add(added) }));
			});
			effect.run((inner) => {
				const total = inner.get(ring.accelerated);
				const added = total.sub(accelerated);
				accelerated = total;
				if (added.gt(Duration.ZERO)) {
					this.#count(undefined, {}, (stats) => ({ accelerated: stats.accelerated.add(added) }));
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
			this.reset();
			return;
		}

		if (!context) return;

		// The context is built at page load (see #runWorklet), before any user gesture, so it
		// must be started from a real interaction.
		Browser.Gesture.unlock(effect, context);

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

	#runDecoder(effect: Effect): void {
		// The reorder policy belongs to the playback mode, so a mode change starts a new reader.
		const buffered = effect.get(this.sync.out.buffered);
		const running = effect.get(this.in.enabled) && !effect.get(this.sync.out.instant);
		const broadcast = effect.get(this.source.in.broadcast);
		const catalog = broadcast ? effect.get(broadcast.out.active)?.closed : undefined;
		const track = effect.get(this.source.out.track);
		const offered = effect.get(this.#offered);
		const playback = effect.get(this.#identity);

		// Honor a per-rendition `broadcast` override: subscribe on the resolved source
		// broadcast instead of the catalog's own broadcast. A stopped decoder resolves it only to
		// tell whether a failure's source is still selected.
		const phase = this.#phase.peek();
		const active =
			broadcast && track && playback && (running || phase.kind === "failed")
				? broadcast.relativeBroadcast(effect, playback.broadcast)
				: undefined;
		const key = playback && JSON.stringify(playback);

		// A failure belongs to its source: selecting another clears it, even while muted or paused.
		if (phase.kind === "failed") {
			if (failureMoved(phase.failure, { broadcast: catalog, media: active?.closed, track, identity: key })) {
				this.#phase.set({ kind: "stopped" });
				this.#out.error.set(undefined);
			}
		}

		let disabled = false;
		if (phase.kind === "running") {
			const outgoing = offering(broadcast?.out.catalog.peek(), phase.key.id);
			disabled = outgoing === "disabled";
			// A removed rendition reads on until its track's own end decides: a clean finish drains what
			// it queued, and a track that ended unfinished cuts it.
			const kept =
				running &&
				broadcast &&
				effect.get(broadcast.in.enabled) &&
				phase.catalog === catalog &&
				phase.buffered === buffered;
			if (kept && outgoing === "absent" && !effect.get(phase.delivery.drained)) {
				if (!phase.retiring) this.#phase.set({ ...phase, retiring: true });
				return;
			}
			// Restored on the same track, so the reader it kept carries on, or stays at the end its track
			// reached rather than replay it. One restored on another track switches to it, as a remap does.
			// The source publishes the restored ID before its config, so the reader keeps retiring until
			// the playback identity resolves to compare.
			if (kept && phase.retiring && outgoing === "offered" && track === phase.key.id) {
				if (key === undefined) return;
				if (phase.identity === key) {
					this.#phase.set({ ...phase, retiring: false });
					return;
				}
			}
		}

		// A selection still on a removed rendition waits for a replacement's support probe, keeping the
		// outgoing estimate and opening nothing on it.
		if (
			running &&
			offered === "absent" &&
			(phase.kind === "stopped" ||
				(phase.kind === "running" &&
					phase.catalog === catalog &&
					phase.buffered === buffered &&
					broadcast &&
					effect.get(broadcast.in.enabled)))
		) {
			if (phase.kind === "running" && !phase.retiring) this.#phase.set({ ...phase, retiring: true });
			return;
		}

		// A source that already failed waits for another, and a disabled rendition stops now.
		if (
			!running ||
			!broadcast ||
			!track ||
			!playback ||
			!active ||
			!key ||
			offered !== "offered" ||
			this.#phase.peek().kind === "failed"
		) {
			this.#retire();
			// Warm the graph for the selected shape even when local decoding is disabled.
			if (playback) this.#updateShape(playback.decoder);
			return;
		}

		const config = playback.decoder;

		const failure = new Signal<Error | undefined>(undefined);
		const rendition: Key = { path: broadcast.in.name.peek(), id: track };
		const name = Catalog.track(playback, track);
		// End the old reader's ownership of the ring before the next one opens.
		if (phase.kind === "running") phase.close();

		// Another broadcast (a new name, or a republish) brings its own timeline, which a ring and a
		// clock anchored on the previous one would discard as already played.
		// Every handle to one identity shares `closed`, so it identifies the identity where the
		// handle itself does not.
		if (this.#stream !== undefined && this.#stream !== active.closed) {
			this.sync.reset();
			this.reset();
		} else if (phase.kind === "stopped" && phase.paused && this.#ring.peek()?.declared !== undefined) {
			// Resume a local pause at the live edge, even if the paused audio had a declared end.
			this.reset();
		} else if (disabled && this.#discardUnfinished(true)) {
			// The catalog can advance straight to the successor without showing the disabled snapshot.
			this.#track.reset();
		}
		this.#stream = active.closed;
		// Reshaped only once audio the switch cut is gone, so the outgoing graph keeps only a tail it plays.
		this.#updateShape(config);

		// The ring outlives this effect (it's keyed on the sample rate, channel count, and mode), so a
		// replacement subscription on the same broadcast (a rendition swap, or a fallback that stays
		// running) inherits whatever its predecessor decoded if that rendition is still offered or
		// already declared its end.
		// Samples are timestamp indexed, so the replacement overwrites the slots it lands on, but a
		// publisher writing ahead of real-time leaves seconds of tail beyond them. Drop that once the
		// replacement's first frame says where it starts.
		this.#handover.opened();

		const delivery: Delivery = { drained: new Signal(false) };
		// The attempt belongs to the decoder, so a catalog rerun can leave a clean tail decoding.
		const close = this.#signals.run((run) => {
			// A referenced broadcast is held by the selection effect. Keep its handle for a
			// clean drain after the catalog stops referring to it.
			const reference = playback.broadcast ? active.clone() : undefined;
			if (reference) run.cleanup(() => reference.close());
			const media = reference ?? active;
			run.run((inner) => {
				const error = inner.get(failure);
				if (!error) return;
				this.#count(rendition, { errors: 1 }, (stats) => ({ errors: stats.errors + 1 }));
				this.#out.error.set(error);
				this.#retire({ broadcast: catalog, media: active.closed, track, identity: key });
			});
			run.cleanup(() => this.#finish.set(undefined));
			const sub = subscribeMedia(run, {
				broadcast: media,
				track: name,
				priority: this.in.priority,
				delay: new Derived([this.#subscribeMinDelay, this.#subscribeMaxDelay], (min, max) => ({
					min,
					max,
				})),
			});
			// A second subscription to the same track, read in key order, delivers the audio; `sub`
			// only feeds the arrival estimate. Both share one upstream request, at the wider budget.
			const read = subscribeMedia(run, {
				broadcast: media,
				track: name,
				priority: this.in.priority,
				delay: new Derived([this.#subscribeMinDelay, this.#readMaxDelay], (min, max) => ({ min, max })),
			});
			if (!sub || !read) {
				this.#retire();
				return;
			}

			const ordered = read.ordered();
			// Admission can hold the loop short of the read that would report the track's end, so it
			// hears the subscription close unfinished directly.
			const lost = new AbortController();
			run.run((inner) => {
				if (inner.get(read.closed) instanceof Error) lost.abort();
			});

			// A config the probe accepted can still fail to parse (a malformed init segment or Opus
			// header). Report it like a decode failure, which also retires the outgoing estimate.
			const props: Attempt = {
				config,
				failure,
				path: media.path,
				key: rendition,
				ordered,
				drained: delivery.drained,
				lost: lost.signal,
			};
			spawnFatal(run, failure, async () => {
				if (config.container.kind === "cmaf") await this.#runCmafDecoder(run, sub, props);
				else this.#runLegacyDecoder(run, sub, props);
			});
		});
		// A swap or a resume keeps the outgoing consumer, whose estimate the replacement may continue.
		this.#phase.set({
			kind: "running",
			key: rendition,
			identity: key,
			catalog,
			buffered,
			close,
			delivery,
			consumer: phase.kind === "failed" ? undefined : phase.consumer,
		});
	}

	#runLegacyDecoder(
		effect: Effect,
		sub: Moq.Track.Subscriber,
		{ config, failure, path, key, ordered, drained, lost }: Attempt,
	): void {
		const preSkip =
			config.codec === "opus" && config.description
				? Catalog.Opus.preSkip(Catalog.Hex.toBytes(config.description))
				: 0;
		this.#terminal.clear(
			preSkip,
			Duration.millis(config.warmup ?? 0)
				.min(DELAY_MAX)
				.asMicros(),
		);
		const format =
			config.container.kind === "loc"
				? new Container.Loc.Format("audio")
				: config.container.kind === "raw"
					? new Container.Raw.Format(config)
					: config.container.kind === "cts"
						? new Container.Cts.Format(config)
						: new Container.Legacy.Format(config);
		// Create consumer with slightly less latency than the render worklet to avoid underflowing.
		// TODO include JITTER_UNDERHEAD
		const { consumer, read } = this.#consume(effect, sub, format, { config, path, ordered });

		spawnFatal(effect, failure, async () => {
			const loaded = await Browser.Libav.polyfill(hosted.url);
			if (!loaded || effect.abort.aborted) return;

			// Where the PCM written so far ends, in microseconds.
			let written: number | undefined;
			const decoder = new AudioDecoder({
				output: (data) => {
					const landed = this.#emit(data, key);
					if (landed !== undefined) written = Math.max(written ?? landed, landed);
				},
				error: (error) => failure.set(error),
			});
			effect.cleanup(() => {
				if (decoder.state !== "closed") decoder.close();
				// Closing drops what is still decoding, which a refill would otherwise wait on.
				this.#ring.peek()?.dropped();
			});

			const description = decoderDescription(
				config.codec,
				config.description ? Catalog.Hex.toBytes(config.description) : undefined,
			);
			const decoderConfig: AudioDecoderConfig = {
				codec: config.codec,
				sampleRate: config.sampleRate,
				numberOfChannels: config.numberOfChannels,
				description,
			};
			decoder.configure(decoderConfig);

			const order = this.#order();
			const play = async (reads: FrameRead[]) => {
				read.set({ newest: order.newest(reads), buffered: queuedRanges(reads, config) });
				if (await this.#play(effect, decoder, decoderConfig, order, ordered, reads, lost)) return true;
				// The track ended unfinished while admission held a frame, which is dropped unplayed like the
				// head the loop holds at an unfinished end.
				if (!effect.abort.aborted && lost.aborted) {
					if (this.#discardUnfinished()) this.#track.reset();
					drained.set(true);
				}
				return false;
			};
			for (;;) {
				const next = await nextMedia(consumer, effect.abort);
				if (effect.abort.aborted) return;
				// The track ended unfinished, so what it queued is cut rather than played out, unless nothing
				// followed its last declared end. A head it still holds followed every end it applied, so it
				// is dropped unplayed without waiting for room to place it.
				if (!next) {
					order.flush();
					if (this.#discardUnfinished()) this.#track.reset();
					drained.set(true);
					break;
				}
				if (next.kind !== "frame") {
					// A gap or end, or the track finishing, cuts a held head short.
					if (!(await play(order.flush()))) return;
					if (next.kind === "finish") {
						await this.#onFinish(effect, decoder, () => written, drained);
						break;
					}
					if (!(await this.#apply(effect, decoder, decoderConfig, order, ordered, next))) return;
					continue;
				}
				const { frame } = next;

				// Classify ingress before decoder backpressure changes the delivery clock.
				const timestamp = frame.timestamp;
				const late = this.#track.received(timestamp, frame.arrival);

				const duration = packetDuration(config.codec, frame);
				if (duration !== undefined) this.#frame.set(duration);

				this.#receive(key, frame, timestamp, late);

				if (!(await play(order.push(next)))) return;
			}
		});
	}

	async #runCmafDecoder(
		effect: Effect,
		sub: Moq.Track.Subscriber,
		{ config, failure, path, key, ordered, drained, lost }: Attempt,
	): Promise<void> {
		if (config.container.kind !== "cmaf") return; // just to help typescript

		const abort = effect.abort;
		const Cmaf = await import("@moq/hang/cmaf");
		if (abort.aborted) return;

		const initSegment = base64ToBytes(config.container.init);
		const init = Cmaf.decodeInitSegment(initSegment);
		const opusDescription = config.description ? Catalog.Hex.toBytes(config.description) : init.description;
		const preSkip = config.codec === "opus" && opusDescription ? Catalog.Opus.preSkip(opusDescription) : 0;
		this.#terminal.clear(
			preSkip,
			Duration.millis(config.warmup ?? 0)
				.min(DELAY_MAX)
				.asMicros(),
		);
		// The init segment never yields Opus's dOps, which is not the OpusHead WebCodecs takes.
		const description = decoderDescription(
			config.codec,
			config.description ? Catalog.Hex.toBytes(config.description) : init.description,
		);

		const { consumer, read } = this.#consume(effect, sub, new Cmaf.Format(init), { config, path, ordered });

		spawnFatal(effect, failure, async () => {
			const loaded = await Browser.Libav.polyfill(hosted.url);
			if (!loaded || effect.abort.aborted) return;

			// Where the PCM written so far ends, in microseconds.
			let written: number | undefined;
			const decoder = new AudioDecoder({
				output: (data) => {
					const landed = this.#emit(data, key);
					if (landed !== undefined) written = Math.max(written ?? landed, landed);
				},
				error: (error) => failure.set(error),
			});
			effect.cleanup(() => {
				if (decoder.state !== "closed") decoder.close();
				// Closing drops what is still decoding, which a refill would otherwise wait on.
				this.#ring.peek()?.dropped();
			});

			// Configure decoder with description from catalog
			const decoderConfig: AudioDecoderConfig = {
				codec: config.codec,
				sampleRate: config.sampleRate,
				numberOfChannels: config.numberOfChannels,
				description,
			};
			decoder.configure(decoderConfig);

			const order = this.#order();
			const play = async (reads: FrameRead[]) => {
				read.set({ newest: order.newest(reads), buffered: queuedRanges(reads, config) });
				if (await this.#play(effect, decoder, decoderConfig, order, ordered, reads, lost)) return true;
				// The track ended unfinished while admission held a frame, which is dropped unplayed like the
				// head the loop holds at an unfinished end.
				if (!effect.abort.aborted && lost.aborted) {
					if (this.#discardUnfinished()) this.#track.reset();
					drained.set(true);
				}
				return false;
			};
			for (;;) {
				const next = await nextMedia(consumer, effect.abort);
				if (effect.abort.aborted) return;
				// The track ended unfinished, so what it queued is cut rather than played out, unless nothing
				// followed its last declared end. A head it still holds followed every end it applied, so it
				// is dropped unplayed without waiting for room to place it.
				if (!next) {
					order.flush();
					if (this.#discardUnfinished()) this.#track.reset();
					drained.set(true);
					break;
				}
				if (next.kind !== "frame") {
					// A gap or end, or the track finishing, cuts a held head short.
					if (!(await play(order.flush()))) return;
					if (next.kind === "finish") {
						await this.#onFinish(effect, decoder, () => written, drained);
						break;
					}
					if (!(await this.#apply(effect, decoder, decoderConfig, order, ordered, next))) return;
					continue;
				}
				const { frame } = next;

				const timestamp = frame.timestamp;
				const late = this.#track.received(timestamp, frame.arrival);

				const duration = packetDuration(config.codec, frame);
				if (duration !== undefined) this.#frame.set(duration);

				this.#receive(key, frame, timestamp, late);

				if (!(await play(order.push(next)))) return;
			}
		});
	}

	// Decode released frames, resetting the decoder before the first frame of a new codec epoch and
	// only then dropping one that is out of order. The terminal sees them in decode order, so it
	// anchors on the oldest. Reports whether to keep going.
	//
	// A new epoch (a gap, or a later group after a declared end) restarts the codec, never the
	// timeline: publishers keep timestamps moving forward across a declared end, so the PCM decoded
	// before it still plays and the shared clock stays anchored.
	async #play(
		effect: Effect,
		decoder: AudioDecoder,
		config: AudioDecoderConfig,
		order: Order<FrameRead>,
		ordered: Moq.Track.Ordered,
		reads: FrameRead[],
		lost: AbortSignal,
	): Promise<boolean> {
		for (const read of reads) {
			if (!(await this.#apply(effect, decoder, config, order, ordered, read))) return false;
			if (!order.admit(read)) continue;
			// A frame stating no duration, such as AAC's, runs the codec's frame length, as queuedRanges
			// counts it.
			const duration = packetDuration(config.codec, read.frame) ?? frameDuration(config);
			if (!(await this.#decode(effect, decoder, read.frame, duration, lost))) return false;
		}
		return true;
	}

	// Apply an ordered read, restarting the codec when it ends an epoch, and report whether to keep
	// going. The decoder first hands over what it holds, mapped on the epoch it was decoded in: a reset
	// would drop it, and a starved decoder skipping groups can hold everything since the last skip.
	async #apply(
		effect: Effect,
		decoder: AudioDecoder,
		config: AudioDecoderConfig,
		order: Order<FrameRead>,
		ordered: Moq.Track.Ordered,
		read: Container.Read,
	): Promise<boolean> {
		if (this.#terminal.ends(read) && decoder.state === "configured") {
			await decoder.flush();
			if (effect.abort.aborted) return false;
		}
		if (this.#onRead(read, ordered)) this.#reprime(decoder, config, order);
		return true;
	}

	// A reset discards queued codec output, so release its accounting without clearing retained PCM.
	#reprime(decoder: AudioDecoder, config: AudioDecoderConfig, order: Order<FrameRead>): void {
		decoder.reset();
		this.#ring.peek()?.dropped();
		decoder.configure(config);
		order.reset();
	}

	// Decode one frame once backpressure admits it, behind any pre-roll a gap left, reporting whether
	// to keep going: not once the track ended unfinished, after which nothing more of it plays.
	async #decode(
		effect: Effect,
		decoder: AudioDecoder,
		frame: Container.ReceivedFrame,
		duration: Duration | undefined,
		lost: AbortSignal,
	): Promise<boolean> {
		const ring = await this.#ready(effect);
		if (!ring) return false;

		// Backpressure: this holds the encoded frame until the playhead nears it or, for the part of
		// the target above the decoded floor, until enough media is queued behind it. A no-op for live
		// playback whose whole target fits the floor.
		const timestamp = frame.timestamp.asMicros();
		await ring.wait(timestamp, AbortSignal.any([effect.abort, lost]));
		if (effect.abort.aborted || lost.aborted) return false;

		// A fatal decode error closes the decoder, so decoding again throws InvalidStateError out
		// of the loop. Stop instead: the error callback already reported the real failure.
		if (decoder.state === "closed") return false;
		for (const preroll of this.#terminal.preroll()) {
			decoder.decode(new EncodedAudioChunk({ type: "key", data: preroll.payload, timestamp: preroll.timestamp }));
		}
		decoder.decode(
			new EncodedAudioChunk({
				// WebCodecs audio chunks are key even inside a MoQ group.
				type: "key",
				data: frame.payload,
				timestamp: frame.timestamp.asMicros(),
			}),
		);
		this.#terminal.decoded(frame, duration);
		return true;
	}

	// A buffered subscription holds its head until it runs past the floor, which playback waits for
	// anyway, or spans the window the relay serves.
	#order(): Order<FrameRead> {
		if (!this.sync.out.buffered.peek()) return new Order(undefined);
		return new Order(() => ({
			floor: this.sync.out.delay.peek().asMicros(),
			maxDelay: this.#subscribeMaxDelay.peek().asMicros(),
		}));
	}

	// Reads `ordered` in key order, playing each gap it reports as the hole, and observes every arrival
	// on `sub`. A rename is not a cold start: the path's arrivals are what they were, so the estimate
	// continues from whatever read it before. Another path's arrivals have nothing to do with what
	// this one learned.
	#consume(
		effect: Effect,
		sub: Moq.Track.Subscriber,
		format: Container.Format,
		{ config, path, ordered }: { config: DecoderConfig; path: Moq.Path.Valid; ordered: Moq.Track.Ordered },
	): { consumer: Container.Consumer; read: Signal<Queued> } {
		const phase = this.#phase.peek();
		if (phase.kind !== "running") throw new Error("audio: a consumer opened outside a running rendition");
		const outgoing = phase.consumer;
		const continues = outgoing?.path === path;
		const consumer = new Container.Consumer(sub, {
			format,
			delay: this.#delay,
			warmup: Duration.millis(config.warmup ?? 0).min(DELAY_MAX),
			predecessor: continues ? outgoing.consumer : undefined,
			ordered,
		});
		effect.cleanup(() => consumer.close());
		this.#phase.set({ ...phase, consumer: { path, codec: config.codec, consumer } });

		// Opus states its duration only per packet, so the same codec continuing keeps the outgoing
		// one until the first packet refines it. Anything else starts from the codec's own constant.
		const frame = frameDuration(config);
		if (frame !== undefined || !continues || outgoing.codec !== config.codec) this.#frame.set(frame);

		// Combine network jitter buffer with decode buffer
		effect.run((inner) => {
			const network = inner.get(consumer.buffered);
			const decode = inner.get(this.#decodeBuffered);
			this.#out.buffered.update(() => Container.mergeBufferedRanges(network, decode));
		});

		// What has arrived but not been decoded is what covers the part of the target held encoded, so
		// the decode loop's held frame is released once enough is queued behind it. That includes the
		// frames the loop has read but not decoded yet: a buffered head waits in the reorder buffer
		// until it spans the whole target, leaving the consumer empty.
		const read = new Signal<Queued>({ newest: undefined, buffered: [] });
		effect.run((inner) => {
			const ring = inner.get(this.#ring);
			if (!ring) return;
			const pending = inner.get(read);
			const network = inner.get(consumer.buffered);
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
			if (inner.get(consumer.finished)) this.#complete.set(true);
		});
		effect.cleanup(() => this.#complete.set(false));
		effect.run((inner) => {
			const ring = inner.get(this.#ring);
			if (!ring || !inner.get(this.#complete)) return;
			ring.complete(true);
			inner.cleanup(() => ring.complete(false));
		});

		// Feed the arrival estimate into the playout target. It outlives this consumer, so the target
		// holds until the replacement takes over; see #retire.
		effect.run((inner) => this.#measured.set(inner.get(consumer.spread)));
		return { consumer, read };
	}

	// Leave the running phase, failed or stopped; a stop keeps an earlier failure. No consumer
	// replaces the outgoing one, so its estimate stops holding the buffer open.
	#retire(failure?: Failure): void {
		const phase = this.#phase.peek();
		// The instant-mode effect already flushes the ring.
		if (phase.kind === "running") {
			phase.close();
			// A reader that reached its track's end already settled what it queued, unless the rendition
			// is disabled, which keeps only audio the publisher ended explicitly.
			const disabled = offering(this.source.in.broadcast.peek()?.out.catalog.peek(), phase.key.id) === "disabled";
			if (!this.sync.out.instant.peek() && (disabled || !phase.delivery.drained.peek())) {
				this.#discardUnfinished(disabled);
			}
		}
		if (failure) this.#phase.set({ kind: "failed", failure });
		else if (phase.kind === "running") {
			this.#phase.set({ kind: "stopped", consumer: phase.consumer, paused: !this.in.enabled.peek() });
		}
		this.#measured.set(undefined);
		// Its arrivals stop holding the clock's reference.
		this.#track.reset();
	}

	// Cut the audio queued for a rendition that stopped short of a declared end, reporting whether it
	// did. Audio the publisher ended plays out, but a disabled rendition stops at once, so only an
	// explicit media end, not a clean finish, keeps its audio.
	#discardUnfinished(disabled = false): boolean {
		const declared = this.#ring.peek()?.declared;
		if (declared === "media" || (declared === "finish" && !disabled)) return false;
		this.reset();
		this.#handover = new Handover();
		return true;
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
	async #onFinish(
		effect: Effect,
		decoder: AudioDecoder,
		written: () => number | undefined,
		drained: Signal<boolean>,
	): Promise<void> {
		// A cancelled attempt's cleanup already cleared the finish, which a replacement must not inherit.
		if (effect.abort.aborted) return;
		this.#finish.set("read");
		if (decoder.state === "configured") await decoder.flush();
		if (effect.abort.aborted) return;
		const end = written();
		this.#declare(end ?? 0, "finish");
		drained.set(true);
		if (end !== undefined) await this.#track.wait(Duration.micros(end), effect.abort);
		if (!effect.abort.aborted) this.#finish.set("played");
	}

	// Declare where the publisher's audio ends on the ring, at `end` in microseconds.
	#declare(end: number, cause: EndCause, ring = this.#ring.peek()): void {
		ring?.end(end, cause);
		this.#handover.declared(end);
	}

	// Count and place decoded audio, returning where the PCM written ends, in microseconds.
	#emit(sample: AudioData, key: Key | undefined): number | undefined {
		// Whatever becomes of it, the output answers the frames it was decoded from, so the gate counts
		// only what still decodes. Reported after any insert, so the gate always counts the frame as
		// either decoding or in the ring.
		// Pre-roll output answers no frame: it only primes the decoder, and the warmup trims it. It is
		// not counted as decoded either, since the frames it came from already were.
		const preroll = this.#terminal.primes(sample);
		if (!preroll) this.#count(key, { decoded: 1 });
		const decoded = sample.timestamp + (sample.numberOfFrames / sample.sampleRate) * 1_000_000;
		let landed: number | undefined;
		try {
			landed = this.#place(sample);
		} finally {
			if (!preroll) this.#ring.peek()?.decoded(decoded, landed === undefined ? undefined : this.#terminal.delay);
		}
		return landed;
	}

	// Trim the output and write it to the ring, returning where the PCM written ends.
	// Microseconds, as the ring takes them.
	#place(sample: AudioData): number | undefined {
		const { timestamp, frameOffset, frames } = this.#terminal.span(sample);
		if (frames === 0) {
			sample.close();
			return;
		}

		const ring = this.#ring.peek();
		if (!ring) {
			// The graph is being rebuilt or closed.
			sample.close();
			return;
		}

		// sample.sampleRate is the source of truth, and it can differ from the rate we pre-built the
		// graph against (see Shape). If they disagree, rebuild the graph at the real rate and drop this
		// frame; the ring being torn down can't accept it, and the next frame lands in the new ring.
		if (sample.sampleRate !== ring.rate) {
			const shape = this.#shape.peek();
			if (shape) this.#reshape({ ...shape, sampleRate: sample.sampleRate });
			sample.close();
			return;
		}

		// Calculate end time from sample duration
		const durationMicro = (frames / sample.sampleRate) * 1_000_000;
		const start = Duration.micros(timestamp);
		const end = Duration.micros(timestamp + durationMicro);

		// Audio the ring would skip anyway only warmed the codec. Written, it would anchor the ring behind
		// the clock, which then skips and re-stalls on each refill until the backlog runs out.
		if (ring.stale(end.asMicros())) {
			sample.close();
			return;
		}

		// A new subscription has taken over the timeline: drop the previous one's write-ahead tail
		// rather than letting it play out after this frame. See #runDecoder.
		const takeover = this.#handover.takeover();
		if (takeover) {
			// A tail without a declared end stops where the replacement starts, as on a shared ring.
			// Ended where its audio stops, so a tail short of its startup floor still plays out.
			for (const [tail, { open }] of this.#tails) {
				if (!open) continue;
				tail.truncate(timestamp);
				tail.end(tail.written ?? timestamp);
			}
			this.#tailEnds.update((ends) => ends + 1);
			ring.truncate(timestamp);
			// The truncate retired the declared end, but one the replacement read before this output is
			// its own.
			if (takeover.end !== undefined) ring.end(takeover.end);
			this.#truncateDecodeBuffered(start);
		}

		// Add to decode buffer
		this.#addDecodeBuffered(start, end);

		// Firefox's Opus decoder sometimes outputs more channels than requested
		// (e.g. 6 for stereo). Clamp to the ring's channel count.
		const channels = Math.min(sample.numberOfChannels, ring.channels);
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
		ring.insert(timestamp, channelData);

		sample.close();
		return timestamp + durationMicro;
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
	 * Flush the audio buffer and re-stall, re-anchoring playback to the next frame.
	 * Use in buffered mode at an utterance boundary (see Sync.reset).
	 */
	reset(): void {
		this.#decodeBuffered.set([]);
		this.#queued.set(undefined);
		this.#ring.peek()?.reset();
		this.#closeTails();
	}

	// Apply an ordered container read before handling it, reporting whether a codec epoch ended: a
	// gap, or a later group after a declared end. The ring learns where a declared silence starts and
	// that the next utterance follows it; the timeline and the shared clock carry on through both.
	#onRead(read: Container.Read, ordered: Moq.Track.Ordered): boolean {
		// Decoded audio stops a pre-skip short of a declared end when the publisher left its codec's
		// lookahead unflushed, so the ring takes the end that early.
		if (read.kind === "end") this.#declare(read.end.asMicros() - this.#terminal.delay, "media");
		if (!this.#terminal.update(read, ordered)) return false;
		if (read.kind === "frame") {
			this.#ring.peek()?.next();
			this.#handover.declared(undefined);
		}
		return true;
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
		this.#closeTails();
	}
}

// How a catalog offers an audio rendition: selectable, disabled, or absent.
type Offer = "offered" | "disabled" | "absent";

function offering(catalog: Catalog.Root | undefined, id: string): Offer {
	const renditions = catalog?.audio?.renditions;
	if (!renditions || !Object.hasOwn(renditions, id)) return "absent";
	return renditions[id].enabled === false ? "disabled" : "offered";
}

// Run `task` for one decode attempt. A setup, read, or decode failure that is not the attempt's
// cancellation fails its source through `failure`, which latches it and tears the attempt down.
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

// Released reads are timestamp ordered and remain owned by the decode loop while it waits. Count
// their actual duration, not the distance to the next packet, which could include missing audio.
function queuedRanges(reads: FrameRead[], config: DecoderConfig): Container.BufferedRanges {
	const ranges: Container.BufferedRanges = [];
	for (const { frame } of reads) {
		const start = frame.timestamp;
		const duration = packetDuration(config.codec, frame) ?? frameDuration(config) ?? Duration.ZERO;
		const end = start.add(duration);
		const last = ranges.at(-1);
		if (last && start.le(last.end.add(ADJACENT))) last.end = last.end.max(end);
		else ranges.push({ start, end });
	}
	return ranges;
}
