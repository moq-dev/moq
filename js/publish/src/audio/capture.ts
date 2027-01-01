import * as Browser from "@moq/browser";
import { Distributor, type Fanout } from "@moq/browser/video";
import { Duration, now, sleep, wall, yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { type Computed, Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { hosted } from "../assets.ts";
import { asError } from "../error.ts";
import * as MediaClock from "../media-clock.ts";
import { follow } from "../media-timeline.ts";
// A blob: URL, or a hosted file when assets() is set; see vite-plugin-worklet.
import CaptureWorklet from "./capture-worklet.ts?worklet";
import { type Arrival, Delivery } from "./delivery.ts";
import { RESYNC, Stamper } from "./drift.ts";
import { isSampleSource, normalizeSource, type SampleSource, type Source, type SourceConfig } from "./types.ts";

/** A chunk of planar PCM, timestamped against the shared wall clock. */
export interface AudioFrame {
	/** When the first sample was captured. */
	timestamp: Duration;

	/** One buffer per channel, all the same length. */
	channels: Float32Array[];
}

/** @internal A render quantum as the capture worklet posts it. */
export interface WorkletFrame {
	channels: Float32Array[];
	/** The wall time the audio thread rendered it at, in milliseconds. */
	rendered: number;
}

// A block as a track processor delivered it.
interface Block extends Arrival {
	/** The rate it was captured at, in Hz. */
	from: number;
	planes: Float32Array[];
	/** When it was read, in microseconds on the media clock. */
	arrived: number;
}

// The track's own blocks, where the page can read them. A processor may take only video.
function processor(track: SourceConfig["track"]): ReadableStream<AudioData> | undefined {
	if (!("MediaStreamTrackProcessor" in globalThis)) return undefined;
	try {
		return new MediaStreamTrackProcessor({ track, maxBufferSize: BACKLOG }).readable;
	} catch {
		return undefined;
	}
}

// Whether the track has another block ready behind the ones it just gave.
async function more(next: Promise<{ done: boolean }>): Promise<boolean> {
	const timer = new AbortController();
	const ready = next.then(({ done }) => !done);
	const idle = sleep(SOON, { signal: timer.signal }).then(
		() => false,
		() => false,
	);
	try {
		return await Promise.race([ready, idle]);
	} finally {
		timer.abort();
	}
}

/** The PCM format frames actually arrive in, which is not always the one we asked for. */
export interface Format {
	/** The rate the frames were captured or decoded at, in Hz. */
	sampleRate: number;

	/** The channel count the frames carry. */
	channelCount: number;
}

// How many capture quanta a rendition may fall behind before it starts losing the oldest. A device
// can't be told to wait. Roughly 85ms of a worklet's quanta at 48kHz, or 320ms of a processor's blocks.
const QUEUE = 32;

// How many blocks a track processor holds for a stalled page before it loses the oldest: 10 seconds of
// Chromium's 10 ms blocks.
const BACKLOG = 1_000;

// How soon the next block follows one that waited in the same backlog: half of Chromium's 10 ms block.
const SOON = Duration.millis(5);

// How long a track may deliver nothing before its settings stand in for the format of its first block,
// so a muted microphone doesn't hold back the broadcast.
const IDLE = Duration.secs(1);

// How far apart two quanta's render times may be, in milliseconds, before the audio thread was
// asleep between them. Half the media clock's suspend threshold, and far past any render callback.
const SKIP = 1_000;

// The rate to run the capture graph at when nothing asks for another.
//
// Fixed rather than derived from the codec, because one capture feeds every rendition and they can
// encode differently. 48kHz is the one rate both Opus and AAC take, so the usual case needs no
// conversion at all, and Web Audio resamples the device to it far better than we could.
const DEFAULT_SAMPLE_RATE = 48_000;

/** Signals the capture reads. */
export type CaptureInput = {
	/** The track or decoded samples to pump PCM off. */
	source: Getter<Source | undefined>;

	/**
	 * Whether to hold the capture device. Defaults to true. Decoded samples ignore this: there's no device to release,
	 * and their stream is one-shot, so dropping it would mean never reading it again.
	 */
	enabled: Getter<boolean>;
};

/** Constructor options: the wired inputs plus the live-editable format knobs. */
export type CaptureProps = Inputs<CaptureInput> & {
	/** The sample rate to request, in Hz. Seed a value or wire a Signal; also live-editable via the matching field. */
	sampleRate?: number | Signal<number | undefined>;
	/** The channel count to request. Seed a value or wire a Signal; also live-editable via the matching field. */
	channelCount?: number | Signal<number | undefined>;
};

/** Signals the capture derives. */
export type CaptureOutput = {
	/**
	 * The PCM to encode, replaced whenever the source changes. Subscribe for a stream of your own:
	 * several renditions share one capture, and each needs every frame rather than the newest.
	 */
	frames: Getter<Fanout<AudioFrame> | undefined>;

	/** The format the frames arrive in, or undefined while there's no capture. */
	format: Getter<Format | undefined>;

	/**
	 * The head of the Web Audio graph, when there is one, so callers can tap the raw capture.
	 * On Windows and desktop Linux, its context renders to no device where the browser supports
	 * `sinkId`, so nothing connected to its destination is heard there. Its context may still wait for
	 * the page's first gesture while frames already flow. Undefined for decoded samples, which never touch Web Audio.
	 */
	root: Getter<AudioNode | undefined>;
};

/**
 * Pumps PCM off an audio {@link Source} onto a stream the encoder reads.
 *
 * Absorbs the difference between the two kinds of source. A capture track is read through a
 * MediaStreamTrackProcessor where the page has one, else sampled through a Web Audio graph and an
 * AudioWorklet; decoded samples already carry their container's timestamps, so they only need
 * converting to planar buffers. Routing those through a realtime graph would resample and restamp
 * them, which is the whole thing publishing a file has to avoid.
 */
export class Capture {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<CaptureInput>;

	/** Override the capture rate in Hz. Defaults to the device's, snapped to one every codec takes. */
	readonly sampleRate: Signal<number | undefined>;

	/** Force the captured channel count. Defaults to the track's requested count. */
	readonly channelCount: Signal<number | undefined>;

	readonly #out = {
		frames: new Signal<Fanout<AudioFrame> | undefined>(undefined),
		format: new Signal<Format | undefined>(undefined),
		root: new Signal<AudioNode | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<CaptureOutput> = this.#out;

	// Whether the track's context is suspended until the page's first click or keypress.
	readonly #waiting = new Signal(false);

	// The graph-building runs that threw for their current inputs, oldest first, so no format is coming
	// from them until one reruns.
	readonly #failures = new Signal<{ error: Error }[]>([]);

	// Bumped by {@link retry} to rebuild a failed graph for the same inputs.
	readonly #retries = new Signal(0);

	/**
	 * @internal Why a graph failed to build for its current inputs. The graph before it may still be
	 * capturing: see `out.format`.
	 */
	readonly failure: Getter<Error | undefined> = new Derived([this.#failures], (failures) => failures[0]?.error);

	/**
	 * @internal Why a track's format can't arrive until something outside the capture changes: the page's
	 * first click or keypress (`gesture`), or new inputs or a {@link retry} after its graph failed to
	 * build (`failed`).
	 */
	readonly blocked: Computed<"gesture" | "failed" | undefined>;

	readonly #idle = new Signal<Duration | undefined>(undefined);
	/**
	 * @internal Since when a track has delivered nothing at all, as Chrome does for a shared tab that
	 * plays nothing, until its first block.
	 */
	readonly idle: Getter<Duration | undefined> = this.#idle;

	// Pending while blocks a stalled page read late wait to be placed.
	#held?: PromiseWithResolvers<void>;

	#signals = new Effect();

	constructor(props?: CaptureProps) {
		this.in = {
			source: getter(props?.source),
			enabled: getter(props?.enabled ?? true),
		};
		this.sampleRate = Signal.from<number | undefined>(props?.sampleRate);
		this.channelCount = Signal.from<number | undefined>(props?.channelCount);
		this.blocked = this.#signals.computed((effect) => {
			// A gesture can't fix a broken graph.
			if (effect.get(this.failure)) return "failed";
			return effect.get(this.#waiting) ? "gesture" : undefined;
		});

		this.#signals.run(this.#guard(this.#run.bind(this)));
	}

	// Count a throw from `fn` as a failure until its effect reruns, so a graph that can't build
	// reports blocked instead of leaving the encoder waiting on a format forever.
	#guard(fn: (effect: Effect) => void): (effect: Effect) => void {
		return (effect) => {
			try {
				fn(effect);
			} catch (err) {
				this.#fail(effect, err);
				throw err;
			}
		};
	}

	#fail(effect: Effect, cause: unknown): void {
		const failure = { error: asError(cause) };
		this.#failures.update((failures) => [...failures, failure]);
		effect.cleanup(() => this.#failures.update((failures) => failures.filter((other) => other !== failure)));
	}

	#run(effect: Effect): void {
		const source = effect.get(this.in.source);
		if (!source) return;

		if (isSampleSource(source)) {
			this.#runSamples(source, effect);
			return;
		}

		this.#runTrack(normalizeSource(source), effect);
	}

	// Decoded samples need no graph and declare their own format, so this only converts them to the
	// planar shape the framer wants. Note it never reads `enabled`: disabling must not tear the stream
	// down, because a one-shot stream can't be read again.
	#runSamples(source: SampleSource, effect: Effect): void {
		const { sampleRate, channelCount } = source;

		const fanout = new Distributor(source.samples.pipeThrough(split()), { queue: QUEUE });
		effect.cleanup(() => fanout.close());

		effect.set(this.#out.format, { sampleRate, channelCount }, undefined);
		effect.set(this.#out.frames, fanout, undefined);
	}

	#runTrack(source: SourceConfig, effect: Effect): void {
		// Releasing the capture device while disabled is the whole point of gating on `enabled`.
		if (!effect.get(this.in.enabled)) return;

		// Keep the readers attached across graph swaps. A new Fanout would consume the first quantum
		// before an encoder could subscribe to it.
		let output!: ReadableStreamDefaultController<AudioFrame>;
		const frames = new Distributor(
			new ReadableStream<AudioFrame>(
				{
					start(controller) {
						output = controller;
					},
				},
				{ highWaterMark: QUEUE },
			),
			{ queue: QUEUE },
		);
		effect.cleanup(() => frames.close());

		// Chromium's Web Audio input holds a track in a queue whose depth differs every run and which
		// nothing reports, so the worklet can't tell how late its samples are (4 to 60 ms measured). The
		// processor delivers them directly.
		const blocks = processor(source.track);
		if (blocks) {
			this.#runProcessor(source, blocks, effect, frames, output);
			return;
		}

		let active: { rate: number; graph: Effect } | undefined;
		let last: { end: number; channels: Float32Array[] } | undefined;
		effect.cleanup(() => active?.graph.close());
		effect.run((selection) => {
			const rate = selection.get(this.sampleRate) ?? pickCaptureRate(source.track.getSettings().sampleRate);
			selection.get(this.#retries);
			// This run's teardown closed any failed candidate, so a failure still standing is the running
			// graph's own, which only a new one replaces.
			if (active?.rate === rate && !this.failure.peek()) return;

			// Selection owns the candidate until it renders. Once promoted it lives until the next
			// candidate renders, or the source itself goes away.
			const graph = new Effect();
			selection.cleanup(() => {
				if (active?.graph !== graph) graph.close();
			});
			this.#guard((scope) =>
				this.#graph(source, rate, scope, (run, root, worklet, sampleRate) => {
					const expose = () => {
						this.#out.root.set(root);
						this.#out.frames.set(frames);
					};
					if (!active || active.graph === graph) expose();
					run.cleanup(() => {
						if (this.#out.root.peek() !== root) return;
						this.#out.root.set(undefined);
						this.#out.frames.set(undefined);
						this.#out.format.set(undefined);
						last = undefined;
					});

					const jumps = follow();
					let jumped = 0;
					let rendered: number | undefined;
					const stamper = new Stamper(sampleRate);
					run.event(worklet.port, "message", (event: Event) => {
						const posted = (event as MessageEvent<WorkletFrame>).data;
						const channelCount = posted.channels.length;
						if (!channelCount || !posted.channels[0].length) return;

						// Web Audio renders zeros while a new MediaStream source waits for its
						// first device callback. Keep the old input if it still carries sound.
						// An actually silent source can switch as soon as both graphs agree.
						if (active?.graph !== graph && last && silent(posted.channels) && !silent(last.channels)) {
							return;
						}

						// The worklet's wall time keeps a stalled page from dating the audio late. The
						// first quantum of a new graph continues the old graph's sample clock.
						const delay = Math.max(wall().asUnixMillis() - posted.rendered, 0) * 1_000;
						const captured =
							MediaClock.capture(now()).asMicros() -
							delay -
							(posted.channels[0].length / sampleRate) * 1_000_000;
						if (rendered !== undefined && posted.rendered - rendered > SKIP) jumped = jumps();
						rendered = posted.rendered;
						const format = this.#out.format.peek();
						const change = format?.sampleRate !== sampleRate || format.channelCount !== channelCount;
						const frame = stamper.push(posted.channels, change && last ? last.end : captured, jumped);
						if (!frame) return;
						if (active?.graph !== graph) {
							const previous = active;
							active = { rate, graph };
							expose();
							previous?.graph.close();
						}
						// Safari may deliver a different layout than requested.
						if (change) this.#out.format.set({ sampleRate, channelCount });
						last = {
							end: frame.timestamp.asMicros() + (frame.channels[0].length / sampleRate) * 1_000_000,
							channels: posted.channels,
						};
						if ((output.desiredSize ?? 0) > 0) output.enqueue(frame);
					});
					worklet.port.start();
				}),
			)(graph);
		});
	}

	// Read the track's own blocks, keeping a graph only for `out.root`. No gesture gates them.
	#runProcessor(
		source: SourceConfig,
		blocks: ReadableStream<AudioData>,
		effect: Effect,
		frames: Fanout<AudioFrame>,
		output: ReadableStreamDefaultController<AudioFrame>,
	): void {
		const { track } = source;
		const reader = blocks.getReader();
		effect.get(this.#retries);
		effect.cleanup(() => {
			void reader.cancel();
			this.#release();
		});

		effect.run((scope) => {
			const rate = scope.get(this.sampleRate) ?? pickCaptureRate(track.getSettings().sampleRate);
			scope.set(this.#out.root, this.#context(source, rate, scope).root, undefined);
		});
		effect.set(this.#out.frames, frames, undefined);
		effect.cleanup(() => {
			this.#out.format.set(undefined);
			this.#idle.set(undefined);
		});

		let heard = false;
		effect.run((scope) => {
			const settings = track.getSettings();
			const sampleRate = scope.get(this.sampleRate) ?? pickCaptureRate(settings.sampleRate);
			const requested = scope.get(this.channelCount) ?? requestedChannelCount(track);
			const channelCount = requested ?? settings.channelCount ?? 1;
			scope.timer(() => {
				if (heard) return;
				this.#out.format.set({ sampleRate, channelCount });
				this.#idle.set(MediaClock.now());
			}, IDLE);
		});

		effect.spawn(async () => {
			const delivery = new Delivery();
			let stamper: { from: number; to: number; channelCount: number; stamper: Stamper } | undefined;
			// Where the last block's capture ended, and the time since that no block covers.
			let captured: number | undefined;
			let skipped = 0;
			// Where the stamped audio ends.
			let end: number | undefined;

			// A block is stamped when it arrived, as a camera's frame is, less how long the page left it
			// waiting.
			const publish = ({ from, planes, arrived }: Block, late: number) => {
				const numberOfFrames = planes[0].length;
				const start = arrived - late;

				// No samples come while the host sleeps or a page-fed track pauses, so the timeline jumps
				// the gap rather than stamping what follows it in the past.
				if (captured !== undefined && start - captured > RESYNC) skipped += start - captured;
				captured = start + (numberOfFrames / from) * 1_000_000;

				const requested = this.channelCount.peek() ?? requestedChannelCount(track);
				const channels = requested === undefined ? planes : Browser.remix(planes, requested);
				const channelCount = channels.length;
				const to = this.sampleRate.peek() ?? pickCaptureRate(from);

				// A new format continues the old one's sample clock.
				let anchor = start;
				if (stamper?.from !== from || stamper.to !== to || stamper.channelCount !== channelCount) {
					stamper = { from, to, channelCount, stamper: new Stamper(from, to) };
					if (end !== undefined && start - end <= RESYNC) anchor = end;
				}
				const frame = stamper.stamper.push(channels, anchor, skipped);
				if (!frame) return;
				heard = true;
				this.#idle.set(undefined);
				end = frame.timestamp.asMicros() + (frame.channels[0].length / to) * 1_000_000;
				this.#out.format.set({ sampleRate: to, channelCount });
				if ((output.desiredSize ?? 0) > 0) output.enqueue(frame);
			};

			// Blocks held until the backlog they may belong to ends, which `placed` waits for.
			let held: Block[] = [];
			let pending: ReturnType<typeof reader.read> | undefined;
			try {
				for (;;) {
					const next = reader.read();
					pending = next;
					if (held.length > 0) {
						if (held.length >= BACKLOG || !(await more(next))) {
							const late = delivery.settle(held);
							for (const [i, block] of held.entries()) {
								// Let the renditions drain their queues.
								if (i > 0 && i % (QUEUE / 2) === 0) await yieldNow();
								if (effect.abort.aborted) break;
								publish(block, late[i]);
							}
							held = [];
							this.#release();
						}
					}

					const { value: data } = await next;
					pending = undefined;
					if (!data) return;
					if (effect.abort.aborted) return data.close();
					const { sampleRate: from, timestamp } = data;
					const planes = planar(data);
					if (!planes[0]?.length) continue;

					const at = now();
					const block = { at, timestamp, from, planes, arrived: MediaClock.capture(at).asMicros() };
					if (held.length > 0 || delivery.doubts(block)) {
						held.push(block);
						this.#held ??= Promise.withResolvers();
					} else publish(block, delivery.late(block));
				}
			} catch (error) {
				heard = true;
				if (!effect.abort.aborted) {
					this.#fail(effect, error);
					this.#out.format.set(undefined);
				}
				this.#release();
				await reader.cancel(error).catch(() => {});
				if (pending) (await pending.catch(() => undefined))?.value?.close();
				throw error;
			}
		});
	}

	// The context at `sampleRate` with the track as its head, and whether it runs yet.
	#context(source: SourceConfig, sampleRate: number, effect: Effect) {
		// The worklet delivers samples one render callback at a time, and a device's callback can be long:
		// Chromium on PipeWire renders 2048 samples (43 ms) per callback even at "interactive", so 60 ms
		// frames left 36-94 ms apart. Nothing here is audible, so where it keeps real time, render to no
		// device, which Chromium 155+ paces every 10 ms. Older Chromium paces it at the default device's
		// callback size, and a browser without `sinkId` ignores it and keeps the default device.
		// Don't lower latencyHint instead: at 128 samples, a busy host misses callbacks and the capture
		// clock falls behind.
		const options: AudioContextOptions & { sinkId?: { type: "none" } } = {
			latencyHint: "interactive",
			sampleRate,
			...(silentSinkKeepsTime(navigator.userAgent) ? { sinkId: { type: "none" } } : {}),
		};
		const context = new AudioContext(options);
		effect.cleanup(() => context.close());

		// Nothing guarantees a gesture has happened yet: a pre-granted microphone reaches here on page
		// load. A context built then starts suspended and renders nothing until one arrives.
		const running = Browser.Gesture.unlock(effect, context);

		const root = new MediaStreamAudioSourceNode(context, {
			mediaStream: new MediaStream([source.track]),
		});
		effect.cleanup(() => root.disconnect());
		return { context, root, running };
	}

	#graph(
		source: SourceConfig,
		sampleRate: number,
		effect: Effect,
		listen: (run: Effect, root: AudioNode, worklet: AudioWorkletNode, rate: number) => void,
	): void {
		const { context, root, running } = this.#context(source, sampleRate, effect);

		// A context starts suspended even after a gesture, until it resumes a moment later; only one
		// still waiting on the page's first gesture may wait indefinitely.
		effect.run((inner) => {
			const waiting = !inner.get(running) && !navigator.userActivation?.hasBeenActive;
			inner.set(this.#waiting, waiting, false);
		});

		const loaded = new Signal(false);

		// Async because we need to wait for the worklet to be registered.
		effect.spawn(async () => {
			// Firefox and Safari can still report "suspended" after the run closes the context.
			const abort = effect.abort;
			try {
				const ok = await effect.race([
					CaptureWorklet(hosted.url).then(async (url) => {
						if (abort.aborted) return;
						await context.audioWorklet.addModule(url);
						return true;
					}),
				]);
				if (ok && !abort.aborted) loaded.set(true);
			} catch (err) {
				if (abort.aborted) return;
				this.#fail(effect, err);
				throw err;
			}
		});

		// An interruption (Safari during a phone call) still withdraws the format. A channel
		// change only asks Web Audio to mix differently at the existing input.
		effect.run((run) => {
			if (!run.get(loaded) || !run.get(running)) return;
			let worklet: AudioWorkletNode | undefined;
			run.run(
				this.#guard((inner) => {
					const requested = inner.get(this.channelCount) ?? requestedChannelCount(source.track);
					const channelCount = requested ?? source.track.getSettings().channelCount ?? root.channelCount;
					const channelCountMode = requested === undefined ? "max" : "explicit";
					if (worklet) {
						worklet.channelCount = channelCount;
						worklet.channelCountMode = channelCountMode;
						return;
					}
					const node = new AudioWorkletNode(context, "capture", {
						numberOfInputs: 1,
						numberOfOutputs: 0,
						channelCount,
						channelCountMode,
					});
					root.connect(node);
					run.cleanup(() => root.disconnect(node));
					listen(run, root, node, context.sampleRate);
					worklet = node;
				}),
			);
		});
	}

	#release(): void {
		this.#held?.resolve();
		this.#held = undefined;
	}

	/** @internal Resolves once every block read from the source so far has reached `out.frames`. */
	async placed(): Promise<void> {
		// Blocks reach the page, and then cross its streams, within a task.
		await yieldNow();
		if (!this.#held) return;
		await this.#held.promise;
		await yieldNow();
	}

	/** @internal Rebuild a track's graph that failed for its current inputs. Does nothing unless one did. */
	retry(): void {
		if (this.failure.peek()) this.#retries.update((n) => n + 1);
	}

	/** Stop capturing and release the graph. */
	close(): void {
		this.#signals.close();
	}
}

function silent(channels: Float32Array[]): boolean {
	return channels.every((plane) => plane.every((sample) => sample === 0));
}

// Split each AudioData into one planar float buffer per channel, converting the sample format when
// the decoder hands us something else.
function split(): TransformStream<AudioData, AudioFrame> {
	return new TransformStream<AudioData, AudioFrame>({
		transform(data, controller) {
			try {
				const timestamp = Duration.micros(data.timestamp);
				controller.enqueue({ timestamp, channels: planar(data) });
			} catch (error) {
				data.close();
				throw error;
			}
		},
	});
}

// Take an AudioData's samples as one float buffer per channel, closing it.
function planar(data: AudioData): Float32Array[] {
	try {
		return Array.from({ length: data.numberOfChannels }, (_, planeIndex) => {
			const plane = new Float32Array(data.numberOfFrames);
			data.copyTo(plane, { planeIndex, format: "f32-planar" });
			return plane;
		});
	} finally {
		data.close();
	}
}

// Whether a context rendering to no device keeps real time on this platform. Chromium on macOS runs
// one at about a quarter speed (0.23-0.28x of wall time, Chrome 156-158 on macOS 27.2), starving the
// worklet of samples, while the default device keeps time. Real time is only measured on Windows and
// desktop Linux, so every other platform keeps the default device. Android reports Linux too.
function silentSinkKeepsTime(userAgent: string): boolean {
	return userAgent.includes("Windows NT") || (userAgent.includes("Linux") && !userAgent.includes("Android"));
}

// getConstraints() echoes the constraints applied via getUserMedia, which (unlike getSettings)
// survives the macOS mono->stereo misreport. Returns the requested channel count, if any.
function requestedChannelCount(track: MediaStreamTrack): number | undefined {
	const constraint = track.getConstraints().channelCount;
	if (constraint === undefined) return undefined;
	if (typeof constraint === "number") return constraint;
	return constraint.exact ?? constraint.ideal ?? constraint.max ?? constraint.min;
}

// Pick the rate to run the capture graph at, given what the device reports.
//
// Every rate Opus encodes at is also in the AAC table, so staying on that set means one capture can
// feed any rendition without conversion. A device reporting anything else (a Bluetooth mic drops to
// 44.1kHz after an A2DP flip) gets resampled to 48kHz by Web Audio, which does it far better than
// we would, and which keeps the catalog off a rate Opus cannot decode.
function pickCaptureRate(reported: number | undefined): number {
	if (reported === undefined || !Number.isFinite(reported) || reported <= 0) return DEFAULT_SAMPLE_RATE;
	return Catalog.Opus.supportsRate(reported) ? reported : DEFAULT_SAMPLE_RATE;
}
