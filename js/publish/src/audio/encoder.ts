import * as Browser from "@moq/browser";
import type { Stats as Report } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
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
import type { Broadcast } from "../broadcast.ts";
import { asError } from "../error.ts";
import { identity, retire, Slot } from "../publication.ts";
import type { AudioFrame, Capture, Format } from "./capture.ts";
import { Gain } from "./gain.ts";
import { Gate } from "./gate.ts";
import type { CodecMime, Kind } from "./types.ts";
import { sourceKind } from "./types.ts";

const OPUS_BITRATE_PER_CHANNEL = 32_000;
const OPUS_FRAME_DURATION = Duration.millis(20);
// The only frame durations libopus (and so WebCodecs) will encode, in ms.
const OPUS_FRAME_DURATIONS = [2.5, 5, 10, 20, 40, 60];
// Absorb roughly 640 ms of a short Opus encoder stall before cutting. The bound still prevents an
// encoder that never makes progress from retaining unbounded PCM and encoded chunks.
const ENCODE_QUEUE = 32;
const AAC_BITRATE_PER_CHANNEL = 64_000;
// Chrome on Windows encodes AAC through Media Foundation, which accepts no less than 96 kbps at
// 44.1 and 48 kHz. Below that, 96 kbps can exceed AAC-LC's limit of 6 bits per sample per channel.
const AAC_BITRATE_MONO = 96_000;
const AAC_BITRATE_MONO_MIN_RATE = 44_100;
const AAC_FRAME_SAMPLES = 1024; // AAC-LC encodes a fixed 1024 samples per frame.
// Long enough that a volume change doesn't click, short enough that a mute is silent almost at once.
const FADE = Duration.millis(50);

// The WebCodecs/MP4 codec string for AAC-LC. "aac" is our user-facing shorthand.
const AAC_CODEC = "mp4a.40.2";

import { Duration } from "@moq/clock";
import * as MediaClock from "../media-clock.ts";
import { Backlog } from "./backlog.ts";
import { Framer } from "./framer.ts";

/**
 * Selects the audio codec and its encoder settings. Either the bare codec name (all defaults) or an
 * object with the mime plus tuning knobs.
 */
export type Codec = Opus | Aac;

/** Opus, by name with every default or as a config. */
export type Opus = "opus" | OpusConfig;
/** AAC, by name with every default or as a config. */
export type Aac = "aac" | AacConfig;

/**
 * AAC encoder settings. AAC-LC has a fixed 1024-sample frame and no real-time tuning knobs, so
 * bitrate is the only thing to configure.
 */
export type AacConfig = {
	/** Selects AAC. */
	mime: "aac";

	/**
	 * The target bitrate in bits per second, defaulting to 96 kbps for mono at 44.1 kHz and above,
	 * and 64 kbps per channel otherwise.
	 */
	bitrate?: number;
};

/**
 * Opus encoder settings. bitrate and frameDuration also shape the catalog (decoders need them); the
 * rest are encode-only knobs that map directly to the matching OpusEncoderConfig fields:
 * https://developer.mozilla.org/en-US/docs/Web/API/AudioEncoder/configure#opus
 */
export type OpusConfig = {
	/** Selects Opus. */
	mime: "opus";

	/** The bitrate ceiling in bits per second, defaulting to 32 kbps per channel. */
	bitrate?: number;
	/**
	 * Build with Duration.millis(20). Opus takes exactly 2.5, 5, 10, 20,
	 * 40, or 60 ms, and defaults to 20.
	 */
	frameDuration?: Duration;
	/** Encoder complexity from 0 to 10: higher is better quality but more CPU. */
	complexity?: number;
	/** The expected packet loss the encoder optimizes for, as a percentage from 0 to 100. */
	packetlossperc?: number;
	/** Whether to add in-band forward error correction. */
	useinbandfec?: boolean;
};

/**
 * Cumulative encoder output totals, measured from the chunks the encoder produces: the counters
 * it keeps, always present, plus the bitrate it targets, absent while none is resolved.
 */
export type Stats = Required<Pick<Report.RenditionInput, "frames" | "bytes">> & {
	/** The bitrate the encoder targets, in bits per second, absent while none is resolved. */
	bitrate?: NonNullable<Report.RenditionInput["bitrate"]>;
};

/** Signals the encoder reads. */
export type EncoderInput = {
	/**
	 * Whether to serve this rendition. Defaults to true. When false it stops taking capture, ending the
	 * epoch, but stays in the catalog with `enabled: false` and its last config, and stays registered so a
	 * subscriber still gets an idle track. Audio retained before the disable stays too: a subscriber
	 * still gets it encoded, and it expires on the broadcast's `maxAge`. Opus stays configured. AAC
	 * finishes outstanding chunks and restarts, discarding the last priming interval of audio.
	 * For push-to-talk, use `muted` instead, which costs subscribers no catalog update.
	 */
	enabled: Getter<boolean>;

	/** The broadcast to register the rendition on. Undefined resolves the config but has nowhere to publish. */
	broadcast: Getter<Broadcast | undefined>;

	/**
	 * The capture supplying PCM. Shared: one capture feeds any number of renditions, so build it
	 * yourself and pass the same instance to each.
	 */
	capture: Getter<Capture | undefined>;

	/**
	 * The bandwidth allocator to draw from, or undefined (the default) for the broadcast's own. While a
	 * subscriber is attached, audio reserves its configured bitrate so video's share is honest. Opus follows the resulting grant while
	 * keeping that configured rate as its ceiling.
	 */
	bandwidth: Getter<Moq.Bandwidth.Handle | undefined>;
};

/** Encoder settings and catalog metadata. */
export interface Config {
	/** Codec selection plus its encoder settings. (default: "opus") */
	codec?: Codec;

	/** The BCP-47 language tag to advertise in the catalog, if known. */
	lang?: string;

	/** Whether viewers may select this rendition automatically. Defaults to true. */
	autoselect?: boolean;

	/** Higher values are preferred after explicit viewer track or language choices. Defaults to 0. */
	preference?: number;

	/**
	 * The time between join points: the minimum audio each group carries. The frame that reaches it
	 * closes the group, so the relay sees it finish without waiting for the next, and frames still
	 * forward as they are encoded. A longer join costs the relay fewer streams but makes loss coarser:
	 * a viewer that falls behind skips a whole group. Anything but a positive duration refuses the
	 * rendition. (default: 100 ms, {@link Container.JOIN})
	 */
	join?: Duration;
}

// Keep live codec and join notifications in the same turn as the input, so a new broadcast's first
// catalog can use the new spacing. A metadata edit alone does not restart a probe or a failed encoder.
class Settings extends Derived<[Signal<Config | undefined>], Config | undefined> {
	constructor(config: Signal<Config | undefined>) {
		super([config], (value) => value);
	}

	override subscribe(fn: (value: Config | undefined) => void): () => void {
		let lang = this.peek()?.lang;
		let autoselect = this.peek()?.autoselect;
		let preference = this.peek()?.preference;
		let previous = tuning(this.peek());
		return super.subscribe((config) => {
			const next = tuning(config);
			const changed =
				(lang === config?.lang && autoselect === config?.autoselect && preference === config?.preference) ||
				!sameTuning(previous, next);
			lang = config?.lang;
			autoselect = config?.autoselect;
			preference = config?.preference;
			previous = next;
			if (changed) fn(config);
		});
	}
}

function tuning(config: Config | undefined): Record<string, unknown> {
	// Copy the codec knobs so `Signal.mutate()` still compares to the prior settings.
	return { ...normalizeCodec(config?.codec ?? "opus"), join: config?.join };
}

function sameTuning(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
	return (
		Object.keys(a).length === Object.keys(b).length &&
		Object.entries(a).every(([key, value]) => {
			const other = b[key];
			return Duration.is(value) && Duration.is(other) ? value.eq(other) : Object.is(value, other);
		})
	);
}

/** Constructor options: the wired inputs plus the live-editable tuning knobs. */
export type EncoderProps = Inputs<EncoderInput> & {
	/** Linear gain applied before encoding. Seed a value or wire a Signal; also live-editable via `encoder.volume`. */
	volume?: number | Signal<number>;

	/** Send no audio while true, keeping the rendition enabled and its subscribers attached. Defaults to false. */
	muted?: boolean | Signal<boolean>;

	/** Encoder settings and metadata. Seed a value or wire a Signal; also live-editable via `encoder.config`. */
	config?: Config | Signal<Config | undefined>;
};

/** Signals the encoder derives. */
export type EncoderOutput = {
	/**
	 * Why nothing is encoding: a fatal encoder error, an invalid setting, a codec that failed to load or
	 * probe, or a capture that failed to start. Cleared by a new capture source or format, new encoder
	 * settings, or {@link Encoder.retry}, which can't clear an invalid setting. A capture that fails to
	 * change while its last format still delivers is not reported.
	 */
	error: Getter<Error | undefined>;
	/**
	 * The catalog config published for this rendition, `enabled: false` while disabled, or undefined
	 * while there's no capture.
	 */
	catalog: Getter<Catalog.AudioConfig | undefined>;
	/**
	 * The head of the capture graph, so callers can tap the raw capture. Volume is applied to the
	 * PCM rather than in the graph, so this is pre-gain. On Windows and desktop Linux, its context
	 * renders to no device where the browser supports `sinkId`, so nothing connected to its destination
	 * is heard there. Undefined for a source that isn't a track.
	 */
	root: Getter<AudioNode | undefined>;
	/**
	 * True while encoding capture: enabled and unmuted with a captured format and a track, which also
	 * takes a subscriber unless the broadcast's `onDemand` is `"off"`. Retained audio encoded for a
	 * subscriber while paused does not count.
	 */
	active: Getter<boolean>;
	/** Cumulative output totals (frames, bytes) measured while serving, and the target bitrate. */
	stats: Getter<Stats>;
};

// One configured encode chain. Rebuilt whenever the resolved config changes; the capture read loop
// pushes into whichever one is current, so a codec change never interrupts the source.
type Pipeline = {
	format: Format;
	push(frame: AudioFrame): void;
	drain(): void;
	preroll(format: Format): AudioFrame | undefined;
	readonly flushing: boolean;
	flush(): Promise<void> | undefined;
	// End the turn after the audio pushed so far, resolving once the codec wrote all of it, or the
	// pipeline closed.
	endTurn(): Promise<void>;
	// Encoding stopped: end the open group where the submitted audio ends, keeping the timeline.
	stop(): void;
	// End `track`, if this writes it, as {@link Slot.drain} does.
	drainTrack(track: Moq.Track.Producer, taken?: AbortSignal): Promise<void> | undefined;
	// Keep encoding onto the current track past the config that built this, until the scope closes.
	detach(): { scope: Effect; sink: Sink };
};

// A track being written. `start` is the open group's first timestamp, undefined until a frame opens
// one, and `end` where the newest chunk written ends.
type Live = {
	track: Moq.Track.Producer;
	producer: Container.Legacy.Producer;
	start?: Duration;
	end?: Duration;
	// Set once the track is about to end, or its encoder to leave it: what the codec still owes it is
	// written past `floor`, and only the end of that marks a break on it.
	closing?: { floor?: Duration };
};

// A track ending, or with `taken` left for another encoder, once the codec wrote what it owes it.
type Closing = { live: Live; taken?: AbortSignal; done: () => void };

// Where a pipeline's chunks go.
type Sink = {
	// The rendition's track and producer, kept across subscriber changes.
	live: Signal<Live | undefined>;
	// Where the next frame submitted to the AudioEncoder starts, i.e. the exclusive end of the
	// newest one, where an epoch's discontinuity marker goes. Cleared once the marker is written.
	next?: Duration;
	// The newest epoch's marker. The AudioEncoder outlives a track gap too brief to skip a frame,
	// so chunks it still held when the track went away surface after the resume; they sit below the
	// marker and are dropped.
	floor?: Duration;
};

// Feeds captured audio to a pipeline that may have been built for another format.
type Bridge = (frame: AudioFrame, format: Format) => void;

// The track a switch replaces, encoded until its subscribers move to the replacement.
type Outgoing = {
	push: Bridge;
	endTurn: Pipeline["endTurn"];
	drain: Pipeline["drainTrack"];
	// End it where its audio does.
	end(): void;
	// Stop encoding it without ending it, returning where its audio does, for a switch back while
	// the catalog still lists it.
	resume(): Duration | undefined;
};

/**
 * A single audio rendition encoder.
 *
 * Registers itself on the {@link Broadcast} under {@link name} (via `broadcast.audio(name)`), pumps PCM
 * off the source via a {@link Capture}, and retains raw PCM while enabled. A subscriber triggers encoding of that history followed by
 * live audio; leaving resumes buffering without ending the epoch. The broadcast's `onDemand: "off"`
 * keeps encoding continuously instead. Rename by constructing a new encoder; the name is not a signal.
 */
export class Encoder {
	/** The full track name of this rendition, e.g. `"audio/data"`. */
	readonly name: string;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<EncoderInput>;

	/** Linear gain applied before encoding, where 1 is unity. Each change ramps over 50 ms, so a mute is silent once it passes. */
	readonly volume: Signal<number>;
	/**
	 * Whether to send nothing, as push-to-talk does between presses. Unlike `enabled`, the rendition
	 * stays enabled in the catalog and its subscribers stay attached, so the next audio reaches them
	 * at once; each muted span is a declared end, which a player fills as intentional silence.
	 */
	readonly muted: Signal<boolean>;
	/** The live-editable settings and metadata. See {@link Config}. */
	readonly config: Signal<Config | undefined>;
	readonly #settings: Settings;

	/**
	 * The capture supplying this rendition, or undefined while none is wired.
	 *
	 * A snapshot, for reaching the shared capture format knobs (`audio.capture?.sampleRate`). Read
	 * {@link in}.capture through an effect instead when you need to react to it being swapped.
	 */
	get capture(): Capture | undefined {
		return this.in.capture.peek();
	}

	// The exact encoder settings and probed decoder description, advertised before the first frame,
	// whether the source is a voice, whose silence is not sent, and how much earlier than its input
	// each chunk is stamped (see Probed).
	#config = new Signal<
		(Resolved & { captured: Format; encoder: AudioEncoderConfig; kind?: Kind; shift: Duration }) | undefined
	>(undefined);

	// The last probe: the encoder settings it ran with, serialized, and what it measured. Kept across
	// a disable so re-enabling with the same capture format and settings republishes at once instead
	// of probing again.
	#probed?: Probed & { key: string };

	// The current slot's terminal failure, which ends its track. Internal steps read this rather than
	// `out.error`, which also reports their own failures and would rerun the step that failed.
	#fatal = new Signal<Error | undefined>(undefined);

	// The resolution runs that threw for their current inputs (e.g. invalid codec settings), oldest
	// first, so no config is coming until one reruns.
	#failures = new Signal<{ error: Error }[]>([]);

	// Bumped by {@link retry} to rerun a failed codec load or probe with the same inputs.
	#retries = new Signal(0);

	// Why the capture can't deliver. Only reported: a capture that recovers resumes the same track.
	#uncaptured = new Signal<Error | undefined>(undefined);

	readonly #out = {
		error: new Derived(
			[this.#fatal, this.#failures, this.#uncaptured],
			(fatal, failures, uncaptured) => fatal ?? failures[0]?.error ?? uncaptured,
		),
		catalog: new Signal<Catalog.AudioConfig | undefined>(undefined),
		root: new Signal<AudioNode | undefined>(undefined),
		active: new Signal<boolean>(false),
		stats: new Signal<Stats>({ frames: 0, bytes: 0 }),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<EncoderOutput> = this.#out;

	// Capture keeps reading during the codec probe. Until the pipeline can resample and frame
	// the PCM, retain it at the capture rate, scoped to this source and track.
	#pending?: {
		format: Format;
		frames: Backlog;
		preroll?: AudioFrame;
		// Where the listed track's audio already ends, when a switch back continues it.
		resume?: Duration;
		bridge?: Bridge;
		// A turn ended after the newest frame retained, so the next one starts another.
		ended: boolean;
		// Settle each flush waiting for a pipeline to take these frames.
		flushes: (() => void)[];
	};
	#pipeline: Pipeline | undefined;
	#outgoing: Outgoing | undefined;
	#encoding = false;
	// How far back retained audio is replayed (see replayBudget): the live joins' reach, and for
	// history the retention. Replayed groups land as fresh arrivals, so only this cut keeps a
	// rejoining live viewer from receiving all the retained audio before the live edge.
	#budget: Duration | undefined;

	// Where the running pipeline writes.
	#sink: Sink = { live: new Signal<Live | undefined>(undefined) };

	// The last valid join, which #runConfig validates.
	#join = Container.JOIN;
	// How far apart groups start under the resolved config, a whole number of frames, which the
	// broadcast may declare as the catalog's join interval (see groupSpacing).
	#spacing = new Signal<Duration | undefined>(undefined);

	/** @internal Whether the encoder failed, or its settings can't resolve until an input changes. */
	readonly failed: Computed<boolean>;

	/**
	 * @internal Whether the catalog config resolved, or can't until something outside the encoder
	 * changes: a failed encoder or capture, invalid codec settings, or a capture waiting on the page's
	 * first gesture. `<moq-publish>` holds its first announce until this is set.
	 */
	readonly settled: Computed<boolean>;

	// The capture inputs #runCaptureRecovery last saw, carried across a gap in the source or format.
	#seen?: { capture?: Capture; source?: unknown; format?: Format };
	#signals = new Effect();
	// What this rendition keeps for the current network broadcast's track: its bitrate maximum, last
	// config, and failure. A network broadcast keeps a rendition's track when it re-registers, so
	// returning to one continues them, while a new one starts its own.
	#slot = new Signal<Slot<Catalog.AudioConfig> | undefined>(undefined);
	// The slot while no network broadcast is serving the rendition.
	#local = new Slot<Catalog.AudioConfig>();
	// Whether the rendition was disabled or muted since a config last resolved, so it keeps advertising
	// its last config until a new one resolves. Whether that config reads as enabled follows the
	// current knobs alone, never how the gap began.
	#held = false;
	// The standing claim used by an active Opus pipeline to follow its live grant. Its ceiling stays
	// at the catalog bitrate, so a grant-driven retune never changes the rendition identity.
	#reservation = new Signal<Moq.Bandwidth.Reservation | undefined>(undefined);
	// Bumped by {@link discard} to rebuild the backlog and the codec pipeline.
	readonly #audience = new Signal(0);

	constructor(name: string, props?: EncoderProps) {
		this.name = name;
		this.in = {
			enabled: getter(props?.enabled ?? true),
			broadcast: getter(props?.broadcast),
			capture: getter(props?.capture),
			bandwidth: getter(props?.bandwidth),
		};
		this.volume = Signal.from(props?.volume ?? 1);
		this.muted = Signal.from(props?.muted ?? false);
		this.config = Signal.from(props?.config);
		this.#settings = new Settings(this.config);

		// Only the capture graph has a node to expose.
		this.#signals.run((effect) => {
			const capture = effect.get(this.in.capture);
			if (!capture) return;
			effect.proxy(this.#out.root, capture.out.root);
		});

		this.failed = this.#signals.computed(
			(effect) => effect.get(this.#fatal) !== undefined || effect.get(this.#failures).length > 0,
		);
		this.settled = this.#signals.computed((effect) => {
			if (effect.get(this.#out.catalog) !== undefined || effect.get(this.failed)) return true;
			const capture = effect.get(this.in.capture);
			return capture !== undefined && !!effect.get(capture.blocked);
		});

		this.#signals.run(this.#runCapture.bind(this));

		// Every step that resolves the config counts a throw as a failure, so a bad input settles the
		// gate instead of holding the announce forever.
		for (const run of [this.#runConfig, this.#runCatalog]) {
			this.#signals.run((effect) => {
				try {
					run.call(this, effect);
				} catch (err) {
					if (run === this.#runConfig) this.#config.set(undefined);
					this.#fail(effect, err);
					throw err;
				}
			});
		}
		this.#signals.run(this.#runFatal.bind(this));
		this.#signals.run(this.#runUncaptured.bind(this));
		this.#signals.run(this.#runSettingsRecovery.bind(this));
		this.#signals.run(this.#runCaptureRecovery.bind(this));
		this.#signals.run(this.#runRegister.bind(this));
		this.#signals.run((effect) => {
			const bitrate = effect.get(this.#config)?.encoder.bitrate;
			this.#out.stats.update((stats) => ({ ...stats, bitrate }));
		});
	}

	// Pump PCM off the capture into whatever is currently publishing, applying the volume knobs on
	// the way through. Tied to the capture's lifetime rather than the encoder's, so reconfiguring
	// never has to reacquire the stream, which for a decoded file would be fatal.
	#runCapture(effect: Effect): void {
		const capture = effect.get(this.in.capture);
		if (!capture) return;

		const fanout = effect.get(capture.out.frames);
		if (!fanout) return;

		// Our own stream off the shared capture, so another rendition reading slowly can't take
		// frames from this one.
		const reader = fanout.subscribe(effect).getReader();
		effect.cleanup(() => {
			reader.cancel().catch(() => {});
		});

		const gain = new Gain(this.volume.peek());

		effect.spawn(async () => {
			for (;;) {
				const next = await effect.race([reader.read()]);
				if (!next?.value || effect.abort.aborted) break;

				const format = capture.out.format.peek();
				if (!format) continue;

				// Every rendition shares the captured frame, so gain returns a copy rather than
				// scaling in place; muting one rendition must not silence the rest.
				gain.set(this.volume.peek(), FADE);
				const frame = gain.apply(next.value, format.sampleRate);

				if (frame.channels.length !== format.channelCount || !frame.channels[0]?.length) continue;
				const outgoing = this.#outgoing;
				try {
					outgoing?.push(frame, format);
				} catch (error) {
					console.warn("moq-publish: the outgoing audio track ended early", error);
					outgoing?.end();
				}

				const pipeline = this.#pipeline;
				try {
					if (pipeline && !pipeline.flushing && sameFormat(pipeline.format, format)) {
						pipeline.push(frame);
						continue;
					}

					const pending = this.#pending;
					if (!pending || !this.in.enabled.peek() || this.muted.peek()) continue;
					const end = frame.timestamp.add(Duration.secs(frame.channels[0].length / format.sampleRate));
					pending.frames.push(frame, end, MediaClock.now(), pending.ended);
					pending.ended = false;
					if (!pipeline || pipeline.flushing || !this.#encoding) continue;

					// During the probe serve the new capture through the old codec too.
					// Preserve the originals for the new one, including its first quantum.
					if (!pending.bridge) {
						// A switch already resolved took it, and this frame only beat the pipeline's teardown.
						pending.preroll ??= pipeline.preroll(format);
						pending.bridge = bridge(pipeline);
					}
					pending.bridge(frame, format);
				} catch (error) {
					this.#abort(error);
				}
			}
		});
	}

	// A settings notification re-arms a failure, including a setting mutated in place.
	#runSettingsRecovery(effect: Effect): void {
		effect.get(this.#settings);
		this.#rearm();
	}

	// Read only capture inputs here, never bandwidth grants or the error itself; demand is not a retry.
	// A gap in the source or format (a capture disabled or interrupted) keeps the last ones, so only a
	// different capture re-arms a failure, such as the new track a re-enabled microphone opens.
	#runCaptureRecovery(effect: Effect): void {
		const capture = effect.get(this.in.capture);
		const seen = this.#seen;
		const same = seen !== undefined && seen.capture === capture;
		const source = (capture && effect.get(capture.in.source)) ?? (same ? seen.source : undefined);
		const format = (capture && effect.get(capture.out.format)) ?? (same ? seen.format : undefined);
		this.#seen = { capture, source, format };
		if (
			same &&
			seen.source === source &&
			seen.format?.sampleRate === format?.sampleRate &&
			seen.format?.channelCount === format?.channelCount
		) {
			return;
		}
		this.#rearm();
	}

	// The current slot, read through `effect`.
	#current(effect: Effect): Slot<Catalog.AudioConfig> {
		return effect.get(this.#slot) ?? this.#local;
	}

	// The fatal error is the current slot's, so a new network broadcast starts without one.
	#runFatal(effect: Effect): void {
		effect.set(this.#fatal, effect.get(this.#current(effect).error));
	}

	// A replacement graph can fail while the one before it still captures, so a failure counts only once
	// nothing is captured and the catalog lists nothing enabled.
	#runUncaptured(effect: Effect): void {
		const capture = effect.get(this.in.capture);
		if (!capture || effect.get(capture.out.format)) return;
		const catalog = effect.get(this.#out.catalog);
		if (catalog && catalog.enabled !== false) return;
		effect.set(this.#uncaptured, effect.get(capture.failure));
	}

	/**
	 * @internal Drop the retained audio and rebuild the codec pipeline, so nothing captured for one
	 * audience reaches another, as when `<moq-publish>` swaps its connection.
	 */
	discard(): void {
		this.#audience.update((generation) => generation + 1);
	}

	// Clear a latched failure, so the broadcast serves the rendition again under a fresh track name.
	#rearm(): void {
		const failure = (this.#slot.peek() ?? this.#local).error;
		if (!failure.peek()) return;
		failure.set(undefined);
		this.#sink.floor = undefined;
	}

	// Register the rendition on the broadcast, publish its config, and encode while it hands over a
	// track. Re-registers cleanly when the broadcast swaps.
	#runRegister(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		if (!broadcast) return;

		const rendition = broadcast.audio(this.name);
		// How far apart groups start, which the broadcast declares as the catalog's join interval when
		// nothing longer, such as a video GOP, sits beside it.
		effect.proxy(rendition.join, this.#spacing);
		effect.proxy(this.#slot, rendition.slot);
		effect.cleanup(() => this.#slot.set(undefined));
		effect.watch(rendition.slot, (slot) => {
			if (!slot) return;
			slot.drain = (track, taken) =>
				this.#outgoing?.drain(track, taken) ?? this.#pipeline?.drainTrack(track, taken);
		});

		// Publish the resolved config; undefined (no capture) drops it from the catalog.
		effect.proxy(rendition.config, this.out.catalog);
		effect.proxy<Report.RenditionInput | undefined>(rendition.stats, this.out.stats);
		effect.proxy(rendition.failure, this.out.error);

		// Rebuilt by {@link discard}, so nothing captured for the previous audience drains into the next.
		effect.run((effect) => {
			effect.get(this.#audience);
			effect.cleanup(() => this.#outgoing?.end());

			// A rename keeps the same raw input. Only losing the publication discards its backlog.
			effect.run((effect) => {
				effect.get(this.#slot);
				const capture = effect.get(this.in.capture);
				if (!capture || !effect.get(capture.out.frames)) return;
				const format = effect.get(capture.out.format);
				if (!format || effect.get(this.#fatal) || effect.get(this.#failures).length > 0) return;
				const retention = effect.get(broadcast.maxAge) ?? Container.MAX_AGE;
				const flushes: (() => void)[] = [];
				this.#pending = { format, frames: new Backlog(retention, format.sampleRate), ended: false, flushes };
				effect.cleanup(() => {
					this.#pending = undefined;
					for (const done of flushes) done();
				});
			});

			// The pipeline outlives any one subscription: it is built as soon as capture runs and
			// #encode reads the live producer per frame rather than subscribing to it. Rebuilding on a
			// swap would close the AudioEncoder, which discards every chunk the codec still holds, and
			// would restart the framer mid-frame, so the output fell permanently behind its input.
			// It outlives a disable too, so the audio retained before it stays reachable.
			effect.run((effect) => {
				const resolved = effect.get(this.#config);
				if (!resolved || effect.get(this.#fatal)) {
					this.#outgoing?.end();
					this.#slot.peek()?.discard();
					return;
				}

				// Raw history needs a finite bound, so an unlimited max age keeps the media default's worth.
				const maxAge = effect.get(broadcast.maxAge) ?? Container.MAX_AGE;
				this.#encode(maxAge, effect);
			});
		});

		// Use the outgoing subscription's demand to prime a replacement. Committing
		// that same track must not restart its open group or cut its timeline.
		const target = effect.computed((inner) => {
			const slot = inner.get(rendition.slot);
			return (slot && inner.get(slot.prepared)?.track) ?? inner.get(rendition.track);
		});
		effect.run((effect) => {
			const track = effect.get(target);
			if (!track) return;

			const live: Live = {
				track,
				producer: new Container.Legacy.Producer(track, new Container.Legacy.Format("audio")),
			};
			this.#sink.live.set(live);
			effect.cleanup(() => {
				this.#cut();
				this.#sink.live.set(undefined);
			});
		});

		// A mute that releases the capture closes the pipeline that would declare its silence, along with
		// whatever audio it retained, while the rendition stays listed.
		effect.run((effect) => {
			const capture = effect.get(this.in.capture);
			if (!effect.get(this.muted) || (capture && effect.get(capture.out.format))) return;
			if (effect.get(this.#sink.live)) this.#silence(MediaClock.now());
		});

		// Whether the previous run encoded, which this run's cleanup has already cleared from #encoding.
		let encoding = false;
		effect.run((effect) => {
			const enabled = effect.get(this.in.enabled) && !effect.get(this.muted);
			const capture = effect.get(this.in.capture);
			const format = capture ? effect.get(capture.out.format) : undefined;
			const track = effect.get(rendition.track);
			// A dead encoder can't serve anyone: the broadcast closes its track, so the current subscriber
			// and every later one see it end rather than a track that stays silent.
			const fatal = effect.get(this.#fatal);

			// Claim synchronously before draining a new subscriber's retained PCM. The grant
			// itself is watched in the pipeline, so retuning never changes the claim.
			const allocator = effect.get(this.in.bandwidth) ?? effect.get(broadcast.in.bandwidth);
			if (enabled && track && allocator && !fatal && effect.get(track.demand().wanted)) {
				const ceiling = effect.get(this.#config)?.catalog.bitrate;
				if (ceiling !== undefined) {
					const reservation = allocator.reserve(track.demand(), ceiling);
					effect.set(this.#reservation, reservation);
					effect.cleanup(() => reservation.close());
				}
			}

			const onDemand = effect.get(broadcast.onDemand) !== "off";
			// Only a live subscription states how far back it reaches, which sizes the replay. Other
			// demand, such as a relay's TRACK ahead of its SUBSCRIBE or a fetch, keeps the audio
			// retained for the subscription that follows rather than replaying all of it.
			const subscription = track && effect.get(track.subscription);
			this.#budget = replayBudget(subscription);
			// Not gated on `enabled` or `muted`: a paused rendition takes no capture, but still encodes what it retained.
			const was = encoding;
			encoding = !!format && !!track && !fatal && (!onDemand || subscription !== undefined);
			this.#encoding = encoding;
			effect.set(this.#out.active, enabled && encoding, false);
			try {
				// Nothing reads on, so the open group ends where the submitted audio does: a reader of it,
				// such as a fetch, finishes while the audio is retained rather than when a subscriber returns.
				if (was && !encoding) this.#pipeline?.stop();
				if (encoding) this.#pipeline?.drain();
			} catch (error) {
				this.#abort(error);
			}
			effect.cleanup(() => {
				this.#encoding = false;
			});
		});

		// Last, so it runs first: the broadcast drains the codec, which the cleanups above close.
		effect.cleanup(() => rendition.close());
	}

	// Derive the encoder config from the captured format and the codec. Re-runs whenever either changes, so a
	// codec update (bitrate, frame duration) reconfigures without waiting for a channel-count change.
	//
	// Unlike the video encoder, a disabled rendition keeps resolving its config: its codec keeps
	// serving the audio retained before the disable. A sample source keeps its format while muted
	// rather than tearing down. Every config is probed for its priming before the catalog lists it, and
	// a config probed once is reused, so the catalog flips back without waiting on a probe.
	#runConfig(effect: Effect): void {
		const settings = effect.get(this.#settings);
		const codec = settings?.codec ?? "opus";
		const join = settings?.join ?? Container.JOIN;
		if (!Duration.is(join) || join.isZero()) {
			// The broadcast reads every registered rendition's spacing, listed or not.
			this.#spacing.set(undefined);
			throw new Error(`audio join must be a Duration greater than 0: ${join}`);
		}
		this.#join = join;

		const capture = effect.get(this.in.capture);
		const captured = capture ? effect.get(capture.out.format) : undefined;
		if (!captured) {
			this.#config.set(undefined);
			return;
		}

		effect.get(this.#retries);

		const resolved = resolve(captured, codec);
		// Set before the config is listed, so the catalog's first listing declares it.
		this.#spacing.set(groupSpacing(join, resolved));
		const source = capture ? effect.get(capture.in.source) : undefined;
		const kind = source ? sourceKind(source) : undefined;
		const encoderConfig = toEncoderConfig(resolved, kind, this.#opusOptions(codec));
		const ready = (probed: Probed) => {
			const previous = this.#config.peek();
			const next = withDescription(resolved, encoderConfig, probed.description);
			// A new identity can overlap the old track. Re-encode enough real audio for a
			// live join's warmup, including the partial frame the outgoing codec never saw.
			const pending = this.#pending;
			const slot = this.#slot.peek();
			const media = identity("audio", next.catalog);
			const running = this.#sink.next && this.out.active.peek();
			if (slot?.listed.peek() && previous && (slot.prepared.peek() || running)) slot.prepare?.(media);
			const changed = !!previous && !Json.deepEqual(identity("audio", previous.catalog), media);
			const feed = pending?.bridge;
			if (pending && previous) {
				if (!changed) pending.preroll = undefined;
				else if (!feed) pending.preroll = this.#pipeline?.preroll(captured);
				pending.bridge = undefined;
				if (changed && Json.deepEqual(slot?.listed.peek()?.identity, media))
					pending.resume = this.#outgoing?.resume();
			}
			const outgoing = changed ? this.#replaceable() : undefined;
			if (outgoing) this.#retire(outgoing, feed);
			this.#config.set({
				...next,
				captured,
				kind,
				shift: probed.shift,
			});
		};

		const key = JSON.stringify(encoderConfig);
		if (this.#probed?.key === key) {
			ready(this.#probed);
			return;
		}

		const superseded = effect.abort;
		effect.spawn(async () => {
			try {
				await Browser.Libav.polyfill(hosted.url);
				if (superseded.aborted) return;
				const probed = await probe(effect, encoderConfig, resolved);
				if (!probed) return;
				// A live codec can still owe submitted chunks. Deliver them into the outgoing group
				// before the rename, unless it outlives that, or was never listed and won't be.
				// Capture queues behind this barrier.
				const prior = this.#config.peek();
				const media = identity("audio", withDescription(resolved, encoderConfig, probed.description).catalog);
				const kept = [prior && identity("audio", prior.catalog), this.#slot.peek()?.listed.peek()?.identity];
				if (prior && !this.#replaceable() && !kept.some((other) => Json.deepEqual(other, media))) {
					const flush = this.#pipeline?.flush();
					if (flush !== undefined) await effect.race([flush]);
					if (superseded.aborted) return;
				}
				this.#probed = { key, ...probed };
				ready(probed);
			} catch (error) {
				if (superseded.aborted) return;
				this.#config.set(undefined);
				this.#fail(effect, error);
				throw error;
			}
		});
	}

	// The running pipeline and its track, when a switch would leave subscribers listening to it.
	#replaceable(): { pipeline: Pipeline; slot: Slot<Catalog.AudioConfig>; track: Moq.Track.Producer } | undefined {
		const pipeline = this.#pipeline;
		const slot = this.#slot.peek();
		const track = this.#sink.live.peek()?.track;
		if (!pipeline || !slot?.prepare || !track || !this.#sink.next || !this.out.active.peek()) return;
		return track.name === slot.listed.peek()?.name ? { pipeline, slot, track } : undefined;
	}

	// Keep encoding the replaced track until its subscribers leave. They learn of the replacement from
	// the catalog, subscribe, and prime a decoder, all while playing this track, so ending it at the
	// switch would leave only what they had buffered to cover the round trips.
	#retire(
		{ pipeline, slot, track }: { pipeline: Pipeline; slot: Slot<Catalog.AudioConfig>; track: Moq.Track.Producer },
		push: Bridge = bridge(pipeline),
	): void {
		// Only one track is ever outgoing: whoever still reads an older one is two switches behind.
		this.#outgoing?.end();
		const { scope, sink } = pipeline.detach();
		slot.outgoing = track;
		const stop = () => {
			this.#outgoing = undefined;
			slot.outgoing = undefined;
			scope.close();
		};
		const outgoing: Outgoing = {
			push: (frame, format) => {
				if (!pipeline.flushing) push(frame, format);
			},
			endTurn: pipeline.endTurn,
			drain: pipeline.drainTrack,
			end: () => {
				if (this.#outgoing !== outgoing) return;
				stop();
				this.#cut(sink);
				// The broadcast ends a track it is closing, and still serves one its replacement never
				// took over from.
				if (sink.live.peek()?.closing || slot.listed.peek()?.name === track.name) return;
				track.finish();
				track.close();
			},
			resume: () => {
				if (slot.listed.peek()?.name !== track.name) return;
				stop();
				const live = sink.live.peek();
				if (live?.end) this.#endGroup(live, live.end);
				return live?.end;
			},
		};
		this.#outgoing = outgoing;
		scope.run((effect) => {
			// Replacing the broadcast closes the track, whose slot then never lists the replacement.
			if (effect.get(track.closed) !== undefined) {
				outgoing.end();
				return;
			}
			// Nobody can move before the catalog lists the replacement.
			if (effect.get(slot.listed)?.name === track.name) return;
			if (!effect.get(track.demand().wanted)) {
				outgoing.end();
				return;
			}
			// No player buffers more than this, so a subscriber still here isn't following the catalog.
			effect.timer(() => {
				effect.spawn(async () => {
					await pipeline.flush();
					outgoing.end();
				});
			}, Container.DELAY_MAX);
		});
	}

	#fail(effect: Effect, cause: unknown): void {
		const failure = { error: asError(cause) };
		this.#failures.update((failures) => [...failures, failure]);
		effect.cleanup(() => this.#failures.update((failures) => failures.filter((other) => other !== failure)));
	}

	// An idle track can only acquire demand once listed. A disabled or muted rendition
	// keeps its last config, since either may also release the capture. It reads as enabled only while
	// muted, which keeps subscribers attached for the next word; otherwise nothing is coming until the
	// reopened capture reports its format, so a capture that never reopens leaves it disabled.
	#runCatalog(effect: Effect): void {
		const settings = effect.get(this.config);
		const metadata = {
			lang: settings?.lang,
			autoselect: settings?.autoselect === false ? false : undefined,
			preference: settings?.preference === 0 ? undefined : settings?.preference,
		};
		const enabled = effect.get(this.in.enabled) && !effect.get(this.#fatal);
		const muted = effect.get(this.muted);
		const slot = this.#current(effect);
		if (!enabled || muted) this.#held = true;
		const config = enabled ? effect.get(this.#config)?.catalog : undefined;
		if (!config) {
			const last = this.#held ? slot.last : undefined;
			const stillEnabled = enabled && muted;
			effect.set(this.#out.catalog, last && { ...last, ...metadata, ...(!stillEnabled && { enabled: false }) });
			return;
		}
		this.#held = false;

		// A running replacement can open its first group on the outgoing demand.
		// If demand goes away, publish immediately so a new subscriber can find it.
		const prepared = effect.get(slot.prepared);
		if (prepared && slot.last && effect.get(this.out.active) && !effect.get(prepared.ready)) {
			effect.set(this.#out.catalog, { ...slot.last, ...metadata });
			return;
		}

		// The catalog bitrate is the most this track has been configured for, so lowering the knob
		// retunes the encoder without lowering what the catalog advertises.
		slot.bitrate = Math.max(slot.bitrate, config.bitrate ?? 0);
		const bitrate = slot.bitrate > 0 ? Catalog.u53(slot.bitrate) : undefined;
		slot.last = { ...config, ...metadata, bitrate };
		effect.set(this.#out.catalog, slot.last);
	}

	// Omit unset encode-only knobs so the browser keeps its defaults.
	#opusOptions(settings: Codec): OpusEncoderConfigExt {
		const codec = normalizeCodec(settings);
		const opus: OpusEncoderConfigExt = {};
		if (codec.mime !== "opus") return opus;

		if (codec.complexity !== undefined) opus.complexity = codec.complexity;
		if (codec.packetlossperc !== undefined) opus.packetlossperc = codec.packetlossperc;
		if (codec.useinbandfec !== undefined) opus.useinbandfec = codec.useinbandfec;

		return opus;
	}

	// End the epoch, whose submitted media ends at `end`, with a discontinuity marker (see
	// Container.Legacy.Producer.discontinuity), so a subscriber that stays across the break, or joins
	// during it, doesn't read the audio before it as live. The marker and the group before it end where
	// the newest chunk written does, since a codec cut short still holds the rest of what was
	// submitted. A marker at or below the newest one is already covered by it.
	#cut(sink = this.#sink, end = sink.next): void {
		if (end === undefined) return;
		if (sink.next?.le(end)) sink.next = undefined;
		if (sink.floor !== undefined && end.le(sink.floor)) return;
		// The epoch ends here even when no track is left to mark, so whatever the codec still owes for
		// it stays off the next track.
		sink.floor = end;
		const live = sink.live.peek();
		if (!live?.end || live.closing || live.track.closed.peek() !== undefined) return;
		live.producer.discontinuity(live.end);
		live.start = undefined;
	}

	// Declare that the live track starts in silence at `since`, before which nothing will be sent. It has
	// no audio for {@link #cut} to end, and without a marker its subscribers wait for a first frame as if
	// it were late.
	#silence(since: Duration): void {
		const sink = this.#sink;
		const live = sink.live.peek();
		if (!live || live.end || live.closing || live.track.closed.peek() !== undefined) return;
		// The marker sits a microsecond before the end it declares, so that end can't be zero.
		const end = since.max(sink.floor ?? Duration.ZERO).max(Duration.micros(1));
		sink.floor = end;
		live.producer.discontinuity(end);
		live.end = end;
	}

	// End the open group at `end` without a marker (see Container.Legacy.Producer.cut): the epoch
	// continues, so the audio that follows opens the next group as its continuation.
	#endGroup(live: Live | undefined, end: Duration): void {
		if (!live || live.track.closed.peek() !== undefined) return;
		live.producer.cut(end);
		live.start = undefined;
	}

	// Encode captured audio frames into whichever track producer is live. The broadcast owns the
	// track's lifetime, so this never closes it; a fatal encoder error closes only the live track.
	#encode(retention: Duration, effect: Effect): void {
		// The parent owns the config subscription before the async codec scope is opened.
		const resolved = this.#config.peek();
		if (!resolved) return;
		const format = resolved.captured;
		const duration = frameDuration(resolved);
		const shift = resolved.shift.asMicros();
		effect.spawn(async () => {
			// A running switch primes a reserved name. An idle one publishes first
			// to attract demand. Neither may drain new PCM into the outgoing track.
			const media = identity("audio", resolved.catalog);
			for (;;) {
				const slot = this.#slot.peek();
				const listed = slot?.listed.peek();
				if (!slot || !listed) break;
				const prepared = slot.prepared.peek();
				const name = prepared ? prepared.track.name : listed.name;
				if (Json.deepEqual((prepared ?? listed).identity, media) && name === this.#sink.live.peek()?.track.name)
					break;
				await effect.race([Signal.race(this.#slot, slot.listed, slot.prepared, this.#sink.live)]);
				if (effect.abort.aborted) return;
			}

			// Its own scope, which a switch detaches to keep encoding the outgoing track.
			const scope = new Effect();
			let sink = this.#sink;
			const attached = () => sink === this.#sink;
			effect.cleanup(() => {
				if (attached()) scope.close();
			});
			scope.run((effect: Effect) => {
				const aborted = effect.abort;
				const config = resolved.catalog;
				// A failure of the outgoing codec ends its track alone.
				const abort = (error: unknown) => {
					if (attached()) {
						this.#abort(error);
						return;
					}
					console.warn("moq-publish: the outgoing audio track ended early", error);
					this.#outgoing?.end();
				};

				let encoderConfig = resolved.encoder;

				// WebCodecs rejects input whose rate doesn't match the encoder config outright, so
				// anything arriving at a rate the codec can't carry (a 44.1kHz file as Opus) has to
				// be converted first. A capture graph already runs at the right rate, so this is
				// usually nothing.
				const createResampler = () =>
					format.sampleRate === config.sampleRate
						? undefined
						: new Browser.Resampler({
								from: format.sampleRate,
								to: config.sampleRate,
								channels: config.numberOfChannels,
							});
				let resampler = createResampler();
				let framer = createFramer(resolved, config.sampleRate);
				// How much input past the last real sample pushes that sample out of the codec.
				const lookahead =
					config.codec === "opus" && config.description !== undefined
						? Duration.secs(
								Catalog.Opus.preSkip(Catalog.Hex.toBytes(config.description)) /
									Catalog.Opus.DEFAULT_SAMPLE_RATE,
							)
						: resolved.shift;
				// A voice's silence is dropped here, before it costs an encode, as a mute's is.
				const gate =
					resolved.kind === "voice"
						? new Gate({ sampleRate: config.sampleRate, frame: frameDuration(resolved) })
						: undefined;

				// What the codec still owes, in submission order: each input's span, the silence that primes
				// a fresh codec (stamped only when there is room to publish it), a break whose
				// marker goes down once every chunk before it is out, the end of the open group when
				// encoding stopped, a flush waiting on everything before it, or the end of a closing track.
				// Chunks are stamped from here, never by the codec: Chrome and Firefox stamp input after a
				// gap as if it were contiguous. Every browser emits one chunk per input in order, except for
				// the padding an AAC flush can append.
				const owed: (
					| { timestamp: Duration; end: Duration; history: boolean }
					| { primer: Duration | undefined; end: Duration }
					| { cut: Duration }
					| { close: Duration }
					| { drained: () => void }
					| Closing
				)[] = [];
				// The tracks ending behind what the codec owes them, oldest first.
				const closing: Closing[] = [];
				// End a closing track's group at the last chunk it carries.
				const finish = ({ live, taken, done }: Closing) => {
					if (live.end && live.track.closed.peek() === undefined) {
						if (taken) live.producer.discontinuity(live.end);
						else this.#endGroup(live, live.end);
					}
					done();
				};
				// Allow a default group's worth of short packets and enough inputs for codec lookahead
				// (AAC can prime over four packets) plus a burst of capture. Count from admission through
				// output: encodeQueueSize misses both a pending AAC drain and callbacks waiting on the page.
				const limit = Math.max(
					config.codec === "opus" ? ENCODE_QUEUE : 8,
					Math.ceil(Container.JOIN.asMicros() / duration.asMicros()),
				);
				let outstanding = 0;
				// The prefix of outstanding live inputs already in flight at the last drop.
				let stale = 0;
				// Write every break and group end the codec has caught up with.
				const settle = () => {
					for (let next = owed[0]; next && !("timestamp" in next || "primer" in next); next = owed[0]) {
						owed.shift();
						if ("cut" in next) this.#cut(sink, next.cut);
						else if ("close" in next) this.#endGroup(sink.live.peek(), next.close);
						else if ("drained" in next) next.drained();
						else {
							closing.shift();
							finish(next);
						}
					}
				};

				let flushing: Promise<void> | undefined;
				// While AAC drains, keep later submissions out of the codec and its timestamp queue.
				type Command =
					| { data: AudioFrame; timestamp: Duration; end: Duration; history: boolean }
					| { cut: Duration }
					| { close: Duration }
					| { drained: () => void }
					| { bitrate: number }
					| Closing;
				let pending: { queue: Command[]; done: Promise<void> } | undefined;
				const encoder = new AudioEncoder({
					output: (frame) => {
						try {
							if (frame.type !== "key") {
								throw new Error("only key frames are supported");
							}
							// A flush can emit the lookahead and padding after the last owed chunk.
							if ((pending || flushing || aborted.aborted) && !owed.length) return;
							const input = owed.shift();
							if (!input || !("timestamp" in input || "primer" in input)) {
								abort(new Error("the audio encoder emitted a chunk for no input"));
								return;
							}
							const timestamp = "primer" in input ? input.primer : input.timestamp;
							if (timestamp === undefined) return settle();
							if ("history" in input && !input.history) {
								outstanding--;
								if (stale) stale--;
							}

							this.#out.stats.update((stats) => ({
								...stats,
								frames: stats.frames + 1,
								bytes: stats.bytes + frame.byteLength,
							}));

							// Everything submitted before a closing track's end was for that track.
							const live = closing[0]?.live ?? sink.live.peek();
							const floor = live?.closing ? live.closing.floor : sink.floor;
							if (
								live &&
								live.track.closed.peek() === undefined &&
								(floor === undefined || timestamp.ge(floor))
							) {
								// Every audio frame decodes on its own, so any of them can open a group: the
								// first after a cut, or one a gap put past the join. The frame that brings the
								// group to the join closes it, so the relay sees it finish without waiting for
								// the next. Frames forward as they are written rather than waiting for the group
								// to fill. A dropped group leaves a gap for the codec's PLC.
								const open = live.start;
								const start =
									open !== undefined && timestamp.saturatingSub(open).lt(this.#join)
										? open
										: timestamp;
								const keyframe = start !== open;
								try {
									live.producer.encode(frame, timestamp, keyframe);
									const prepared = this.#slot.peek()?.prepared.peek();
									if (prepared?.track === live.track) prepared.ready.set(true);
									const end = timestamp.add(duration);
									// Where the next frame is stamped, which `end` can overshoot by a fraction.
									live.end = input.end;
									if (end.saturatingSub(start).ge(this.#join)) {
										// A turn's padding runs past its end, where the next turn may already start.
										live.producer.cut(input.end);
										live.start = undefined;
									} else {
										live.start = start;
									}
								} catch (error) {
									if (!aborted.aborted) abort(error);
								}
							}
							settle();
						} catch (error) {
							if (!aborted.aborted) abort(error);
							settle();
						}
					},
					error: (err) => {
						if (!aborted.aborted) abort(err);
					},
				});
				// Close the codec, and with it every track still waiting on it: whole, or reset for the
				// chunks it is missing.
				const conclude = (whole: boolean) => {
					// A fatal error already closed the codec, and closing it twice throws.
					if (encoder.state !== "closed") encoder.close();
					for (const ending of closing.splice(0)) {
						if (!whole) retire(ending.live.track);
						finish(ending);
					}
				};
				effect.cleanup(() => {
					void (async () => {
						// Closing the codec drops what it owes, so a closing track gets that first. The
						// broadcast closes the track instead once it has waited long enough.
						const last = closing.at(-1);
						if (last && encoder.state === "configured")
							await race([encoder.flush().catch(() => {}), last.live.track.closed]);
						conclude(!owed.length);
					})();
				});

				console.debug("encoding audio", encoderConfig);
				try {
					encoder.configure(encoderConfig);
				} catch (error) {
					abort(error);
					return;
				}

				this.#out.stats.update((stats) => ({ ...stats, bitrate: encoderConfig.bitrate }));

				// The silence ahead of every AAC start, which the epoch's onset includes.
				const lead =
					config.codec === AAC_CODEC ? Duration.micros(Math.round(duration.asMicros())) : Duration.ZERO;
				// Whether the codec has taken no input since it started.
				let fresh = true;
				// Where the last input the codec took ends, kept across restarts.
				let encoded: Duration | undefined;

				// Where the next frame starts if it continues the last one submitted, unset after a break.
				let contiguous: Duration | undefined;
				// Where the last epoch ended, and how far this one's frames are stamped after their
				// capture. A turn's padding can run past the start of the next one, whose onset would fall
				// below the marker, so that whole epoch moves after it instead, and an AAC one far enough for
				// its primer. Each turn can add its own padding and primer to the move, and any pause in
				// capture takes it back.
				let ended: Duration | undefined;
				let offset = Duration.ZERO;

				// Disabled or muted: capture is dropped, while the retained audio stays reachable.
				let paused = false;
				// Since when a mute or a silent talker has held the audio back, while it does.
				const quiet = new Signal<Duration | undefined>(undefined);
				const idle = this.in.capture.peek()?.idle;
				const declare = () => {
					const since = quiet.peek() ?? idle?.peek();
					// Audio from before the silence can still go out, and is what ends if it does.
					if (!since || !attached() || owed.length || pending || !backlog.empty) return;
					this.#silence(stamp(since));
				};
				effect.run((inner) => {
					inner.get(quiet);
					if (idle) inner.get(idle);
					inner.get(sink.live);
					declare();
				});
				// A pause left retained audio, so the timeline breaks after it rather than at once.
				let breakPending = false;
				// End the epoch where the encoded audio stops, or once the audio retained before it is.
				const pause = () => {
					if (backlog.empty) cut();
					else breakPending = true;
				};

				const backlog = new Backlog(retention, config.sampleRate);
				const overlap = Duration.millis(Catalog.Opus.WARMUP).add(resolved.shift).add(duration).min(retention);
				let recent = new Backlog(overlap, config.sampleRate);
				const deadline = new Signal<Duration | undefined>(undefined);
				const clock = MediaClock.now;
				effect.run((timer) => {
					const at = timer.get(deadline);
					if (at === undefined) return;
					timer.timer(() => {
						backlog.expire(clock());
						declare();
						deadline.set(backlog.deadline);
					}, at.saturatingSub(clock()));
				});

				// AAC keeps samples even after emitting a chunk for every input. Drain any owed
				// chunks before the marker, then discard that lookahead by restarting the codec.
				// A rate change also restarts Opus. Preserve whole input frames covering its
				// lookahead, even when the track retains no history or packets are only 2.5 ms.
				const depth = config.codec === "opus" ? Math.ceil(lookahead.asMicros() / duration.asMicros()) : 0;
				const tail: AudioFrame[] = [];
				const applied = new Signal<Duration | undefined>(undefined);
				const restart = () => {
					encoder.reset();
					encoder.configure(encoderConfig);
					fresh = true;
					if (attached()) {
						this.#out.stats.update((stats) => ({ ...stats, bitrate: encoderConfig.bitrate }));
						applied.set(clock(), true);
					}
				};
				// Return true when the next command must wait for a flush.
				const process = (command: Command): boolean => {
					if ("bitrate" in command) {
						encoderConfig = { ...encoderConfig, bitrate: command.bitrate };
						if (owed.length) return true;
						restart();
						return false;
					}
					if ("data" in command) {
						encode(command);
						return false;
					}
					if ("cut" in command || "live" in command) tail.length = 0;
					owed.push(command);
					settle();
					// No later input is coming to push out what the codec holds for a closing track or a flush.
					if ("live" in command || "drained" in command) return owed.length > 0;
					if ("cut" in command && config.codec === AAC_CODEC) {
						if (owed.length) return true;
						restart();
					}
					return false;
				};
				const send = (command: Command) => {
					if ("close" in command) {
						const last = (pending?.queue ?? owed).at(-1);
						if (last && "close" in last) return;
					}
					if (pending) {
						pending.queue.push(command);
						return;
					}
					if (!process(command)) return;

					const queue: Command[] = [];
					const done = Promise.withResolvers<void>();
					pending = { queue, done: done.promise };
					effect.spawn(async () => {
						try {
							let flush = true;
							for (;;) {
								if (flush) {
									await encoder.flush();
									if (aborted.aborted) return;
									if (owed.length) throw new Error("the audio encoder's flush left missing chunks");
									restart();
								}
								const next = queue.shift();
								if (!next) break;
								flush = process(next);
							}
						} catch (error) {
							if (!aborted.aborted) abort(error);
						} finally {
							pending = undefined;
							done.resolve();
						}
					});
				};
				const cut = () => {
					if (contiguous === undefined) return;
					recent = new Backlog(overlap, config.sampleRate);
					send({ cut: contiguous });
					ended = contiguous;
					contiguous = undefined;
				};

				// Encode one frame ending at `end`, breaking the timeline first if it does not continue the
				// last one. Timestamps round to whole microseconds, so a chunk's timestamp and the marker
				// placed at the next frame's start agree exactly. `end` is the framer's start for the next
				// frame, since adding a fractional frame duration to a rounded start can land a microsecond off.
				// Both move earlier by the priming the catalog can't signal: the chunk for an input carries
				// that much audio from before it, so the markers follow where the emitted audio ends.
				const stamp = (at: Duration) => Duration.micros(Math.max(0, Math.round(at.asMicros() - shift)));
				const submit = (data: AudioFrame, end: Duration, history: boolean) => {
					if (!history) {
						if (outstanding >= limit) {
							if (!stale) {
								console.warn("moq-publish: audio encoder overloaded, dropping captured frames", {
									limit,
								});
							}
							stale = outstanding;
							cut();
							return;
						}
						outstanding++;
					}
					const captured = stamp(data.timestamp);
					if (contiguous !== undefined && !captured.add(offset).eq(contiguous)) cut();
					if (contiguous === undefined) {
						const overlap = ended?.add(lead).saturatingSub(captured) ?? Duration.ZERO;
						// Any further back is a capture that rewound. Its timestamps may be off by a millisecond.
						const most = offset.add(lookahead).add(lead).add(Duration.millis(1));
						offset = overlap.le(most) ? overlap : Duration.ZERO;
					}

					const timestamp = captured.add(offset);
					const next = stamp(end).add(offset);
					send({ data, timestamp, end: next, history });
					recent.push(data, end, end);
					contiguous = next;
					sink.next = contiguous;
				};

				const feed = (channels: Float32Array[], timestamp: number) => {
					const joinedLength = channels.reduce((total, channel) => total + channel.length, 0);
					const joined = new Float32Array(joinedLength);

					channels.reduce((offset: number, channel: Float32Array): number => {
						joined.set(channel, offset);
						return offset + channel.length;
					}, 0);

					const frame = new AudioData({
						format: "f32-planar",
						sampleRate: config.sampleRate,
						numberOfFrames: channels[0].length,
						numberOfChannels: channels.length,
						timestamp,
						data: joined,
						transfer: [joined.buffer],
					});

					try {
						encoder.encode(frame);
					} finally {
						frame.close();
					}
				};

				// A decoder can play its first AAC chunk as silence (Safari, and Chrome on Windows), so publish
				// a chunk of silence ahead of every start. It stays unpublished without a frame of room: before
				// zero, or where a new track continues a closed one, whose end it would play over.
				const prime = (start: Duration) => {
					const at = start.asMicros() - lead.asMicros();
					const room = at >= (encoded?.asMicros() ?? 0);
					owed.push({ primer: room ? Duration.micros(at) : undefined, end: start });
					const silence = () => new Float32Array(AAC_FRAME_SAMPLES);
					feed(Array.from({ length: config.numberOfChannels }, silence), at);
				};

				const encode = ({ data, timestamp, end, history }: Extract<Command, { data: AudioFrame }>) => {
					if (fresh && config.codec === AAC_CODEC) prime(timestamp);
					// After a bitrate change the new codec owes the same delayed samples as
					// the old one. Re-feed them and discard only those duplicate chunks.
					if (fresh) {
						for (const frame of tail) {
							owed.push({ primer: undefined, end: timestamp });
							feed(frame.channels, frame.timestamp.asMicros());
						}
					}
					if (depth) {
						tail.push(data);
						if (tail.length > depth) tail.shift();
					}
					fresh = false;
					encoded = end;
					owed.push({ timestamp, end, history });
					feed(data.channels, timestamp.asMicros());
				};

				// Match moq_mux::rate: drops clear a 5% deadband, raises earn 25% per
				// second since the last change. Only wake for a reachable raise, including
				// the last step to the ceiling when it falls inside the deadband.
				const ceiling = config.bitrate;
				const speech = resolved.kind === "voice" || (!resolved.kind && config.numberOfChannels === 1);
				const retune = (scope?: Effect) => {
					// A pending flush applies its new config before replay and wakes this
					// effect again. Never queue estimator updates behind a stalled codec.
					if (config.codec !== "opus" || ceiling === undefined || !attached() || pending || flushing) return;
					const reservation = this.#reservation.peek();
					const grant = reservation?.peek();
					if (grant === undefined) return;
					const target = encoderConfig.bitrate ?? ceiling;
					const desired = Math.min(ceiling, Math.max(speech ? 16_000 : 32_000, grant));
					const band = Math.max(1, Math.floor(target / 20));
					if (desired === target || (desired !== ceiling && Math.abs(desired - target) < band)) return;
					let bitrate = desired;
					const last = applied.peek();
					if (desired > target && last) {
						const elapsed = clock().saturatingSub(last).asMicros();
						const ramp = Duration.secs(4).asMicros();
						const step = Math.min(band, desired - target);
						const wait = Math.ceil((step * ramp) / target) - elapsed;
						if (wait > 0) {
							scope?.timer(() => retune(scope), Duration.micros(wait));
							return;
						}
						bitrate = Math.min(desired, target + Math.floor((target * elapsed) / ramp));
					}
					try {
						send({ bitrate });
					} catch (error) {
						abort(error);
					}
				};
				if (config.codec === "opus") {
					retune();
					effect.run((scope) => {
						const reservation = scope.get(this.#reservation);
						if (!reservation || !attached()) return;
						scope.get(reservation.rate);
						scope.get(applied);
						retune(scope);
					});
				}

				// Encode a captured frame now, or retain it until a subscriber wants it.
				const take = (data: AudioFrame, end: Duration, tail: boolean) => {
					const pending = breakPending;
					breakPending = false;
					if ((this.#encoding || !attached()) && backlog.empty) {
						if (pending) cut();
						// Only startup replay pushes before the pipeline is published. A turn's few last frames
						// don't count as a live encoder falling behind either, so a busy one never drops them.
						submit(data, end, tail || (attached() && this.#pipeline === undefined));
						return;
					}
					// It waits for a subscriber. Started here rather than from the backlog, which may not
					// keep the frame: a zero max age retains nothing.
					backlog.push(data, end, clock(), pending);
				};

				// A silent replacement may produce no group until the next word. Let listeners
				// subscribe before then, once the whole replay has passed through the gate.
				const publishSilence = () => {
					if (!gate?.silent || owed.length || pending || !backlog.empty) return;
					const prepared = this.#slot.peek()?.prepared.peek();
					if (prepared && prepared.track === sink.live.peek()?.track) prepared.ready.set(true);
				};

				// Pass complete codec frames on to the encoder, the last of them ending at `last`.
				const pass = (frames: AudioFrame[], last: Duration, tail = false) => {
					for (const [i, data] of frames.entries()) {
						if (!sink.live.peek()) continue;
						const end = frames[i + 1]?.timestamp ?? last;
						if (!gate) {
							take(data, end, tail);
							continue;
						}
						const open = gate.open;
						const passed = gate.push(data, end);
						for (const entry of passed) take(entry.frame, entry.end, tail);
						// The talker fell silent: declare the end now, not when speech resumes, after the
						// last frame sent, which may be this one.
						if (open && !gate.open) pause();
					}
				};

				// Pad what the resampler and framer hold into whole frames, with the silence that pushes the
				// last real sample out of the codec, and break the timeline where the real audio ends.
				const finishTail = () => {
					const written = framer.end;
					// Paused, or nothing captured since the last turn.
					if (written === undefined) return;
					const end = written.add(Duration.secs((resampler?.pending ?? 0) / config.sampleRate));
					const covered = end.add(lookahead);
					const samples = Math.round(duration.asSecs() * format.sampleRate);
					const silence = Array.from({ length: config.numberOfChannels }, () => new Float32Array(samples));
					const tail: AudioFrame[] = [];
					// Timestamps round to a microsecond, which is no audio.
					for (let at = end; framer.next.add(Duration.micros(1)).lt(covered); at = at.add(duration)) {
						const input = { timestamp: at, channels: silence };
						const pcm = resampler ? resampler.push(input) : input;
						if (pcm) tail.push(...framer.push(pcm));
					}
					resampler = createResampler();
					framer = createFramer(resolved, config.sampleRate);
					// The marker goes a microsecond after the last chunk, and the next turn after that.
					const last = tail.at(-1)?.timestamp.add(Duration.micros(2)) ?? end;
					pass(tail, end.add(resolved.shift).max(last), true);
					gate?.reset();
					pause();
					deadline.set(backlog.deadline);
				};

				const pipeline: Pipeline = {
					format,
					get flushing() {
						return flushing !== undefined;
					},
					flush: () => {
						if (!pending && !owed.length) return;
						// A pipeline rebuild closes its codec and cancels this barrier,
						// even when the format probe itself is still current.
						// An AAC cut may still be feeding queued inputs into a restarted codec.
						const drain = async () => {
							while (pending && !aborted.aborted) await pending.done;
							if (!aborted.aborted && owed.length) await encoder.flush();
						};
						flushing = effect.race([drain()]).finally(() => {
							flushing = undefined;
						});
						return flushing;
					},
					endTurn: async () => {
						// The codec may take no input until its own flush settles.
						while (flushing !== undefined) await flushing;
						if (aborted.aborted) return;
						try {
							finishTail();
							// Retained for a subscriber, the turn's end waits with it. Draining the codec would
							// restart it partway through the turn.
							if (!backlog.empty || (!owed.length && !pending)) return;
							const { promise, resolve: drained } = Promise.withResolvers<void>();
							send({ drained });
							await effect.race([promise]);
						} catch (error) {
							abort(error);
						}
					},
					preroll: (next) => {
						if (paused || contiguous === undefined || !this.#encoding) return;
						// Bound by media duration, independent of how long the probe took. Never
						// carry a previous epoch, or audio past the broadcast's retention.
						const frames: AudioFrame[] = [];
						for (let frame = recent.shift(); frame; frame = recent.shift()) frames.push(frame);
						const partial = framer.partial;
						if (partial) frames.push(partial);
						if (!frames.length || frames[0].timestamp.add(retention).lt(clock())) return;
						return splice(frames, config.sampleRate, next);
					},
					drain: () => {
						retune();
						backlog.expire(clock(), this.#budget);
						// Expired history is a real gap, unlike a loss of demand: end the epoch where the
						// encoded audio stops, so its last frame isn't stretched across the gap.
						if (backlog.takeEvicted()) cut();
						// All in one turn. This burst does not cause the silences heard at a rendition switch: they
						// are as frequent when it is paced across turns or dropped entirely (measured in #14526).
						for (;;) {
							const entry = backlog.peek();
							if (!entry) break;
							// A pause broke the timeline here.
							if (backlog.takeCut()) cut();
							backlog.shift();
							submit(entry.frame, entry.end, true);
						}
						deadline.set(backlog.deadline);
						// The audio retained before a pause is all encoded, so the break follows it, even
						// when resumed since.
						if (breakPending && backlog.empty) {
							breakPending = false;
							cut();
						}
						// A subscriber too far behind to hear what was retained is left with the silence.
						declare();
					},
					// Unlike a break, the next frame still continues this one, so `contiguous` stays. A
					// stop with no input since the last one owes nothing new, so subscription churn can't
					// grow the queue behind a chunk the codec holds.
					stop: () => {
						if (contiguous === undefined) return;
						send({ close: contiguous });
					},
					drainTrack: (track, taken) => {
						const live = sink.live.peek();
						if (live?.track !== track) return;
						live.closing ??= { floor: sink.floor };
						const { promise, resolve: done } = Promise.withResolvers<void>();
						const ending = { live, taken, done };
						closing.push(ending);
						send(ending);
						if (!closing.includes(ending)) return;
						// The encoder is leaving, so nothing else needs the codec either.
						taken?.addEventListener("abort", () => {
							if (closing.includes(ending)) conclude(true);
						});
						return promise;
					},
					detach: () => {
						sink = { ...sink, live: new Signal(sink.live.peek()) };
						this.#sink.next = undefined;
						this.#pipeline = undefined;
						return { scope, sink };
					},
					push: (captured: AudioFrame) => {
						if (paused) return;
						const input = resampler ? resampler.push(captured) : captured;
						if (!input) return;
						const frames = framer.push(input);
						pass(frames, framer.next);
						if (this.#pipeline && attached()) publishSilence();
						// The silence began at its first frame, so later ones change nothing.
						quiet.set(gate?.silent ? (quiet.peek() ?? gate.held) : undefined);
						deadline.set(backlog.deadline);
					},
				};

				// Replay before the next read, even if capture has already ended. The normal push path
				// still gates speech and retains codec-sized frames when there's no demand.
				const retained = this.#pending;
				if (retained && sameFormat(retained.format, format)) {
					retained.frames.expire(clock(), this.#budget);
					try {
						const preroll = retained.preroll;
						retained.preroll = undefined;
						// A track continued by a switch back takes only what it hasn't carried.
						const floor = retained.resume ?? preroll?.timestamp;
						retained.resume = undefined;
						if (floor) sink.floor = floor;
						if (preroll) pipeline.push(preroll);
						let turn: Promise<void> | undefined;
						while (!retained.frames.empty) {
							if (retained.frames.takeCut()) turn = pipeline.endTurn();
							const frame = retained.frames.shift();
							if (frame) pipeline.push(frame);
						}
						if (retained.ended) {
							retained.ended = false;
							turn = pipeline.endTurn();
						}
						for (const done of retained.flushes.splice(0)) void Promise.resolve(turn).then(done);
						publishSilence();
					} catch (error) {
						abort(error);
						return;
					}
				}

				// A disable or mute stops capture but keeps retained audio reachable.
				effect.run((toggle) => {
					if (toggle.get(this.in.enabled) && !toggle.get(this.muted)) {
						paused = false;
						quiet.set(undefined);
						return;
					}
					paused = true;
					quiet.set(clock());
					// The capture resumes on a later timeline, so drop the partial frame and filter state.
					resampler = createResampler();
					framer = createFramer(resolved, config.sampleRate);
					// The gate would miss a resume that leaves no gap in the timeline.
					gate?.reset();
					pause();
				});

				// Publish it last: the read loop starts pushing the moment this is visible.
				this.#pipeline = pipeline;
				effect.cleanup(() => {
					if (this.#pipeline !== pipeline) return;
					this.#pipeline = undefined;
					// Whatever stopped it (a format or codec change, a lost broadcast, a fatal
					// error), the timeline breaks here.
					this.#cut();
				});
			});
		});
	}

	#abort(error: unknown): void {
		const failure = (this.#slot.peek() ?? this.#local).error;
		if (failure.peek()) return;
		failure.set(asError(error));
		this.#sink.live.peek()?.track.close();
	}

	/**
	 * Retry after a failure with the same capture and settings, rebuilding a capture graph that failed to
	 * start, which every rendition sharing the capture then uses. Does nothing unless `out.error` is set.
	 */
	retry(): void {
		// These can fail together, and one call clears them all.
		if (this.#fatal.peek()) this.#rearm();
		if (this.#failures.peek().length > 0) this.#retries.update((n) => n + 1);
		if (this.#uncaptured.peek()) this.in.capture.peek()?.retry();
	}

	/**
	 * End a voice turn: encode everything captured so far, padding the last partial frame, and resolve
	 * once its group is written and closed, so a caller never pads silence to push out the last word.
	 * The track stays open, and later audio starts the next turn, including any captured meanwhile.
	 *
	 * Await it before muting, disabling, or closing, which drop what is still waiting to be encoded.
	 * Without a subscriber, the turn is retained as any other audio: it replays only to one arriving
	 * within the broadcast's `maxAge` that reaches back that far. It also resolves, with nothing left to
	 * wait for, while unattached, muted, or disabled, and when the encoder fails or closes: see
	 * {@link out}.error.
	 */
	async flush(): Promise<void> {
		await this.in.capture.peek()?.placed();
		const pending = this.#pending;
		let replayed: Promise<void> | undefined;
		if (pending && !pending.frames.empty) {
			pending.ended = true;
			// Still probing: the pipeline to come replays these. One already running serves them itself.
			if (!this.#pipeline) replayed = new Promise((resolve) => pending.flushes.push(resolve));
		}
		await Promise.all([this.#outgoing?.endTurn(), this.#pipeline?.endTurn(), replayed]);
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}

/**
 * The encode settings a {@link Codec} resolves to against a captured PCM format.
 *
 * The catalog is a decoder hint carrying whole milliseconds, so it can only round a frame duration.
 * {@link frameDuration} keeps the exact value the encoder is configured with, which is what lets
 * Opus run at 2.5 ms.
 */
type Resolved = {
	/** The rendition config published in the catalog. */
	catalog: Catalog.AudioConfig;

	/** The exact encoded frame duration, or undefined for a codec whose frame is a fixed sample count. */
	frameDuration?: Duration;
};

function defaultAacBitrate(sampleRate: number, channelCount: number): number {
	if (channelCount === 1 && sampleRate >= AAC_BITRATE_MONO_MIN_RATE) return AAC_BITRATE_MONO;
	return channelCount * AAC_BITRATE_PER_CHANNEL;
}

/**
 * Resolve a {@link Codec} against the captured PCM format, giving what the encoder will run with
 * and the catalog rendition published alongside it.
 * @internal
 */
export function resolve(captured: Format, selected: Codec): Resolved {
	const codec = normalizeCodec(selected);

	// The catalog has to describe what the encoder emits, not what we feed it. A capture graph
	// already runs at a rate the codec supports, since Capture picks the AudioContext rate.
	// Decoded samples arrive at whatever rate the file was authored at, which Opus may not be
	// able to carry, so snap to one it can and let #encode resample into it.
	const rate = pickSampleRate(codec.mime, captured.sampleRate) ?? captured.sampleRate;

	const sampleRate = Catalog.u53(rate);
	const numberOfChannels = Catalog.u53(captured.channelCount);

	if (codec.mime === "aac") {
		return {
			catalog: {
				codec: AAC_CODEC,
				sampleRate,
				numberOfChannels,
				bitrate: Catalog.u53(codec.bitrate ?? defaultAacBitrate(rate, captured.channelCount)),
				container: { kind: "legacy" } as const,
				// Frames are raw (no ADTS header), so the decoder needs the AudioSpecificConfig to init.
				description: Catalog.Hex.fromBytes(Catalog.Aac.audioSpecificConfig(rate, captured.channelCount)),
			},
		};
	}

	const frameDuration = codec.frameDuration ?? OPUS_FRAME_DURATION;
	// Check here rather than letting AudioEncoder.configure throw: by then the rendition has been
	// advertised and requested, so the failure surfaces to a subscriber instead of the caller.
	if (!OPUS_FRAME_DURATIONS.includes(frameDuration.asMillis())) {
		throw new Error(`opus frame duration must be ${OPUS_FRAME_DURATIONS.join("/")} ms: ${frameDuration}`);
	}

	return {
		catalog: {
			codec: "opus",
			warmup: Catalog.u53(Catalog.Opus.WARMUP),
			sampleRate,
			numberOfChannels,
			bitrate: Catalog.u53(codec.bitrate ?? captured.channelCount * OPUS_BITRATE_PER_CHANNEL),
			container: { kind: "legacy" } as const,
		},
		frameDuration: frameDuration,
	};
}

// How far back a subscription wants retained audio replayed. A live join reaches its max age behind
// the live edge, so the largest of those bounds it. Any other range, one with an end included, is
// history, which wants the whole retention, as does a join with no max age. Without a subscription
// nothing is replayed, so none is needed.
function replayBudget(subscription: Moq.Track.Subscription | undefined): Duration | undefined {
	if (!subscription) return undefined;
	let reach: Duration | undefined;
	for (const range of subscription.ranges ?? [{}]) {
		if (typeof range.start !== "object" || range.end !== undefined) return undefined;
		const { max = Duration.ZERO } = range.start.live;
		if (max === null) return undefined;
		reach = reach === undefined ? max : reach.max(max);
	}
	return reach;
}

/**
 * How far apart audio groups start: a frame opens one once it is at least `join` past the
 * open group's start, so groups are a whole number of frames apart, and at least one.
 * @internal
 */
export function groupSpacing(join: Duration, resolved: Resolved): Duration {
	const frame = resolved.frameDuration?.asMicros() ?? (AAC_FRAME_SAMPLES * 1_000_000) / resolved.catalog.sampleRate;
	const frames = Math.max(1, Math.ceil(join.asMicros() / frame));
	return Duration.micros(frames * frame);
}

// How much audio each encoded frame carries.
function frameDuration(resolved: Resolved): Duration {
	return resolved.frameDuration ?? Duration.micros((AAC_FRAME_SAMPLES * 1_000_000) / resolved.catalog.sampleRate);
}

/** What a probe of one encoder config measured. */
type Probed = {
	/** The decoder description the catalog carries for Opus: the encoder's OpusHead, or one synthesized. */
	description?: Catalog.Hex;
	/**
	 * How much earlier than its input each chunk is stamped: the codec's priming, which an AAC
	 * AudioSpecificConfig cannot signal. Zero for Opus, whose OpusHead pre-skip declares it instead.
	 */
	shift: Duration;
};

// Where the probe's impulse sits, in samples: past the first 1024, which a decoder can play as
// silence (live audio is primed past it), and off every frame boundary.
const PROBE_IMPULSE = 1_500;
// How much input follows the impulse, in samples: enough to push it out past the largest priming any
// browser adds (3136 samples, Safari's AAC).
const PROBE_TAIL = 8_192;
// The least a decoded impulse peaks at to be told apart from codec noise.
const PROBE_PEAK = 0.1;
// The least bitrate per channel the probe encodes at. Priming depends on the encoder and its
// application, never its bitrate, but a low bitrate smears the impulse: Opus at 8 kbps puts the
// peak 3-5 samples late and near PROBE_PEAK, and Chrome's voice mode at 6 kbps 567 samples late.
const PROBE_BITRATE = 64_000;

/**
 * Measure the codec delay `config` adds by encoding an impulse and finding it in the decoded output,
 * since it differs by browser, OS, and version. The decoder trims nothing: an Opus description has
 * its pre-skip zeroed, and an AudioSpecificConfig has no field for priming. Undefined once superseded.
 */
async function probe(effect: Effect, config: AudioEncoderConfig, resolved: Resolved): Promise<Probed | undefined> {
	const aborted = effect.abort;
	const rate = config.sampleRate;
	const channels = config.numberOfChannels;
	let emitted: Uint8Array | undefined;
	let failure: Error | undefined;
	const chunks: EncodedAudioChunk[] = [];
	const encoder = new AudioEncoder({
		output: (chunk, metadata) => {
			chunks.push(chunk);
			const source = metadata?.decoderConfig?.description;
			if (!source) return;
			emitted = ArrayBuffer.isView(source)
				? new Uint8Array(source.buffer, source.byteOffset, source.byteLength).slice()
				: new Uint8Array(source).slice();
		},
		error: (error) => {
			failure ??= error;
		},
	});
	// Peak magnitude and its position on the decoded timeline, in seconds.
	let peak = { value: 0, at: 0 };
	let decodedSecs = 0;
	const decoder = new AudioDecoder({
		output: (data) => {
			try {
				const pcm = new Float32Array(data.numberOfFrames);
				data.copyTo(pcm, { planeIndex: 0, format: "f32-planar" });
				for (let i = 0; i < pcm.length; i++) {
					const value = Math.abs(pcm[i]);
					if (value > peak.value) peak = { value, at: decodedSecs + i / data.sampleRate };
				}
				decodedSecs += data.numberOfFrames / data.sampleRate;
			} finally {
				data.close();
			}
		},
		error: (error) => {
			failure ??= error;
		},
	});
	effect.cleanup(() => {
		if (encoder.state !== "closed") encoder.close();
		if (decoder.state !== "closed") decoder.close();
	});

	encoder.configure({ ...config, bitrate: Math.max(config.bitrate ?? 0, PROBE_BITRATE * channels) });
	const frame = Math.round(rate * frameDuration(resolved).asSecs());
	const total = Math.ceil((PROBE_IMPULSE + PROBE_TAIL) / frame) * frame;
	for (let start = 0; start < total; start += frame) {
		const data = new Float32Array(frame * channels);
		const offset = PROBE_IMPULSE - start;
		if (offset >= 0 && offset < frame) {
			for (let channel = 0; channel < channels; channel++) data[channel * frame + offset] = 1;
		}
		const input = new AudioData({
			format: "f32-planar",
			sampleRate: rate,
			numberOfChannels: channels,
			numberOfFrames: frame,
			timestamp: Math.round((start * 1_000_000) / rate),
			data,
		});
		try {
			encoder.encode(input);
		} finally {
			input.close();
		}
	}
	await effect.race([encoder.flush()]);
	if (aborted.aborted) return undefined;
	if (failure) throw failure;
	encoder.close();

	const opus = config.codec === "opus";
	// Opus gets the emitted OpusHead, whose channel mapping a multichannel decoder needs, with its
	// pre-skip zeroed so nothing trims the priming being measured.
	const head = opus ? emitted?.slice() : undefined;
	head?.fill(0, 10, 12);
	const description = opus
		? head
		: resolved.catalog.description !== undefined
			? Catalog.Hex.toBytes(resolved.catalog.description)
			: undefined;
	decoder.configure({
		codec: config.codec,
		sampleRate: rate,
		numberOfChannels: channels,
		...(description !== undefined ? { description } : {}),
	});
	for (const chunk of chunks) decoder.decode(chunk);
	await effect.race([decoder.flush()]);
	if (aborted.aborted) return undefined;
	if (failure) throw failure;
	decoder.close();

	if (peak.value < PROBE_PEAK) {
		throw new Error(`the ${config.codec} encoder probe decoded no impulse (peak ${peak.value})`);
	}
	const delaySecs = peak.at - PROBE_IMPULSE / rate;
	// Half a sample of slack: the peak lands on a whole sample of the decoded rate.
	if (delaySecs < -0.5 / rate) throw new Error(`the ${config.codec} encoder probe decoded the impulse early`);
	const delay = Math.max(0, delaySecs);
	console.debug("audio encoder delay", config.codec, rate, Math.round(delay * rate), "samples");

	if (!opus) return { shift: Duration.secs(delay) };

	// OpusHead reckons pre-skip at 48 kHz, whatever the input rate.
	const preSkip = Math.round(delay * Catalog.Opus.DEFAULT_SAMPLE_RATE);
	if (!emitted)
		return { description: Catalog.Hex.fromBytes(opusHead(rate, channels, preSkip)), shift: Duration.ZERO };
	const declared = Catalog.Opus.preSkip(emitted);
	if (Math.abs(declared - preSkip) <= Catalog.Opus.DEFAULT_SAMPLE_RATE / rate) {
		return { description: Catalog.Hex.fromBytes(emitted), shift: Duration.ZERO };
	}
	// Chromium declares its lookahead at the input rate rather than 48 kHz, so rescale a pre-skip the
	// impulse proves is in input samples, keeping the rest of the emitted OpusHead.
	if (Math.abs(declared - Math.round(delay * rate)) <= 1) {
		const scaled = Math.round((declared * Catalog.Opus.DEFAULT_SAMPLE_RATE) / rate);
		if (scaled > 0xffff) throw new Error(`opus pre-skip ${scaled} does not fit in an OpusHead`);
		const head = emitted.slice();
		new DataView(head.buffer).setUint16(10, scaled, true);
		return { description: Catalog.Hex.fromBytes(head), shift: Duration.ZERO };
	}
	// A wrong pre-skip plays every frame early or late, and nothing downstream can repair it.
	throw new Error(`the opus encoder declares a pre-skip of ${declared} but delays by ${preSkip} (48 kHz samples)`);
}

// An RFC 7845 OpusHead for a mono or stereo stream, as an encoder that emits none would have declared.
function opusHead(rate: number, channels: number, preSkip: number): Uint8Array {
	if (channels > 2) throw new Error(`the opus encoder emitted no OpusHead for ${channels} channels`);
	if (preSkip > 0xffff) throw new Error(`opus pre-skip ${preSkip} does not fit in an OpusHead`);
	const head = new Uint8Array(19);
	head.set(new TextEncoder().encode("OpusHead"));
	const view = new DataView(head.buffer);
	view.setUint8(8, 1); // version
	view.setUint8(9, channels);
	view.setUint16(10, preSkip, true);
	view.setUint32(12, rate, true);
	// Output gain and channel mapping family 0 stay zero.
	return head;
}

// The resolved config with the encoder settings and the probed decoder description, if the codec emitted one.
function withDescription(
	resolved: Resolved,
	encoder: AudioEncoderConfig,
	description: Catalog.Hex | undefined,
): Resolved & { encoder: AudioEncoderConfig } {
	return {
		...resolved,
		catalog: { ...resolved.catalog, ...(description === undefined ? {} : { description }) },
		encoder,
	};
}

function sameFormat(a: Format, b: Format): boolean {
	return a.sampleRate === b.sampleRate && a.channelCount === b.channelCount;
}

// Convert captured audio to the format `pipeline` was built for, whatever format it arrives in.
function bridge(pipeline: Pipeline): Bridge {
	let from: Format | undefined;
	let convert: Browser.Resampler | undefined;
	return (frame, format) => {
		if (!from || !sameFormat(from, format)) {
			from = format;
			convert =
				format.sampleRate === pipeline.format.sampleRate
					? undefined
					: new Browser.Resampler({
							from: format.sampleRate,
							to: pipeline.format.sampleRate,
							channels: format.channelCount,
						});
		}
		// Remixing works in place, and the replacement still needs the capture's own planes.
		const pcm = convert
			? convert.push(frame)
			: { timestamp: frame.timestamp, channels: frame.channels.map((plane) => plane.slice()) };
		if (!pcm) return;
		pipeline.push({
			timestamp: pcm.timestamp,
			channels: Browser.remix(pcm.channels, pipeline.format.channelCount),
		});
	};
}

// Convert the outgoing tail as one clip so the filter spans codec frame boundaries.
function splice(frames: AudioFrame[], rate: number, next: Format): AudioFrame {
	const samples = frames.reduce((sum, frame) => sum + frame.channels[0].length, 0);
	const clip = frames[0].channels.map((_, channel) => {
		const plane = new Float32Array(samples);
		let offset = 0;
		for (const frame of frames) {
			plane.set(frame.channels[channel], offset);
			offset += frame.channels[channel].length;
		}
		return plane;
	});
	const planes = Browser.Resampler.clip(clip, rate, next.sampleRate);
	return { timestamp: frames[0].timestamp, channels: Browser.remix(planes, next.channelCount) };
}

// Build the framer for a config, given the rate the PCM actually arrives at. That's the catalog rate
// for a capture graph, but a decoded file can arrive at a rate the codec doesn't carry (44100 for
// Opus), and the framer has to count the samples we're handed rather than the ones the encoder emits.
function createFramer(resolved: Resolved, sampleRate: number): Framer {
	const config = resolved.catalog;

	// WebCodecs copies input AudioData timestamps to encoded chunks. Align those inputs to codec frames
	// because the worklet's 128-sample quanta usually do not align with Opus frame boundaries.
	if (config.codec.startsWith("mp4a")) {
		return new Framer({
			sampleRate,
			channels: config.numberOfChannels,
			size: { samples: AAC_FRAME_SAMPLES },
		});
	}

	if (config.codec !== "opus") throw new Error(`unsupported audio codec: ${config.codec}`);
	return new Framer({
		sampleRate,
		channels: config.numberOfChannels,
		size: { duration: resolved.frameDuration ?? OPUS_FRAME_DURATION },
	});
}

// Resolve the bare codec shorthands to their full config object so callers can read fields uniformly.
function normalizeCodec(codec: Codec): OpusConfig | AacConfig {
	if (codec === "opus") return { mime: "opus" };
	if (codec === "aac") return { mime: "aac" };
	return codec;
}

// `application` and `signal` are in the WebCodecs spec but missing from lib.dom.d.ts.
// https://www.w3.org/TR/webcodecs-opus-codec-registration/#dom-opusencoderconfig
interface OpusEncoderConfigExt extends OpusEncoderConfig {
	application?: "voip" | "audio" | "lowdelay";
	signal?: "auto" | "voice" | "music";
}

// Opus settings implied by the audio kind. These are only defaults: any field set explicitly via
// OpusConfig (carried in opusOptions) overrides them, so a caller can always opt out. No kind leaves
// every knob to the browser.
function opusKindDefaults(kind: Kind | undefined): OpusEncoderConfigExt {
	switch (kind) {
		case "voice":
			return { application: "voip", signal: "voice" };
		case "music":
			return { application: "audio", signal: "music" };
		case undefined:
			return {};
	}
}

/**
 * Build the WebCodecs encoder config from the catalog (decoder) config, a Kind hint, and any
 * Opus-only knobs. Those knobs are kept out of the catalog since they only affect encoding. AAC has
 * no such knobs, so it just uses the shared base fields (codec/sampleRate/channels/bitrate).
 * @internal
 */
export function toEncoderConfig(
	resolved: Resolved,
	kind: Kind | undefined,
	opusOptions: OpusEncoderConfigExt,
): AudioEncoderConfig {
	const config = resolved.catalog;
	const encoderConfig: AudioEncoderConfig = {
		codec: config.codec,
		sampleRate: config.sampleRate,
		numberOfChannels: config.numberOfChannels,
		bitrate: config.bitrate,
	};

	if (config.codec.startsWith("mp4a")) {
		// Pin raw AAC: the catalog carries a synthesized AudioSpecificConfig, which is only valid for
		// raw frames. An ADTS default would make the frames self-describing and that description wrong.
		encoderConfig.aac = { format: "aac" };
	}

	if (config.codec === "opus") {
		// Start from the kind's defaults, then let explicit opusOptions win (undefined knobs were
		// already dropped upstream, so the spread only overrides what the caller actually set).
		const opus: OpusEncoderConfigExt = { ...opusKindDefaults(kind), ...opusOptions };

		// The exact duration, not the catalog's rounded jitter hint: WebCodecs rejects anything but
		// 2.5/5/10/20/40/60 ms, so 2.5 has to arrive as 2500 µs rather than 3000.
		if (resolved.frameDuration !== undefined) {
			opus.frameDuration = resolved.frameDuration.asMicros();
		}

		if (Object.keys(opus).length > 0) {
			encoderConfig.opus = opus;
		}
	}

	return encoderConfig;
}

/**
 * Snap a rate to one the codec can actually encode at.
 *
 * The capture runs at whatever suits the device, and several renditions may share it, so each
 * rendition converts on its own. WebCodecs rejects input whose rate doesn't match the configured
 * one rather than converting for us, which is what #encode's resampler is for.
 */
function pickSampleRate(mime: CodecMime, requested: number | undefined): number | undefined {
	// Treat a nonsense rate as unknown, rather than snapping it to the codec's floor (7350Hz for AAC).
	const rate = requested !== undefined && Number.isFinite(requested) && requested > 0 ? requested : undefined;

	// Opus only decodes at a handful of rates, and 44.1kHz is not one of them.
	if (mime === "opus") return Catalog.Opus.pickRate(rate ?? Catalog.Opus.DEFAULT_SAMPLE_RATE);

	// The AAC table includes 44100, so an unknown rate can fall through to whatever we captured.
	return rate !== undefined ? Catalog.Aac.pickRate(rate) : undefined;
}
