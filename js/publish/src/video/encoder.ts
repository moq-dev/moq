import { Duration } from "@moq/clock";
import type { Stats as Report } from "@moq/hang";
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
import type { Broadcast } from "../broadcast.ts";
import { asError } from "../error.ts";
import { Slot } from "../publication.ts";
import type { Rendition } from "../rendition.ts";
import { hardwareReliable, pixelAlignment } from "../support/video.ts";
import type { Capture } from "./capture.ts";
import { H264, type Probe, probeConfig, probeEncoder } from "./probe.ts";
import { Bucket, type EncodeOptions, Quantizer, type Scale, WINDOW } from "./quantizer.ts";
import { epochs, normalizeSource, type Source } from "./types.ts";

// Renditions can pace or drop different pictures. A replacement source must start past
// every rendition's last admitted picture and the markers closing their old groups.
const fanoutFloors = new WeakMap<object, { micros: number }>();

// The keyframe interval when the config sets none.
const DEFAULT_JOIN = Duration.secs(2);

/**
 * The effective keyframe interval: the requested join, capped by the broadcast's declared one.
 * The catalog's declared join interval is the longest GOP, fixed for the network broadcast, so a
 * live raise past it stops there.
 */
function keyframeInterval(requested: Duration | undefined, declared: Duration | undefined): Duration {
	const interval = requested ?? DEFAULT_JOIN;
	return declared === undefined ? interval : interval.min(declared);
}

type Claim = { reservation: Moq.Bandwidth.Reservation; ceiling: number };

/**
 * Cumulative encoder output totals, measured from the chunks the encoder produces: the counters
 * it keeps, always present, plus the bitrate it targets, absent while none is resolved. In constant
 * mode that is the applied bitrate, which can lag a grant drop by up to one GOP in a browser that
 * starts one for every new bitrate, as Firefox does.
 */
export type Stats = Required<Pick<Report.RenditionInput, "frames" | "bytes" | "keyframes" | "skipped">> & {
	/** The bitrate the encoder targets, in bits per second, absent while none is resolved. */
	bitrate?: NonNullable<Report.RenditionInput["bitrate"]>;
};

// TODO support signals?
/** Encoder tuning knobs. All optional; the encoder auto-sizes anything left unset. */
export interface Config {
	/** If not provided, the encoder will select the best codec. */
	codec?: string;

	/**
	 * Constrain the encoded width/height in pixels. If unset, source width.max and height.max
	 * constraints provide the cap when both are present; otherwise screens default to logical pixels.
	 */
	maxPixels?: number;

	/**
	 * Cap the encoded resolution to this fraction of the source pixel count.
	 * For example 0.25 yields a quarter of the pixels (half the width and height),
	 * scaling with the source instead of assuming a fixed resolution.
	 * When combined with maxPixels, the smaller resulting cap wins.
	 */
	maxScale?: number;

	/**
	 * The time between join points: the longest a group runs before the next keyframe. A joining
	 * subscriber forces one sooner once the group's deltas outweigh the track's refresh ratio. The
	 * broadcast declares the longest as its catalog's `sync.interval` when media is first
	 * listed, which then bounds every group: a live change past it, including to infinite, is capped
	 * there until a new network broadcast declares again. Anything but a positive duration refuses
	 * the rendition. (default: 2000 milliseconds)
	 */
	join?: Duration;

	/**
	 * The rendition's bitrate cap. Where the browser honors a per-frame quantizer, the encoder holds a
	 * constant quality and spends up to the cap only on complex scenes; elsewhere it runs a constant
	 * bitrate at the cap. If not provided, it is derived from the width, height, framerate, and codec.
	 */
	maxBitrate?: number;

	/**
	 * Multiplies the default bitrate cap. At 30 fps H.264 that cap is 4 Mbps for 720p and levels off
	 * toward 10 Mbps for larger pictures; 60 fps costs 1.5x, and other codecs scale it (H.265 0.7x).
	 * `maxBitrate` still caps the result. (default: 1)
	 */
	bitrateScale?: number;

	/**
	 * Cap the encoded frame rate. If set below the captured rate, frames are dropped to hit this target.
	 * Also feeds the bitrate calculation and the encoder config. Defaults to the source's nominal rate,
	 * or 30 fps when the source reports no usable rate.
	 */
	frameRate?: number;
}

/** Signals the encoder reads. */
export type EncoderInput = {
	/**
	 * Whether to encode this rendition. Defaults to true. When false it stops encoding but stays in the
	 * catalog with `enabled: false` and its last config, and stays registered so a subscriber still gets
	 * an idle track.
	 */
	enabled: Getter<boolean>;

	/**
	 * The broadcast to register the rendition on. When undefined, the encoder still resolves
	 * its config but has nowhere to publish.
	 */
	broadcast: Getter<Broadcast | undefined>;

	/** The capture pipeline supplying frames and the source track. */
	capture: Getter<Capture | undefined>;

	/**
	 * The bandwidth allocator to draw from, or undefined (the default) for the broadcast's own. While a
	 * subscriber is attached, the encoder reserves its ceiling and follows the grant instead of the
	 * whole-session estimate.
	 */
	bandwidth: Getter<Moq.Bandwidth.Handle | undefined>;
};

/** Constructor options: the wired inputs plus the live-editable {@link Config} tuning knobs. */
export type EncoderProps = Inputs<EncoderInput> & {
	/** User tuning knobs. Seed a value or wire a Signal; also live-editable via `encoder.config`. */
	config?: Config | Signal<Config | undefined>;
};

/** Signals the encoder derives. */
export type EncoderOutput = {
	/**
	 * Why nothing is encoding: a fatal encoder error, an invalid setting, or no codec the browser can
	 * encode. Cleared by a new capture source or format, new encoder settings, or
	 * {@link Encoder.retry}, which can't clear an invalid setting.
	 */
	error: Getter<Error | undefined>;
	/**
	 * The catalog config published for this rendition, `enabled: false` while disabled, or undefined
	 * until one resolves.
	 */
	catalog: Getter<Catalog.VideoConfig | undefined>;
	/**
	 * The resolved WebCodecs config (codec, bitrate, dimensions), available even with no subscriber.
	 * In constant mode `bitrate` is the applied rate, which takes a new grant at the next frame, or at the
	 * next keyframe in a browser that starts one for every new bitrate, as Firefox does. In
	 * `bitrateMode: "quantizer"` the encoder picks each frame's QP to keep its output under `bitrate`,
	 * which follows the grant immediately.
	 */
	resolved: Getter<VideoEncoderConfig | undefined>;
	/**
	 * True while encoding: enabled and the rendition has a track, which with the broadcast's
	 * `onDemand: "all"` also takes a subscriber.
	 */
	active: Getter<boolean>;
	/**
	 * Cumulative output totals (frames, bytes, keyframes, skipped) measured while serving, and the
	 * target bitrate.
	 */
	stats: Getter<Stats>;
};

/**
 * A single video rendition encoder.
 *
 * Registers itself on the {@link Broadcast} under {@link name} (via `broadcast.video(name)`), resolves
 * the best codec/bitrate/dimensions for the capture, and encodes frames while enabled, so a late
 * subscriber or fetch finds the recent groups in the track's cache. The broadcast's `onDemand: "all"` encodes
 * only while a subscriber is attached instead. A joining subscriber that wants a newer group gets a
 * fresh keyframe either way. Rename by constructing a new encoder; the name is not a signal.
 *
 * The catalog advertises the largest size encoded so far as the coded-size ceiling, so a capture that
 * shrinks resizes in band at a keyframe. Outgrowing the ceiling re-probes and advertises a larger one,
 * in place unless the codec string changes, which the broadcast serves under a new track name.
 */
export class Encoder {
	/** The full track name of this rendition, e.g. `"video/hd"`. */
	readonly name: string;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<EncoderInput>;

	/** The live-editable encoder tuning knobs (codec, dimensions, bitrate, frame rate). */
	readonly config: Signal<Config | undefined>;

	/**
	 * The capture supplying this rendition, or undefined while none is wired.
	 *
	 * A snapshot. Read {@link in}.capture through an effect instead when you need to react to it
	 * being swapped.
	 */
	// fallow-ignore-next-line unused-class-member
	get capture(): Capture | undefined {
		return this.in.capture.peek();
	}

	// The current slot's terminal failure, which ends its track. Internal steps read this rather than
	// `out.error`, which also reports their own failures and would rerun the step that failed.
	#fatal = new Signal<Error | undefined>(undefined);

	// The resolution runs that threw for their current inputs (no supported codec, an invalid knob),
	// oldest first, so no config is coming until one reruns.
	#failures = new Signal<{ error: Error }[]>([]);

	// Bumped by {@link retry} to rerun a failed probe with the same inputs.
	#retries = new Signal(0);

	readonly #out = {
		error: new Derived([this.#fatal, this.#failures], (fatal, failures) => fatal ?? failures[0]?.error),
		catalog: new Signal<Catalog.VideoConfig | undefined>(undefined),
		resolved: new Signal<VideoEncoderConfig | undefined>(undefined),
		active: new Signal<boolean>(false),
		stats: new Signal<Stats>({ frames: 0, bytes: 0, keyframes: 0, skipped: 0 }),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<EncoderOutput> = this.#out;

	// The output dimensions of the video in pixels.
	#dimensions = new Signal<{ width: number; height: number } | undefined>(undefined);

	// The coded-size ceiling to probe for the current slot: each side's largest of its accepted
	// ceiling and the current size. A smaller capture resizes in band below it without changing what
	// the catalog advertises.
	#coded = new Signal<{ slot: Slot<Catalog.VideoConfig>; width: number; height: number } | undefined>(undefined);

	// The config the browser accepted and encoded a probe frame with, and the codec string it reported.
	// Kept through a re-probe, so the rendition stays in the catalog until the new probe replaces it.
	#codec = new Signal<Detected | undefined>(undefined);

	// The config at the current size, its bandwidth budget, and the probe it runs under.
	#live = new Signal<{ config: Probe["config"]; rate: number; detected: Detected } | undefined>(undefined);

	// The configured bitrate once a constant-bitrate encoder starts its first GOP.
	#applied = new Signal<number | undefined>(undefined);

	// Uncapped target bitrate (pixels, maxBitrate), the reservation's ceiling.
	#ceiling = new Signal<number | undefined>(undefined);

	// This rendition's claim on the connection, held while a track is live.
	#reservation = new Signal<Claim | undefined>(undefined);

	// Only the knobs the probe encodes with, narrowed out of `config` and the source so tuning any
	// other knob, or a bandwidth grant, doesn't re-probe the hardware.
	#target: Computed<Target | undefined>;

	// A keyframe asked for by {@link cut} and not yet encoded.
	#cut = false;

	// Whether the current size isn't a multiple of 16.
	#uneven: Computed<boolean>;

	/** @internal Whether `out.error` is set, so no frames are coming until a retry or an input changes. */
	readonly failed: Computed<boolean>;

	/**
	 * @internal Whether the catalog config resolved, or failed and won't until an input changes.
	 * `<moq-publish>` holds its first announce until this is set.
	 */
	readonly settled: Computed<boolean>;

	// The capture inputs #runCaptureRecovery last saw, carried across a gap in the source or display.
	#seen?: {
		capture?: Capture;
		source?: unknown;
		display?: { width: number; height: number; scale?: number };
	};
	#signals = new Effect();
	// What this rendition keeps for the current network broadcast's track: its ceiling, maxima, last
	// config, and failure. A network broadcast keeps a rendition's track when it re-registers, so
	// returning to one continues them, while a new one starts its own.
	#slot = new Signal<Slot<Catalog.VideoConfig> | undefined>(undefined);
	// The slot while no network broadcast is serving the rendition, such as for a local preview.
	#local = new Slot<Catalog.VideoConfig>();
	// Whether the rendition was disabled since a config last resolved, so it keeps advertising its last
	// config as disabled until the re-enabled capture resolves a new one. A capture that never reopens
	// leaves it disabled, which is accurate: no frames are coming.
	#paused = false;

	// The capture clock can restart when a camera is reopened or replaced. Keep the last submitted
	// timestamp per track so each new encode run maps its source epoch strictly after the content the
	// track already holds.
	#timeline?: { track: Moq.Track.Producer; last?: number };

	constructor(name: string, props?: EncoderProps) {
		this.name = name;
		this.in = {
			enabled: getter(props?.enabled ?? true),
			broadcast: getter(props?.broadcast),
			capture: getter(props?.capture),
			bandwidth: getter(props?.bandwidth),
		};
		this.config = Signal.from(props?.config);
		this.#target = this.#signals.computed((effect): Target | undefined => {
			const capture = effect.get(this.in.capture);
			if (!capture) return;

			const source = effect.get(capture.in.source);
			if (!source) return;

			const user = effect.get(this.config) ?? {};
			return {
				required: user.codec ?? "",
				// Prefer the explicitly requested rate; the encode loop drops frames to enforce it.
				framerate: user.frameRate ?? sourceFrameRate(source) ?? 30,
				maxPixels: user.maxPixels,
				bitrateScale: user.bitrateScale ?? 1,
				maxBitrate: user.maxBitrate,
			};
		});
		this.#uneven = this.#signals.computed((effect) => {
			const size = effect.get(this.#dimensions);
			return size !== undefined && (size.width % 16 !== 0 || size.height % 16 !== 0);
		});
		this.failed = this.#signals.computed((effect) => effect.get(this.#out.error) !== undefined);
		this.settled = this.#signals.computed(
			(effect) => effect.get(this.#out.catalog) !== undefined || !!effect.get(this.failed),
		);

		// Every step that resolves the config records a throw as a failure, so a bad input settles the
		// gate instead of holding the announce forever.
		for (const run of [
			this.#runCatalog,
			this.#runCodec,
			this.#runResolved,
			this.#runAlignment,
			this.#runDimensions,
			this.#runCeiling,
		]) {
			this.#signals.run((effect) => {
				try {
					run.call(this, effect);
				} catch (err) {
					this.#fail(effect, err);
					throw err;
				}
			});
		}
		this.#signals.run(this.#runError.bind(this));
		this.#signals.run(this.#runSettingsRecovery.bind(this));
		this.#signals.run(this.#runCaptureRecovery.bind(this));
		this.#signals.run(this.#runRegister.bind(this));
		this.#signals.run((effect) => {
			const live = effect.get(this.#live);
			let bitrate = live?.rate;
			if (bitrate && !live?.detected.scale) bitrate = effect.get(this.#applied) ?? bitrate;
			effect.set(this.#out.resolved, live && { ...live.config, bitrate });
			this.#out.stats.update((stats) => ({ ...stats, bitrate }));
		});
	}

	// The current slot, read through `effect`.
	#current(effect: Effect): Slot<Catalog.VideoConfig> {
		return effect.get(this.#slot) ?? this.#local;
	}

	// The fatal error is the current slot's, so a new network broadcast starts without one.
	#runError(effect: Effect): void {
		effect.set(this.#fatal, effect.get(this.#current(effect).error));
	}

	// Report a failure until `effect` reruns.
	#fail(effect: Effect, cause: unknown): void {
		const failure = { error: asError(cause) };
		this.#failures.update((failures) => [...failures, failure]);
		effect.cleanup(() => this.#failures.update((failures) => failures.filter((other) => other !== failure)));
	}

	// Any notification of the encoder settings re-arms a failure, including a setting mutated in place.
	#runSettingsRecovery(effect: Effect): void {
		effect.get(this.config);
		this.#rearm();
	}

	// Read only capture inputs here, never bandwidth grants or the error itself; demand is not a retry.
	// A gap in the source or display (a capture released and handed back) keeps the last ones, so only
	// a different capture re-arms a failure, such as the new track a re-enabled camera opens.
	#runCaptureRecovery(effect: Effect): void {
		const capture = effect.get(this.in.capture);
		const seen = this.#seen;
		const same = seen !== undefined && seen.capture === capture;
		const source = (capture && effect.get(capture.in.source)) ?? (same ? seen.source : undefined);
		const display = (capture && effect.get(capture.out.display)) ?? (same ? seen.display : undefined);
		this.#seen = { capture, source, display };
		if (
			same &&
			seen.source === source &&
			seen.display?.width === display?.width &&
			seen.display?.height === display?.height &&
			seen.display?.scale === display?.scale
		) {
			return;
		}
		this.#rearm();
	}

	// Clear a latched failure, so the broadcast serves the rendition again under a fresh track name.
	#rearm(): void {
		(this.#slot.peek() ?? this.#local).error.set(undefined);
	}

	// Register the rendition on the broadcast and drive its catalog + encode loop. Re-registers cleanly
	// when the broadcast swaps.
	#runRegister(effect: Effect): void {
		const broadcast = effect.get(this.in.broadcast);
		if (!broadcast) return;

		const rendition = broadcast.video(this.name);
		rendition.capture = effect.computed((inner) => {
			if (!inner.get(this.in.enabled)) return;
			const capture = inner.get(this.in.capture);
			const source = capture && inner.get(capture.in.source);
			return source ? capture : undefined;
		});
		effect.cleanup(() => rendition.close());
		effect.proxy(this.#slot, rendition.slot);
		effect.cleanup(() => this.#slot.set(undefined));

		// The longest group, which the broadcast declares as the catalog's join interval. Keyframes
		// follow timestamps rather than a frame count, so the requested join is the effective one.
		effect.run((effect) => {
			rendition.join.set(effect.get(this.config)?.join ?? DEFAULT_JOIN);
		});

		// Publish the resolved catalog config; undefined (until one resolves) leaves it out of the catalog.
		effect.proxy(rendition.config, this.out.catalog);
		effect.proxy<Report.RenditionInput | undefined>(rendition.stats, this.out.stats);
		effect.proxy(rendition.failure, this.out.error);

		// Encode while enabled and the broadcast hands over the track (with `onDemand: "all"`, a subscriber is attached).
		effect.run((effect) => {
			const enabled = effect.get(this.in.enabled);
			const track = effect.get(rendition.track);
			const error = effect.get(this.#fatal);
			effect.set(this.#out.active, enabled && !!track && !error, false);
			if (!enabled || !track || error) return;

			this.#encode(rendition, broadcast.out.join, effect);
		});

		// Reserve against the connection while a subscriber is attached. Wait for a ceiling so we
		// never claim 0 and starve siblings for a tick. Closing the reservation hands the room to
		// siblings, and an unwatched rendition encodes at its configured bitrate: its backlog is
		// served from the cache rather than paced live.
		effect.run((effect) => {
			const enabled = effect.get(this.in.enabled);
			const track = effect.get(rendition.track);
			const allocator = effect.get(this.in.bandwidth) ?? effect.get(broadcast.in.bandwidth);
			if (!enabled || !track || !allocator || effect.get(this.#fatal)) return;

			const demanded = track.demand().wanted;
			effect.run((effect) => {
				if (!effect.get(demanded)) return;

				let claim: Claim | undefined;
				effect.watch(this.#ceiling, (ceiling) => {
					if (ceiling === undefined || claim) return;
					claim = { reservation: allocator.reserve(track.demand(), ceiling), ceiling };
					this.#reservation.set(claim);
				});
				effect.cleanup(() => {
					claim?.reservation.close();
					if (this.#reservation.peek() === claim) this.#reservation.set(undefined);
				});
			});
		});
	}

	// Encode captured frames into the track producer, reconfiguring when the resolved config changes.
	#encode(
		{ track: tracks, slot: slots }: Rendition<Catalog.VideoConfig>,
		join: Getter<Duration | undefined>,
		effect: Effect,
	): void {
		const track = effect.get(tracks);
		if (!track) return;
		const capture = effect.get(this.in.capture);
		if (!capture) return;

		const producer = new Container.Legacy.Producer(track, new Container.Legacy.Format("video"));
		const timeline = this.#timeline?.track === track ? this.#timeline : { track };
		this.#timeline = timeline;
		// Set once the track is about to end, settled once the teardown below wrote what the codec held.
		let closing: PromiseWithResolvers<void> | undefined;
		const slot = slots.peek();
		const drain: Slot["drain"] = (ending, taken) => {
			// Leaving the track to another encoder ends the group at the last frame written, below.
			if (ending !== track || taken) return;
			closing ??= Promise.withResolvers();
			return closing.promise;
		};
		if (slot) slot.drain = drain;
		const demand = track.demand();
		effect.cleanup(() => this.#applied.set(undefined));

		// Microseconds, as VideoFrame timestamps are.
		let lastKeyframe: number | undefined;
		let lastEncoded: number | undefined;
		// The catalog declares no reordering, so each chunk must present after the one before it.
		let lastOutput: number | undefined;
		let seenFanout: unknown;
		// The largest group demand asked for that a keyframe already answers, including one still in
		// the encoder. A join over the refresh ratio asks for one past the largest, which the next frame
		// opens; any other join is served by a group already written, encoded with or without demand.
		let answered: bigint | undefined;
		// The group past the largest while a subscriber asks for one, named so that requests made while
		// the keyframe is still in the encoder ask for the same group and coalesce into it.
		const asked = (): bigint | undefined =>
			demand.refresh.peek() ? (track.largest()?.group ?? -1n) + 1n : undefined;
		const answer = () => {
			const wanted = asked();
			if (wanted !== undefined && (answered === undefined || wanted > answered)) answered = wanted;
		};
		const covered = () => {
			const largest = track.largest()?.group ?? -1n;
			return answered !== undefined && answered > largest ? answered : largest;
		};
		let tearingDown = false;
		let outputEnabled = true;

		// Keep the budget through a disable, which clears the live config before the black keyframe.
		let quantizer: { scale: Scale; control: Quantizer } | undefined;
		// What constant mode encoded beyond the granted bitrate it runs at, in seconds of that, `paying`. Its
		// rate control overshoots a busier scene for a second or more, and can't compress some to the grant at
		// all, so past the window frames are held rather than queued on the uplink.
		const overrun = new Bucket();
		let paying: number | undefined;
		let budget = 0;
		// The scaled delta frame that took the last new bitrate, until its output shows what that cost.
		let retuned: number | undefined;
		// Whether to draw frames at the encoder's size, once a new bitrate cost a keyframe it shouldn't have.
		let drawing = false;
		let resize: ((frame: VideoFrame, size: Size) => VideoFrame) | undefined;
		effect.watch(this.#live, (live) => {
			if (live) budget = live.rate;
		});

		// The last frame encoded before the latest reset: whatever the codec still outputs up to it belongs
		// to the abandoned group. A timestamp rather than a count, since a realtime encoder may drop a
		// frame without an output.
		let discardBefore: number | undefined;
		const reset = () => {
			producer.reset();
			quantizer?.control.reset();
			overrun.level = 0;
			discardBefore = timeline.last;
			// Kept until a frame is admitted, so a zero grant restarts on a keyframe once one returns.
			this.#cut = true;
		};
		// An uplink too slow for what is queued would spend its new rate on stale video, so abandon the open
		// group, whose stream drops what the page still holds.
		effect.run((effect) => {
			const cuts = effect.get(this.#reservation)?.reservation.cuts;
			if (!cuts) return;
			let last = cuts.peek();
			effect.watch(cuts, (cuts) => {
				if (cuts > last) reset();
				last = cuts;
			});
		});

		// An explicit cap can change the constant-bitrate config immediately. Quantizer mode takes
		// its budget per frame, and constant mode applies a bandwidth grant in the encode loop.
		const settings = effect.computed((effect) => {
			const live = effect.get(this.#live);
			if (!live) return;
			const scale = live.detected.scale;
			return {
				config: scale ? { ...live.config, bitrate: undefined } : live.config,
				scale,
				reported: live.detected.reported,
			};
		});

		effect.spawn(async () => {
			const encoder = new VideoEncoder({
				output: (frame: EncodedVideoChunk) => {
					// A browser may deliver an output after flush or close. Once this encode run is
					// retired, its output belongs to the old capture state and must never reach a
					// producer used by a replacement run.
					if (!outputEnabled) return;
					// Neither published nor counted, even once the replacement group has started.
					if (discardBefore !== undefined && frame.timestamp <= discardBefore) return;
					if (lastOutput !== undefined && frame.timestamp <= lastOutput) {
						this.#abort(
							new Error(`encoder reordered a frame at ${frame.timestamp}us behind ${lastOutput}us`),
							track,
						);
						return;
					}
					lastOutput = frame.timestamp;
					const key = frame.type === "key";
					if (key) {
						lastKeyframe = frame.timestamp;
						// Chrome rekeys on every new bitrate while it scales the input, which the probe's
						// unscaled frames don't show. Following each grant would then emit one per grant.
						if (frame.timestamp === retuned) drawing = true;
					}

					this.#out.stats.update((stats) => ({
						...stats,
						frames: stats.frames + 1,
						bytes: stats.bytes + frame.byteLength,
						keyframes: key ? stats.keyframes + 1 : stats.keyframes,
					}));

					if (quantizer) quantizer.control.output(frame.timestamp, frame.byteLength, key);
					else if (paying) overrun.fill((frame.byteLength * 8) / paying);
					try {
						producer.encode(frame, Duration.micros(frame.timestamp), key);
						// Including a keyframe the encoder placed on its own, which opened a group too.
						if (key) answer();
					} catch (error) {
						if (tearingDown || effect.abort.aborted)
							console.warn("video encoder output failed while stopping:", error);
						else this.#abort(error, track);
					}
				},
				error: (err: Error) => {
					// The black keyframe is cosmetic; failing it must not end the track the broadcast owns.
					if (tearingDown || effect.abort.aborted) console.warn("video encoder failed while stopping:", err);
					else {
						this.#abort(err, track);
					}
				},
			});

			// What the encoder was last configured with. The resolved config clears on disable, before
			// the black keyframe below is encoded.
			let configured: VideoEncoderConfig | undefined;
			// The catalog codec string this encoder serves. A change moves the rendition to a fresh track,
			// so this encoder stops reconfiguring and drains its last group whole on the old track instead.
			let codec: string | undefined;
			let retiring = false;
			// Set when the size changed, so the next frame opens a group whose keyframe carries it.
			let resized = false;
			const configure = (config: VideoEncoderConfig) => {
				encoder.configure(config);
				if (configured && (configured.width !== config.width || configured.height !== config.height)) {
					resized = true;
				}
				configured = config;
				if (lastKeyframe !== undefined) this.#applied.set(config.bitrate);
			};
			effect.run((effect) => {
				const current = effect.get(settings);
				if (!current) return;
				const { config, scale, reported } = current;
				if (codec !== undefined && codec !== reported) {
					retiring = true;
					return;
				}
				// A transient probe can report the new codec and then settle back before the
				// broadcast rotates tracks. Do not leave the encoder permanently retired.
				if (retiring && codec === reported) retiring = false;
				if (retiring) return;

				const bitrate = this.#live.peek()?.rate;
				if (!scale && (bitrate === undefined || bitrate === 0)) {
					// Wait for a positive grant when we can't apply new settings yet.
					effect.get(this.#live);
					return;
				}
				try {
					configure(scale ? config : { ...config, bitrate });
				} catch (error) {
					this.#abort(error, track);
					return;
				}
				codec = reported;
				// A new size keeps the control, whose estimates follow the next few frames.
				if (!scale) quantizer = undefined;
				else if (quantizer?.scale.codec !== scale.codec || quantizer.scale.max !== scale.max) {
					quantizer = { scale, control: new Quantizer(scale, config.width * config.height) };
				}
			});

			// Encode `frame`, at the controlled QP in quantizer mode.
			const encode = (frame: VideoFrame, keyFrame: boolean, bitrate = budget) => {
				const options: EncodeOptions = { keyFrame };
				if (quantizer) {
					const qp = quantizer.control.next(frame.timestamp, keyFrame, bitrate);
					options[quantizer.scale.codec] = { quantizer: qp };
				}
				// Never back to the encoder's own scaling, since switching costs a keyframe too.
				const size = configured;
				if (!drawing || !size || !scales(frame, size)) {
					encoder.encode(frame, options);
					return;
				}
				resize ??= resizer();
				const drawn = resize(frame, size);
				try {
					encoder.encode(drawn, options);
				} finally {
					drawn.close();
				}
			};

			effect.run((effect) => {
				const fanout = effect.get(capture.out.frames);
				if (!fanout) return;
				// A new source epoch has its own pacing cursor. Keep the track-wide high
				// water mark for discarding old codec output and mapping the next epoch.
				let epoch: object | undefined;
				let offset: number | undefined;
				const restart = () => {
					discardBefore = timeline.last;
					producer.discontinuity();
					this.#cut = true;
					lastKeyframe = undefined;
					lastEncoded = undefined;
					offset = undefined;
				};
				const floor = () => {
					const largest = track.largest()?.group;
					const scale = track.timescale;
					// Round down exactly before advancing one whole WebCodecs microsecond.
					const marker =
						largest === undefined || !scale ? -1 : Number((largest * 1_000_000n) / BigInt(scale));
					return Math.max(timeline.last ?? -1, marker);
				};
				const shared = fanoutFloors.get(fanout) ?? { micros: -1 };
				fanoutFloors.set(fanout, shared);
				if (seenFanout !== undefined && seenFanout !== fanout) {
					restart();
					// Each switching rendition contributes its discontinuity marker synchronously,
					// before any reader can resolve the first picture from the replacement.
					shared.micros = Math.max(shared.micros, floor());
				}
				seenFanout = fanout;
				const mapTimestamp = (input: number): number => {
					// Some cameras restart their clocks without replacing the capture stream.
					// Equal timestamps are duplicates and still go through pacing below.
					if (offset !== undefined && lastEncoded !== undefined && input + offset < lastEncoded) restart();
					if (offset === undefined) {
						const last = Math.max(shared.micros, floor());
						offset = Math.max(0, last + 1 - input);
					}
					return input + offset;
				};

				// Our own stream off the shared capture, so the preview or another rendition reading
				// slowly can't take frames from this one. Teardown ends a pending read by cancelling it;
				// racing the read against teardown would drop a frame that had already resolved, unclosed.
				const reader = fanout.subscribe(effect).getReader();
				let accepting = true;
				effect.cleanup(() => {
					accepting = false;
					// A capture replacement invalidates output queued before the last submitted
					// picture. The replacement mapper starts after that boundary, so it remains
					// publishable while an old codec callback cannot splice into the new group.
					if (capture.out.frames.peek() !== fanout) discardBefore = timeline.last;
					reader.cancel().catch(() => {});
				});

				effect.spawn(async () => {
					for (;;) {
						const { value } = await reader.read();
						if (!value) break;
						let frame = value;

						// Ours now: every path below has to close it.
						try {
							if (!accepting || effect.abort.aborted) break;
							if (retiring) continue;
							const current = epochs.get(frame);
							if (current !== epoch && offset !== undefined) restart();
							epoch = current;
							const timestamp = mapTimestamp(frame.timestamp);
							const live = this.#live.peek();
							const bitrate = live?.rate ?? budget;
							const granted = live !== undefined && bitrate < live.config.bitrate;
							overrun.drain(timestamp, 1);
							// Nothing encoded without a grant counts against the next one.
							if (!granted || !paying) overrun.level = 0;
							// A larger grant pays the same bits off sooner, while a smaller one isn't charged for
							// what the last allowed.
							else if (bitrate > paying) {
								overrun.level *= paying / bitrate;
								paying = bitrate;
							}
							const held = !quantizer && (bitrate === 0 || overrun.level >= WINDOW);
							if (!held && encoder.state !== "configured") continue;
							// A pending input means the codec is saturated. Keep capture live instead of
							// growing a stale encode queue whose lateness every viewer has to buffer.
							// Drop before answering a keyframe request or advancing the frame-rate cursor.
							// Likewise while quantizer mode's bucket is full: the scene outgrew the largest QP,
							// and while constant mode overran its grant or has none to spend.
							if (
								held ||
								encoder.encodeQueueSize > 0 ||
								quantizer?.control.admit(timestamp, bitrate) === false
							) {
								this.#out.stats.update((stats) => ({ ...stats, skipped: stats.skipped + 1 }));
								continue;
							}

							// This doesn't need to be reactive.
							const config = this.config.peek();

							// Pace to the target frame rate by dropping frames that arrive too soon.
							// Allow half an interval of slack so jittery capture timestamps don't drop
							// a frame we meant to keep.
							const targetFrameRate = config?.frameRate;
							if (lastEncoded !== undefined) {
								if (timestamp === lastEncoded) continue;
								if (targetFrameRate && timestamp - lastEncoded < 500_000 / targetFrameRate) continue;
							}

							// Refused with the config (see #runDimensions), so an encoder already running stops
							// rather than keyframing every frame.
							if (config?.join?.isZero()) continue;
							// Only admitted pictures need a restamped wrapper. The finally below
							// owns the original on construction failure and the wrapper on success.
							if (timestamp !== frame.timestamp) {
								frame = new VideoFrame(value, { timestamp });
								value.close();
							}
							const interval = keyframeInterval(config?.join, join.peek()).asMicros();

							// Force a keyframe if this is the first frame (no group yet), the GOP elapsed, the
							// caller asked for one, or a join wants a group past the largest. No spacing: the
							// refresh ratio already rate-limits joins by the bytes a group holds.
							const since = lastKeyframe === undefined ? undefined : frame.timestamp - lastKeyframe;
							const wanted = asked();
							const keyFrame =
								resized ||
								since === undefined ||
								since >= interval ||
								this.#cut ||
								(wanted !== undefined && wanted > covered());
							// Follow each bandwidth grant at once, or a drop keeps queueing on the uplink until the
							// group ends. Wait for the keyframe where every new bitrate would cost one.
							const retune = keyFrame || live?.detected.retunes;
							if (retune && !quantizer && configured && configured.bitrate !== bitrate) {
								configure({ ...configured, bitrate });
								if (!keyFrame && scales(frame, configured)) retuned = frame.timestamp;
							}
							if (keyFrame) {
								lastKeyframe = frame.timestamp;
								resized = false;
								// Any keyframe serves an outstanding request and every join before it.
								this.#cut = false;
								answer();
							}

							// A grant that waits for the keyframe doesn't hold the frames before it.
							paying = granted ? configured?.bitrate : undefined;
							encode(frame, keyFrame, bitrate);
							lastEncoded = timestamp;
							timeline.last = timestamp;
							if (since === undefined) this.#applied.set(configured?.bitrate);
						} catch (error) {
							this.#abort(error, track);
							return;
						} finally {
							frame.close();
						}
					}
				});
			});

			// Teardown is ours rather than a cleanup, since disabling first encodes one black keyframe and
			// has to wait for it. A viewer that predates `enabled` keeps selecting a disabled rendition,
			// and shows black instead of a frozen picture.
			await new Promise((resolve) => effect.abort.addEventListener("abort", resolve, { once: true }));
			tearingDown = true;
			try {
				const config = configured;
				if (
					!closing &&
					!this.in.enabled.peek() &&
					config &&
					timeline.last !== undefined &&
					encoder.state === "configured" &&
					track.closed.peek() === undefined
				) {
					// One frame interval after the last picture, in whole microseconds like any VideoFrame.
					const interval = 1_000_000 / (config.framerate ?? 30);
					const frame = black(config, Math.round(timeline.last + interval));
					try {
						encode(frame, true);
						timeline.last = frame.timestamp;
					} finally {
						frame.close();
					}
					// A cosmetic frame must never hold the next enable or track close behind a codec
					// flush. The old codec is closed below even if the browser never settles it.
					const flushed = encoder.flush().then(
						() => true,
						() => true,
					);
					do {
						if (track.closed.peek() !== undefined || tracks.peek() !== track) break;
						const done = await race([
							flushed,
							Signal.race(this.in.enabled),
							Signal.race(tracks),
							track.closed,
							effect.closed,
						]);
						if (done === true || done === undefined) break;
					} while (!this.in.enabled.peek());
				}
			} finally {
				if (slot?.drain === drain) slot.drain = undefined;
				if (closing) {
					// The track ends behind the frames the codec holds. Not awaited, so a stuck codec holds
					// up no later encode; the broadcast closes the track once it has waited long enough.
					void (async (closing) => {
						let whole = false;
						if (encoder.state === "configured") {
							const flushed = encoder.flush().then(
								() => true,
								() => false,
							);
							whole = (await race([flushed, track.closed])) === true;
						}
						outputEnabled = false;
						if (encoder.state !== "closed") encoder.close();
						// A failed codec leaves the group open, which closing the track resets.
						if (whole) producer.cut();
						closing.resolve();
					})(closing);
				} else {
					outputEnabled = false;
					if (encoder.state !== "closed") encoder.close();
					// The broadcast owns this static track across gaps (a disable, or with `onDemand: "all"` a
					// demand gap). Close the current group, marking the break so a later subscriber resumes on
					// the same track without the pre-gap group reading as live. A fatal encoder error closes the
					// track instead.
					if (track.closed.peek() === undefined) producer.discontinuity();
				}
			}
		});
	}

	#abort(error: unknown, track: Moq.Track.Producer): void {
		const failure = (this.#slot.peek() ?? this.#local).error;
		if (failure.peek()) return;
		failure.set(asError(error));
		track.close();
	}

	// Publishes the catalog for the probe: its codec string, the coded-size ceiling, and the bitrate and
	// frame rate maxima. Neither the live size nor the bandwidth grant reaches it. A disabled rendition
	// keeps its last config, since muting also releases the capture it would resolve a new one from. It
	// stays disabled after re-enabling until the reopened capture resolves, so an unmute is one field
	// changing too.
	#runCatalog(effect: Effect): void {
		const enabled = effect.get(this.in.enabled) && !effect.get(this.#fatal);
		const slot = this.#current(effect);
		if (!enabled) this.#paused = true;
		const live = enabled ? effect.get(this.#live) : undefined;
		if (!live) {
			const last = this.#paused ? slot.last : undefined;
			effect.set(this.#out.catalog, last && { ...last, enabled: false });
			return;
		}
		this.#paused = false;

		// Advertise the codec string the probe's encoder reported rather than the one we configured,
		// so it names the profile and level the bitstream actually carries at the ceiling.
		const { config, reported } = live.detected;
		slot.bitrate = Math.max(slot.bitrate, config.bitrate);
		slot.framerate = Math.max(slot.framerate, config.framerate);
		const catalog: Catalog.VideoConfig = {
			codec: reported,
			bitrate: Catalog.u53(slot.bitrate),
			framerate: slot.framerate,
			codedWidth: Catalog.u53(config.width),
			codedHeight: Catalog.u53(config.height),
			optimizeForLatency: true,
			// Realtime WebCodecs encoders emit no B-frames; the output callback refuses one that does.
			reorder: Catalog.u8(0),
			container: { kind: "legacy" } as const,
		};

		slot.last = catalog;
		effect.set(this.#out.catalog, catalog);
	}

	// Probe the hardware for the best codec at the coded-size ceiling. Deliberately depends on as little
	// as possible, since a probe on a busy GPU process takes a long time. The previous result stays in
	// place meanwhile, so a re-probe swaps the catalog entry in one update, or not at all when nothing
	// changed.
	#runCodec(effect: Effect): void {
		// A failure drops the probe too, since it may be what failed, so a recovery waits on a new one.
		const failed = effect.get(this.#fatal) !== undefined;
		const enabled = !failed && effect.get(this.in.enabled);
		const dimensions = enabled ? effect.get(this.#coded) : undefined;
		const target = enabled ? effect.get(this.#target) : undefined;
		if (!enabled || !dimensions || !target) {
			this.#codec.set(undefined);
			return;
		}
		effect.get(this.#retries);

		// Captured now: the run's signal is replaced once a rerun starts.
		const superseded = effect.abort;
		effect.spawn(async () => {
			const { slot } = dimensions;
			try {
				let detected: Aligned;
				try {
					const result = await this.#bestCodec(dimensions, slot.ceiling, target, effect);
					if (!result) return;
					detected = result;
				} catch (err) {
					// A capture that outgrew the accepted ceiling to a size the hardware refuses encodes scaled
					// down to fit it, until a smaller capture reruns the probe. Re-probing the ceiling with the
					// current target, rather than reusing the old probe, still refuses a target the hardware
					// can't meet and survives a disable that dropped the old probe.
					const accepted = slot.ceiling;
					if (
						superseded.aborted ||
						!accepted ||
						(dimensions.width <= accepted.width && dimensions.height <= accepted.height)
					) {
						throw err;
					}
					console.warn(
						`video ${dimensions.width}x${dimensions.height} unsupported, keeping ${accepted.width}x${accepted.height}:`,
						err,
					);
					const result = await this.#bestCodec(accepted, accepted, target, effect);
					if (!result) return;
					detected = result;
				}
				if (superseded.aborted) return;

				// Only an accepted probe commits a ceiling, so a size the hardware refuses never sticks.
				const { width, height } = detected.config;
				slot.ceiling = { width, height, encoder: encoderKey(detected.config), align: detected.align };
				this.#codec.set({ ...detected, slot });
			} catch (err) {
				// A newer probe reports its own outcome.
				if (superseded.aborted) return;

				this.#codec.set(undefined);
				this.#fail(effect, err);
				throw err;
			}
		});
	}

	// Size the probed config to the current dimensions and derive the grant-capped target rate. The
	// config keeps the ceiling as its bitrate; in constant mode the encoder applies the target rate at
	// its next frame, or its next keyframe where every new bitrate costs one, so `resolved` reports the
	// applied rate rather than the grant. Synchronous, so a new bandwidth estimate updates the target
	// within the same microtask. The codec comes from the probe as-is, and the size never exceeds the
	// probe's, so the config is always one the hardware accepted or smaller.
	#runResolved(effect: Effect): void {
		if (!effect.get(this.in.enabled)) return;

		// A probe for another slot describes another track, so wait for this one's.
		const slot = this.#current(effect);
		const detected = effect.get(this.#codec);
		const dimensions = effect.get(this.#dimensions);
		const target = effect.get(this.#target);
		if (!detected || detected.slot !== slot || !dimensions || !target) return;

		// A capture that outgrew the probe encodes scaled down to fit until the re-probe at the new
		// ceiling lands, so the live config never exceeds what the catalog advertises.
		const { width, height } = fit(dimensions, detected.config, detected.align ?? 16);

		// The reservation's ceiling is what we can ever send at this size, not the grant: a grant that
		// followed our own output would hand the room away on a still picture and not have it back when
		// the picture moved. It never exceeds the probe's, which a raised knob outruns until it re-probes.
		const bitrate = Math.min(ceiling(detected.config.codec, { width, height }, target), detected.config.bitrate);
		effect.set(this.#ceiling, bitrate);

		const claim = effect.get(this.#reservation);
		let rate = bitrate;
		if (claim) {
			// Derive the new rate from the claim at the new ceiling, including a cap increase.
			if (claim.ceiling !== bitrate) {
				claim.reservation.update(bitrate);
				claim.ceiling = bitrate;
			}
			const grant = claim.reservation.peek();
			effect.get(claim.reservation.rate);
			if (grant != null) rate = Math.min(bitrate, grant);
		}

		const config = { ...detected.config, width, height, bitrate };
		effect.set(this.#live, { config, rate, detected });
	}

	// A ceiling that is a multiple of 16 doesn't show whether its encoder takes other sizes, so the first
	// resize to one tests that before the live encoder relies on it, encoding a multiple of 16 meanwhile.
	#runAlignment(effect: Effect): void {
		const detected = effect.get(this.#codec);
		if (!detected || detected.align !== undefined || !effect.get(this.#uneven)) return;

		const superseded = effect.abort;
		effect.spawn(async () => {
			// Any uneven size will do, so a resize never restarts the test.
			const { width, height } = detected.config;
			const config = probeConfig({ ...detected.config, width: width - 2, height: height - 2 });
			let align = 16;
			try {
				const support = await effect.race([VideoEncoder.isConfigSupported(config)]);
				if (superseded.aborted) return;
				const probed = support?.supported ? await probeEncoder(config, effect) : undefined;
				if (probed && "reported" in probed) align = 2;
			} catch (err) {
				if (!superseded.aborted) console.warn("moq-publish: encoder needs multiples of 16:", err);
			}
			if (superseded.aborted) return;

			if (detected.slot.ceiling) detected.slot.ceiling.align = align;
			this.#codec.set({ ...detected, align });
		});
	}

	#runDimensions(effect: Effect): void {
		const capture = effect.get(this.in.capture);
		if (!capture) return;

		// The captured size, rather than a frame: this only needs the dimensions, and holding a frame
		// here would mean owning and closing it.
		const display = effect.get(capture.out.display);
		if (!display) return;

		const source = effect.get(capture.in.source);
		if (!source) return;

		const user = effect.get(this.config);
		// Refused here, with the other knobs, so an invalid join settles the encoder without a config.
		if (user?.join?.isZero()) {
			throw new Error(`join must be greater than 0: ${user.join}`);
		}

		const sourcePixels = display.width * display.height;

		// maxPixels caps absolutely; maxScale caps relative to the source. The smaller cap wins.
		let maxPixels =
			user?.maxPixels ??
			sourceConstraintPixels(source) ??
			(user?.maxScale === undefined ? scaledPixels(source, display.scale) : undefined) ??
			sourcePixels;
		if (user?.maxScale !== undefined) {
			if (!Number.isFinite(user.maxScale) || user.maxScale <= 0) {
				throw new Error(`maxScale must be a finite number greater than 0: ${user.maxScale}`);
			}
			maxPixels = Math.min(maxPixels, sourcePixels * user.maxScale);
		}

		const ratio = Math.min(Math.sqrt(maxPixels / sourcePixels), 1);

		const align = pixelAlignment();
		let size = scaleAligned(display, ratio, align);
		// Padding to whole macroblocks can push a picture of about 1080p, such as a 16:10 screen, past the
		// H.264 level we ask for. Shrink it to whole macroblocks on one side rather than lose the codec.
		const macroblocks = Math.ceil(size.width / 16) * Math.ceil(size.height / 16);
		if (macroblocks > H264_MACROBLOCKS && (size.width * size.height) / 256 <= H264_MACROBLOCKS) {
			size = fit(display, scaleAligned(size, 1, 16), align);
		}
		effect.set(this.#dimensions, size);
	}

	// The ceiling to probe: each side's largest of this slot's accepted ceiling and the current size.
	// Reruns once a probe commits a ceiling, which leaves it unchanged.
	#runCeiling(effect: Effect): void {
		const dimensions = effect.get(this.#dimensions);
		if (!dimensions) return;

		const slot = this.#current(effect);
		effect.get(this.#codec);
		const ceiling = slot.ceiling;
		effect.set(this.#coded, {
			slot,
			width: Math.max(ceiling?.width ?? 0, dimensions.width),
			height: Math.max(ceiling?.height ?? 0, dimensions.height),
		});
	}

	// The best config for the given settings, cropped to multiples of 16 when no codec takes the exact
	// size. `accepted` is the slot's last accepted probe, whose alignment holds for the same encoder.
	async #bestCodec(
		dimensions: Size,
		accepted: Slot["ceiling"],
		target: Target,
		effect: Effect,
	): Promise<Aligned | undefined> {
		const { width, height } = dimensions;
		const exact = width % 16 === 0 && height % 16 === 0;
		try {
			const probe = await this.#probeCodecs(dimensions, target, effect);
			if (!probe) return;
			let align: number | undefined = pixelAlignment();
			// A multiple of 16 says nothing about other sizes, so keep what the same encoder showed before.
			if (exact && align !== 16) {
				align = accepted?.encoder === encoderKey(probe.config) ? accepted.align : undefined;
			}
			return { ...probe, align };
		} catch (err) {
			if (effect.abort.aborted || exact || width < 16 || height < 16) throw err;
			console.warn(`moq-publish: ${width}x${height} unsupported, trying multiples of 16:`, err);
			const probe = await this.#probeCodecs(scaleAligned(dimensions, 1, 16), target, effect);
			return probe && { ...probe, align: 16 };
		}
	}

	// Probe each codec in order of preference at exactly `dimensions`.
	async #probeCodecs(dimensions: Size, target: Target, effect: Effect): Promise<Probe | undefined> {
		// A list of codecs to try, in order of preference. Only full RFC 6381 strings: Chrome, Firefox,
		// and Safari all refuse a bare `avc1` or `vp09`, and native players can't decode without the profile.
		const HARDWARE_CODECS = [
			// VP9
			// More likely to have hardware decoding, but hardware encoding is less likely.
			"vp09.00.10.08",

			// H.264
			// Almost always has hardware encoding and decoding.
			...H264,

			// AV1
			// One day will get moved higher up the list, but hardware decoding is rare.
			"av01.0.08M.08",

			// HEVC (aka h.265)
			// More likely to have hardware encoding, but less likely to be supported (licensing issues).
			// Unfortunately, Firefox doesn't support decoding so it's down here at the bottom.
			"hev1.1.6.L93.B0",

			// VP8
			// A terrible codec but it's easy.
			"vp8",
		];

		const SOFTWARE_CODECS = [
			// Now try software encoding for simple enough codecs.
			// H.264
			...H264,

			// VP8
			"vp8",

			// VP9
			// It's a bit more expensive to encode so we shy away from it.
			"vp09.00.10.08",

			// HEVC (aka h.265)
			// This likely won't work because of licensing issues.
			"hev1.1.6.L93.B0",
		];

		// Try hardware encoding first.
		// Safari accepts every codec under `prefer-hardware` and echoes the hint straight back, but
		// VideoToolbox only hardware-encodes H.264 and HEVC. Skip the hardware pass and let it fall
		// through to the software pass, which is H.264 first, since Safari routes that through
		// VideoToolbox anyway regardless of the hint.
		const candidates: [string, HardwareAcceleration][] = [
			...(hardwareReliable()
				? HARDWARE_CODECS.map((codec) => [codec, "prefer-hardware"] as [string, HardwareAcceleration])
				: []),
			...SOFTWARE_CODECS.map((codec) => [codec, "prefer-software"] as [string, HardwareAcceleration]),
		];

		for (const [codec, hardwareAcceleration] of candidates) {
			if (!codec.startsWith(target.required)) continue;

			// The full config, like moq-video's probe: an encoder may pick its level from the frame rate
			// or bitrate. The bitrate is the ceiling rather than the grant, so a bandwidth estimate never
			// re-probes. Constant is the fallback mode, so a codec without it is skipped; the default,
			// variable, aims at an average with no peak, which would overshoot the price ABR pays.
			const config = probeConfig({
				codec,
				width: dimensions.width,
				height: dimensions.height,
				framerate: target.framerate,
				bitrate: ceiling(codec, dimensions, target),
				hardwareAcceleration,
			});

			const support = await effect.race([VideoEncoder.isConfigSupported(config)]);
			if (!support || effect.abort.aborted) return;
			if (!support.supported) continue;

			const probed = await probeEncoder(config, effect);
			if (!probed || effect.abort.aborted) return;
			if ("reported" in probed) return probed;
			console.warn(`moq-publish: skipping ${codec}: ${probed.refused}`);
		}

		throw new Error("no supported codec");
	}

	/**
	 * Request a keyframe, opening a new group at a frame no earlier than this call.
	 *
	 * For a resume, a recording cut, or a known tune-in moment; {@link Config.join} is the
	 * longest a group runs, and a joining subscriber already opens one through the track's refresh
	 * ratio. Requests between two frames coalesce into one keyframe on the next, with no spacing: a
	 * caller in a loop pins the encoder at all-keyframe. A request while not encoding is served by the
	 * keyframe every encode starts with.
	 */
	cut(): void {
		this.#cut = true;
	}

	/** Retry after a failure with the same capture and settings. Does nothing unless `out.error` is set. */
	retry(): void {
		if (this.#fatal.peek()) this.#rearm();
		else if (this.#failures.peek().length > 0) this.#retries.update((n) => n + 1);
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}

// The source's nominal frame rate: what the capture device settled on, or what a frame stream
// declared. A manually driven canvas can report zero when it has no nominal rate.
function sourceFrameRate(source: Source): number | undefined {
	const rate = "frames" in source ? source.frameRate : normalizeSource(source).track.getSettings().frameRate;
	return rate !== undefined && Number.isFinite(rate) && rate > 0 ? rate : undefined;
}

// The knobs a probe encodes with, besides the dimensions.
type Target = {
	// The codec prefix the user required.
	required: string;
	framerate: number;
	maxPixels?: number;
	bitrateScale: number;
	maxBitrate?: number;
};

// A probe and the multiple its encoder needs each side to be, undefined until a size shows it.
type Aligned = Probe & { align?: number };

// Identifies the encoder a config runs.
function encoderKey(config: VideoEncoderConfig): string {
	return `${config.codec} ${config.hardwareAcceleration}`;
}

// A probe and the slot it ran for; another slot starts its own ceiling.
type Detected = Aligned & { slot: Slot<Catalog.VideoConfig> };

// The most this rendition ever sends with `codec`, before a bandwidth grant caps it: the cap a typical
// encoder sets for the picture ({@link Catalog.Video.typicalBitrate}, which moq-video and watchers
// pricing an unlabelled rendition share), scaled by the knob.
function ceiling(codec: string, dimensions: { width: number; height: number }, target: Target): number {
	if (!Number.isFinite(target.framerate) || target.framerate <= 0)
		throw new Error(`frameRate must be a finite number greater than 0: ${target.framerate}`);

	// NOTE: dimensions already factors in user provided maxPixels.
	const pixels = target.maxPixels ?? dimensions.width * dimensions.height;
	const bitrate = Math.round(Catalog.Video.typicalBitrate(pixels, target.framerate, codec) * target.bitrateScale);
	const capped = Math.round(Math.min(bitrate, target.maxBitrate || bitrate));

	// Refuse a bad knob here, before the browser coerces it into an unsigned bitrate.
	if (!(capped > 0)) throw new Error(`bitrate must be positive: ${capped}`);
	return capped;
}

// The largest picture H.264 level 4.0 allows (`MaxFS` in Table A-1), the highest level in `H264`.
const H264_MACROBLOCKS = 8192;

type Size = { width: number; height: number };

// Scale `size` by `ratio`, rounding each side down to a multiple of `align`.
function scaleAligned(size: Size, ratio: number, align: number): Size {
	// The slack absorbs float error in `ratio`, which would otherwise drop a whole step from an exact size.
	const side = (pixels: number) => align * Math.floor((pixels * ratio) / align + 1e-6);
	const width = side(size.width);
	const height = side(size.height);
	if (width === 0 || height === 0) {
		throw new Error(`video too small to encode: ${size.width}x${size.height} scaled by ${ratio}`);
	}
	return { width, height };
}

// Align `size`, scaled down to fit within `ceiling` when it doesn't, keeping its aspect ratio.
function fit(size: Size, ceiling: Size, align: number): Size {
	const aligned = scaleAligned(size, 1, align);
	if (aligned.width <= ceiling.width && aligned.height <= ceiling.height) return aligned;
	return scaleAligned(size, Math.min(ceiling.width / size.width, ceiling.height / size.height), align);
}

// Whether an encoder configured for `size` has to scale `frame`.
function scales(frame: VideoFrame, size: Size): boolean {
	const { width, height } = frame.visibleRect ?? { width: frame.codedWidth, height: frame.codedHeight };
	return width !== size.width || height !== size.height;
}

// Returns a function that draws a frame at another size, reusing one canvas. The caller closes both.
function resizer(): (frame: VideoFrame, size: Size) => VideoFrame {
	const canvas = new OffscreenCanvas(1, 1);
	const context = canvas.getContext("2d", { alpha: false });
	if (!context) throw new Error("video scaling needs Canvas2D");
	return (frame, { width, height }) => {
		if (canvas.width !== width) canvas.width = width;
		if (canvas.height !== height) canvas.height = height;
		context.drawImage(frame, 0, 0, width, height);
		return new VideoFrame(canvas, { timestamp: frame.timestamp, duration: frame.duration ?? undefined });
	};
}

// One black I420 picture the size of `config`, in limited range like most encoders expect.
function black(config: VideoEncoderConfig, timestamp: number): VideoFrame {
	const { width, height } = config;
	const luma = width * height;
	const data = new Uint8Array((luma * 3) / 2);
	data.fill(0x10, 0, luma);
	data.fill(0x80, luma);
	return new VideoFrame(data, { format: "I420", codedWidth: width, codedHeight: height, timestamp });
}

function sourceConstraintPixels(source: Source): number | undefined {
	// Only a capture track has constraints; a frame stream is whatever size it produces.
	if ("frames" in source) return undefined;

	const constraints = normalizeSource(source).track.getConstraints();
	const width = constraintMax(constraints.width);
	const height = constraintMax(constraints.height);

	return width !== undefined && height !== undefined ? width * height : undefined;
}

function scaledPixels(source: Source, scale: number | undefined): number | undefined {
	if ("frames" in source) return;
	const { track } = normalizeSource(source);
	if (scale === undefined) return;
	if (!Number.isFinite(scale) || scale <= 0)
		throw new Error(`scale must be a finite number greater than 0: ${scale}`);

	// Cap against the native surface, not the current frame, which may already be downscaled.
	const capabilities = track.getCapabilities();
	const width = capabilities.width?.max;
	const height = capabilities.height?.max;
	if (!width || !height) return;
	return (width * height) / scale ** 2;
}

function constraintMax(value: MediaTrackConstraints["width"]): number | undefined {
	if (typeof value !== "object" || value === null) return undefined;

	const max = value.max;
	return typeof max === "number" && Number.isFinite(max) && max > 0 ? max : undefined;
}
