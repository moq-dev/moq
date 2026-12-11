import { Duration } from "@moq/clock";
import type { Stats as Report } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import type * as Moq from "@moq/net";
import { type Computed, Effect, type Getter, getter, type Inputs, type Readonlys, race, Signal } from "@moq/signals";
import type { Broadcast } from "../broadcast.ts";
import { Estimator, type Order } from "../order.ts";
import { Slot } from "../publication.ts";
import { hardwareReliable } from "../support/video.ts";
import type { Capture } from "./capture.ts";
import { codecKey, type EncodeOptions, probeScale, Quantizer, type Scale } from "./quantizer.ts";
import { normalizeSource, type Source } from "./types.ts";

// The keyframe interval when the config sets none.
const DEFAULT_JOIN = Duration.secs(2);

/**
 * The effective keyframe interval: the requested join, capped by the broadcast's declared one.
 * The catalog's declared join interval is the longest GOP, fixed for the network broadcast, so a
 * live raise past it stops there.
 */
export function keyframeInterval(requested: Duration | undefined, declared: Duration | undefined): Duration {
	const interval = requested ?? DEFAULT_JOIN;
	return declared === undefined ? interval : interval.min(declared);
}

type Claim = { reservation: Moq.Bandwidth.Reservation; ceiling: number };

/**
 * Cumulative encoder output totals, measured from the chunks the encoder produces: the counters
 * it keeps, always present, plus the bitrate it targets, absent while none is resolved. In constant
 * mode that is the applied bitrate, which can lag a grant drop by up to one GOP.
 */
export type Stats = Required<Pick<Report.RenditionInput, "frames" | "bytes" | "keyframes" | "skipped">> & {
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
	// Whether to encode this rendition. Defaults to true. When false it stops encoding but stays in the
	// catalog with `enabled: false` and its last config, and stays registered so a subscriber still gets
	// an idle track.
	enabled: Getter<boolean>;

	// The broadcast to register the rendition on. Undefined resolves the config for a local preview
	// but has nowhere to publish.
	broadcast: Getter<Broadcast | undefined>;

	// The capture pipeline supplying frames and the source track.
	capture: Getter<Capture | undefined>;

	// The connection's bandwidth allocator. While a subscriber is attached, the encoder
	// reserves its ceiling and follows the grant instead of the whole-session estimate.
	bandwidth: Getter<Moq.Bandwidth.Handle | undefined>;
};

/** Constructor options: the wired inputs plus the live-editable {@link Config} tuning knobs. */
export type EncoderProps = Inputs<EncoderInput> & {
	// User tuning knobs. Seed a value or wire a Signal; also live-editable via `encoder.config`.
	config?: Config | Signal<Config | undefined>;
};

/** Signals the encoder derives. */
export type EncoderOutput = {
	/** The encoder failure, cleared only by a new capture source or format, or new encoder settings. */
	error: Getter<Error | undefined>;
	// The catalog config published for this rendition, `enabled: false` while disabled, or undefined
	// until one resolves.
	catalog: Getter<Catalog.VideoConfig | undefined>;
	// The resolved WebCodecs config (codec, bitrate, dimensions), available even with no subscriber.
	// Exposed so a local preview can re-encode with identical settings to mirror the wire output. In
	// constant mode `bitrate` is the applied rate, which takes a new grant at the next keyframe and so
	// can lag a grant drop by up to one GOP. In `bitrateMode: "quantizer"` the encoder picks each
	// frame's QP to keep its output under `bitrate`, which follows the grant immediately.
	resolved: Getter<VideoEncoderConfig | undefined>;
	// True while encoding: enabled and the rendition has a track, which with the broadcast's
	// `onDemand: "all"` also takes a subscriber.
	active: Getter<boolean>;
	// Cumulative output totals (frames, bytes, keyframes, skipped) measured while serving, and the
	// target bitrate.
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

	readonly #out = {
		error: new Signal<Error | undefined>(undefined),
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
	#live = new Signal<{ config: VideoEncoderConfig; rate: number; detected: Detected } | undefined>(undefined);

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

	// How many resolution runs threw for their current inputs (no supported codec, an invalid knob),
	// so no config is coming until one reruns.
	#failures = new Signal(0);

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
	#estimator = new Estimator();
	// The estimator's delay, republished whenever it rises.
	#estimate = new Signal<Estimator["estimate"]>({});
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
		this.settled = this.#signals.computed(
			(effect) =>
				effect.get(this.#out.catalog) !== undefined ||
				effect.get(this.#out.error) !== undefined ||
				effect.get(this.#failures) > 0,
		);

		// Every step that resolves the config counts a throw as a failure, so a bad input settles the
		// gate instead of holding the announce forever.
		for (const run of [
			this.#runCatalog,
			this.#runCodec,
			this.#runResolved,
			this.#runDimensions,
			this.#runCeiling,
		]) {
			this.#signals.run((effect) => {
				try {
					run.call(this, effect);
				} catch (err) {
					this.#fail(effect);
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

	// The public error is the current slot's, so a new network broadcast starts without one.
	#runError(effect: Effect): void {
		effect.set(this.#out.error, effect.get(this.#current(effect).error));
	}

	// Count a failure until `effect` reruns with new inputs.
	#fail(effect: Effect): void {
		this.#failures.update((n) => n + 1);
		effect.cleanup(() => this.#failures.update((n) => n - 1));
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

		// Encode while enabled and the broadcast hands over the track (with `onDemand: "all"`, a subscriber is attached).
		effect.run((effect) => {
			const enabled = effect.get(this.in.enabled);
			const track = effect.get(rendition.track);
			const error = effect.get(this.#out.error);
			effect.set(this.#out.active, enabled && !!track && !error, false);
			if (!enabled || !track || error) return;

			this.#encode(rendition.track, broadcast.order, broadcast.out.join, effect);
		});

		// Reserve against the connection while a subscriber is attached. Wait for a ceiling so we
		// never claim 0 and starve siblings for a tick. Closing the reservation hands the room to
		// siblings, and an unwatched rendition encodes at its configured bitrate: its backlog is
		// served from the cache rather than paced live.
		effect.run((effect) => {
			const enabled = effect.get(this.in.enabled);
			const track = effect.get(rendition.track);
			const allocator = effect.get(this.in.bandwidth);
			if (!enabled || !track || !allocator || effect.get(this.#out.error)) return;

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
		tracks: Getter<Moq.Track.Producer | undefined>,
		order: Order,
		join: Getter<Duration | undefined>,
		effect: Effect,
	): void {
		const track = effect.get(tracks);
		if (!track) return;
		const capture = effect.get(this.in.capture);
		if (!capture) return;

		const producer = new Container.Legacy.Producer(track, new Container.Legacy.Format("video"));
		const demand = track.demand();
		effect.cleanup(() => this.#applied.set(undefined));

		// Microseconds, as VideoFrame timestamps are.
		let lastKeyframe: number | undefined;
		let lastEncoded: number | undefined;
		// The catalog declares no reordering, so each chunk must present after the one before it.
		let lastOutput: number | undefined;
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

		// Keep the budget through a disable, which clears the live config before the black keyframe.
		let quantizer: { scale: Scale; control: Quantizer } | undefined;
		let budget = 0;
		effect.watch(this.#live, (live) => {
			if (live) budget = live.rate;
		});

		// An explicit cap can change the constant-bitrate config immediately. Quantizer mode takes
		// its budget per frame. Neither mode reconfigures for each bandwidth grant.
		const settings = effect.computed((effect) => {
			const live = effect.get(this.#live);
			if (!live) return;
			const scale = live.detected.scale;
			return { config: scale ? { ...live.config, bitrate: undefined } : live.config, scale };
		});

		effect.spawn(async () => {
			const encoder = new VideoEncoder({
				output: (frame: EncodedVideoChunk) => {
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
					}

					this.#out.stats.update((stats) => ({
						...stats,
						frames: stats.frames + 1,
						bytes: stats.bytes + frame.byteLength,
						keyframes: key ? stats.keyframes + 1 : stats.keyframes,
					}));

					quantizer?.control.output(frame.timestamp, frame.byteLength, key);
					producer.encode(frame, Duration.micros(frame.timestamp), key);
					// Including a keyframe the encoder placed on its own, which opened a group too.
					if (key) answer();
					if (!tearingDown && this.#estimator.write(frame.timestamp, order, key)) {
						this.#estimate.set({ ...this.#estimator.estimate });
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
				const { config, scale } = current;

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
				encoder.encode(frame, options);
			};

			effect.run((effect) => {
				const fanout = effect.get(capture.out.frames);
				if (!fanout) return;

				// Our own stream off the shared capture, so the preview or another rendition reading
				// slowly can't take frames from this one. Teardown ends a pending read by cancelling it;
				// racing the read against teardown would drop a frame that had already resolved, unclosed.
				const reader = fanout.subscribe(effect).getReader();
				effect.cleanup(() => {
					reader.cancel().catch(() => {});
				});

				effect.spawn(async () => {
					for (;;) {
						const { value: frame } = await reader.read();
						if (!frame) break;

						// Ours now: every path below has to close it.
						try {
							if (effect.abort.aborted) break;
							const bitrate = this.#live.peek()?.rate ?? budget;
							const held = !quantizer && bitrate === 0;
							if (!held && encoder.state !== "configured") continue;
							// A pending input means the codec is saturated. Keep capture live instead of
							// growing a stale encode queue whose lateness becomes permanent catalog delay.
							// Drop before answering a keyframe request or advancing the frame-rate cursor.
							// Likewise while quantizer mode's bucket is full: the scene outgrew the largest QP,
							// and while a zero grant holds a constant bitrate back.
							if (
								held ||
								encoder.encodeQueueSize > 0 ||
								quantizer?.control.admit(frame.timestamp, bitrate) === false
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
							// A repeated timestamp would present with the frame before it, which no reordering
							// declared allows; a backward one still fails the track at output.
							if (frame.timestamp === lastEncoded) continue;
							if (targetFrameRate && lastEncoded !== undefined) {
								const minGap = 1_000_000 / targetFrameRate;
								if (frame.timestamp - lastEncoded < minGap - minGap / 2) continue;
							}
							lastEncoded = frame.timestamp;

							// Refused with the config (see #runDimensions), so an encoder already running stops
							// rather than keyframing every frame.
							if (config?.join?.isZero()) continue;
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
							if (keyFrame) {
								// Firefox emits a keyframe when the bitrate changes. Retune here to avoid
								// creating one for every bandwidth grant.
								if (!quantizer && configured && configured.bitrate !== bitrate) {
									configure({ ...configured, bitrate });
								}
								lastKeyframe = frame.timestamp;
								resized = false;
								// Any keyframe serves an outstanding request and every join before it.
								this.#cut = false;
								answer();
							}

							encode(frame, keyFrame, bitrate);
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
			// A cosmetic flush must not hold sibling renditions to our stale delay.
			order.leave(this.#estimator);
			try {
				const config = configured;
				if (
					!this.in.enabled.peek() &&
					config &&
					lastEncoded !== undefined &&
					encoder.state === "configured" &&
					track.closed.peek() === undefined
				) {
					// One frame interval after the last picture, in whole microseconds like any VideoFrame.
					const interval = 1_000_000 / (config.framerate ?? 30);
					const frame = black(config, Math.round(lastEncoded + interval));
					try {
						encode(frame, true);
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
				if (encoder.state !== "closed") encoder.close();
				// The broadcast owns this static track across gaps (a disable, or with `onDemand: "all"` a demand
				// gap). Close the current group, marking the break so a later subscriber resumes on the same
				// track without the pre-gap group reading as live. A fatal encoder error closes the track instead.
				if (track.closed.peek() === undefined) producer.discontinuity();
			}
		});
	}

	#abort(error: unknown, track: Moq.Track.Producer): void {
		const failure = (this.#slot.peek() ?? this.#local).error;
		if (failure.peek()) return;
		const cause = error instanceof Error ? error : new Error(String(error));
		failure.set(cause);
		track.close();
	}

	// Publishes the catalog for the probe: its codec string, the coded-size ceiling, and the bitrate and
	// frame rate maxima. Neither the live size nor the bandwidth grant reaches it. A disabled rendition
	// keeps its last config, since muting also releases the capture it would resolve a new one from. It
	// stays disabled after re-enabling until the reopened capture resolves, so an unmute is one field
	// changing too.
	#runCatalog(effect: Effect): void {
		const estimate = effect.get(this.#estimate);
		const enabled = effect.get(this.in.enabled) && !effect.get(this.#out.error);
		const slot = this.#current(effect);
		if (!enabled) this.#paused = true;
		const live = enabled ? effect.get(this.#live) : undefined;
		if (!live) {
			const last = this.#paused ? slot.last : undefined;
			effect.set(this.#out.catalog, last && { ...last, ...estimate, enabled: false });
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
			...estimate,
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
		const failed = effect.get(this.#out.error) !== undefined;
		const enabled = !failed && effect.get(this.in.enabled);
		const dimensions = enabled ? effect.get(this.#coded) : undefined;
		const target = enabled ? effect.get(this.#target) : undefined;
		if (!enabled || !dimensions || !target) {
			this.#codec.set(undefined);
			return;
		}

		// Captured now: the run's signal is replaced once a rerun starts.
		const superseded = effect.abort;
		effect.spawn(async () => {
			const { slot } = dimensions;
			try {
				let detected: Probe;
				try {
					const result = await this.#bestCodec(dimensions, target, effect);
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
					const result = await this.#bestCodec(accepted, target, effect);
					if (!result) return;
					detected = result;
				}
				if (superseded.aborted) return;

				// Only an accepted probe commits a ceiling, so a size the hardware refuses never sticks.
				const { width, height } = detected.config;
				slot.ceiling = { width, height };
				this.#codec.set({ ...detected, slot });
			} catch (err) {
				// A newer probe reports its own outcome.
				if (superseded.aborted) return;

				this.#codec.set(undefined);
				this.#fail(effect);
				throw err;
			}
		});
	}

	// Size the probed config to the current dimensions and derive the grant-capped target rate. The
	// config keeps the ceiling as its bitrate; the encoder applies the target rate at its next keyframe
	// in constant mode, so `resolved` reports the applied rate rather than the grant. Synchronous, so a
	// new bandwidth estimate updates the target within the same microtask. The codec comes from the
	// probe as-is, and the size never exceeds the probe's, so the config is always one the hardware
	// accepted or smaller.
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
		const { width, height } = fit(dimensions, detected.config);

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

		// Make sure width/height is a power of 16
		// TODO should this be on a per-codec basis?
		const width = 16 * Math.floor((display.width * ratio) / 16);
		const height = 16 * Math.floor((display.height * ratio) / 16);

		effect.set(this.#dimensions, { width, height });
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

	// Try to determine the best config for the given settings.
	async #bestCodec(
		dimensions: { width: number; height: number },
		target: Target,
		effect: Effect,
	): Promise<Probe | undefined> {
		// A list of codecs to try, in order of preference. Only full RFC 6381 strings: Chrome, Firefox,
		// and Safari all refuse a bare `avc1` or `vp09`, and native players can't decode without the profile.
		const HARDWARE_CODECS = [
			// VP9
			// More likely to have hardware decoding, but hardware encoding is less likely.
			"vp09.00.10.08",

			// H.264
			// Almost always has hardware encoding and decoding.
			"avc1.640028",
			"avc1.4D401F",
			"avc1.42E01E",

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
			"avc1.640028", // High
			"avc1.4D401F", // Main
			"avc1.42E01E", // Baseline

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
			const config: Probe["config"] = {
				codec,
				width: dimensions.width,
				height: dimensions.height,
				framerate: target.framerate,
				bitrate: ceiling(codec, dimensions, target),
				bitrateMode: "constant",
				latencyMode: "realtime",
				hardwareAcceleration,
				// Annex B keeps the parameter sets in band, so the catalog carries no description and a
				// keyframe can change the size. The probe refuses an encoder that ignores this.
				avc: codec.startsWith("avc1") ? { format: "annexb" } : undefined,
				// @ts-expect-error TypeScript's DOM lib lacks the HEVC codec registration's `hevc` config.
				hevc: codec.startsWith("hev1") ? { format: "annexb" } : undefined,
			};

			const support = await effect.race([VideoEncoder.isConfigSupported(config)]);
			if (!support) return;
			if (!support.supported) continue;

			// Constant quality under the cap where the encoder honors a per-frame quantizer.
			const quantizer = await probeQuantizer(config, effect);
			if (!quantizer) return;
			const { scale } = quantizer;
			if (scale) config.bitrateMode = "quantizer";

			const probed = await probeEncoder(config, effect);
			if (!probed) return;
			if ("reported" in probed) return { config, reported: probed.reported, scale };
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

// A hardware probe result.
type Probe = {
	// The config the browser accepted and encoded a probe frame with. Its bitrate is the ceiling,
	// before any bandwidth grant.
	config: VideoEncoderConfig & { framerate: number; bitrate: number };
	// The codec string the encoder reported for it, as the catalog advertises it: `avc3`/`hev1` for
	// Annex B.
	reported: string;
	// How the encoder reads a per-frame quantizer, when the config runs in quantizer mode.
	scale?: Scale;
};

// A probe and the slot it ran for; another slot starts its own ceiling.
type Detected = Probe & { slot: Slot<Catalog.VideoConfig> };

// The most this rendition ever sends with `codec`, before a bandwidth grant caps it.
//
// One formula with moq-video's default cap: `7.2 Mbps x Mpx / (1 + Mpx / 1.38)` for H.264 at 30 fps,
// which levels off toward 10 Mbps (720p30 = 4.0, 1080p30 = 6.0, 4K30 = 8.5 Mbps), then the frame rate
// and the codec's scale. Change them together.
function ceiling(codec: string, dimensions: { width: number; height: number }, target: Target): number {
	if (!Number.isFinite(target.framerate) || target.framerate <= 0)
		throw new Error(`frameRate must be a finite number greater than 0: ${target.framerate}`);

	// NOTE: dimensions already factors in user provided maxPixels.
	const megapixels = (target.maxPixels ?? dimensions.width * dimensions.height) / 1e6;

	// 30fps is the baseline, applying a multiplier for higher framerates.
	// Framerate does not cause a multiplicative increase in bitrate because of delta encoding:
	// 60fps costs 1.5x.
	const framerateFactor = (30 + (target.framerate - 30) / 2) / 30;

	const bitrate = Math.round(
		((7_200_000 * megapixels) / (1 + megapixels / 1.38)) *
			framerateFactor *
			target.bitrateScale *
			codecBitrateScale(codec),
	);
	const capped = Math.round(Math.min(bitrate, target.maxBitrate || bitrate));

	// Refuse a bad knob here, before the browser coerces it into an unsigned bitrate.
	if (!(capped > 0)) throw new Error(`bitrate must be positive: ${capped}`);
	return capped;
}

// Scale `size` down to fit within `ceiling`, keeping its aspect ratio and the multiple of 16.
function fit(size: { width: number; height: number }, ceiling: { width: number; height: number }) {
	const ratio = Math.min(ceiling.width / size.width, ceiling.height / size.height);
	if (ratio >= 1) return size;
	return { width: 16 * Math.floor((size.width * ratio) / 16), height: 16 * Math.floor((size.height * ratio) / 16) };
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

// How many frames the probe encodes. Three are enough for a B-frame to come out of order; one more
// is headroom.
const PROBE_FRAMES = 4;

// Encode a few frames with a throwaway encoder and return the codec string it reports, like
// moq-video's `Config::probe`. The encoder picks the profile and level it actually writes, so reading
// them back lets the rendition be advertised before a subscriber starts the real encoder, without a
// claim the first keyframe would contradict. It closes before the config resolves, so it never
// overlaps the first real encoder; only a re-probe while serving briefly holds two sessions.
//
// Refuses an encoder whose output the track can't carry, so the caller moves on to the next codec:
// - Output that reorders. The catalog declares none, but Firefox's software H.264 still emits
//   B-frames for High and Main under realtime latency.
// - H.264 or HEVC that isn't Annex B. Safari 26 accepts `hevc: { format: "annexb" }` but emits
//   length-prefixed NAL units with an hvcC description, which no subscriber can decode. A
//   description means length-prefixed output (per the AVC and HEVC WebCodecs registrations), which
//   also catches a four-byte length that happens to read as a start code, such as `00 00 01 2c`.
async function probeEncoder(
	config: VideoEncoderConfig,
	effect: Effect,
): Promise<{ reported: string } | { refused: string } | undefined> {
	let reported: string | undefined;
	let reordered = false;
	let last: number | undefined;
	let first: Uint8Array | undefined;
	let described = false;
	const encoder = new VideoEncoder({
		output: (chunk, metadata) => {
			reported ??= metadata?.decoderConfig?.codec;
			if (last !== undefined && chunk.timestamp <= last) reordered = true;
			last = chunk.timestamp;
			if (metadata?.decoderConfig?.description) described = true;
			if (!first) {
				first = new Uint8Array(chunk.byteLength);
				chunk.copyTo(first);
			}
		},
		// flush() rejects with the same error.
		error: () => {},
	});

	// A superseded probe must release its codec even if the browser never settles flush().
	const close = () => {
		if (encoder.state !== "closed") encoder.close();
	};
	effect.cleanup(close);

	try {
		encoder.configure(config);

		// Mid-gray, since the pictures only have to make the encoder emit its config and pick an order.
		const { width, height } = config;
		const data = new Uint8Array((width * height * 3) / 2).fill(0x80);
		for (let i = 0; i < PROBE_FRAMES; i++) {
			const frame = new VideoFrame(data, {
				format: "I420",
				codedWidth: width,
				codedHeight: height,
				timestamp: Math.round((i * 1_000_000) / (config.framerate ?? 30)),
			});
			try {
				encoder.encode(frame, { keyFrame: i === 0 });
			} finally {
				frame.close();
			}
		}

		await effect.race([encoder.flush()]);
		if (effect.abort.aborted) return;
	} finally {
		close();
	}

	if (!reported) throw new Error(`${config.codec} encoder reported no codec string`);
	if (reordered) return { refused: "its encoder reorders frames despite realtime latency" };
	if (requestsAnnexB(config.codec) && (described || !(first && startsWithStartCode(first)))) {
		return { refused: "its encoder ignored the requested Annex B format" };
	}
	return { reported: requestsAnnexB(config.codec) ? inBand(reported) : reported };
}

// The codec string for Annex B output, which carries its parameter sets in band: `avc3`/`hev1`
// rather than the `avc1`/`hvc1` an encoder reports, which would say they live in a description the
// catalog doesn't carry. Only the catalog changes: Safari refuses `avc3` as an encoder string, and the
// watcher opens an `avc3` rendition as `avc1` where it must.
function inBand(codec: string): string {
	if (codec.startsWith("avc1.")) return `avc3.${codec.slice(5)}`;
	if (codec.startsWith("hvc1.")) return `hev1.${codec.slice(5)}`;
	return codec;
}

// How `config`'s encoder reads a per-frame quantizer, when its codec has one and the encoder both
// accepts quantizer mode and honors the value; a browser may accept the mode and ignore it.
// Undefined when superseded.
async function probeQuantizer(config: VideoEncoderConfig, effect: Effect): Promise<{ scale?: Scale } | undefined> {
	const codec = codecKey(config.codec);
	if (!codec) return {};
	// Safari 26 doesn't know the mode, and throws rather than reporting it unsupported.
	const supported = VideoEncoder.isConfigSupported({ ...config, bitrateMode: "quantizer" }).catch(() => ({
		supported: false,
	}));
	const support = await effect.race([supported]);
	if (!support) return;
	if (!support.supported) return {};
	return probeScale(config, codec, effect);
}

// The codecs the probe configures for Annex B output.
function requestsAnnexB(codec: string): boolean {
	return codec.startsWith("avc1") || codec.startsWith("hev1");
}

// Whether `data` opens with an Annex B start code: 00 00 01, with an optional leading zero byte.
function startsWithStartCode(data: Uint8Array): boolean {
	if (data[0] !== 0 || data[1] !== 0) return false;
	return data[2] === 1 || (data[2] === 0 && data[3] === 1);
}

// Scale the bitrate for more efficient codecs, relative to H.264.
// TODO This shouldn't be linear, as the efficiency is very similar at low bitrates.
function codecBitrateScale(codec: string): number {
	if (codec.startsWith("avc1")) return 1.0;
	if (codec.startsWith("hev1")) return 0.7;
	if (codec.startsWith("vp09")) return 0.8;
	if (codec.startsWith("av01")) return 0.6;
	// Worse than H.264 but it's a backup plan.
	if (codec === "vp8") return 1.1;

	throw new Error(`unknown codec: ${codec}`);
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
